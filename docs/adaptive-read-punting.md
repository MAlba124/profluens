# Adaptive `io_uring` Read Punting in `profluens-reactor`

## Background & Problem

`OsReactor` currently creates every Linux `io_uring` queue with `Setup { punt_reads: true, .. }` (`lib/reactor/src/lib.rs`). That sets `IOSQE_ASYNC` on every positioned `Op::Read`, forcing the kernel to punt every file read to an `io-wq` worker thread instead of attempting it inline during `io_uring_enter()`.

### Why `punt_reads: true` exists
Without `IOSQE_ASYNC`, a buffered `IORING_OP_READ` that misses the page cache — or hits an extent lookup, folio lock, FUSE daemon, or network filesystem (SMB/NFS) — can block inside `io_uring_enter()`. On a shared reactor thread that causes two problems:
1. **Timer and wake jitter:** Playback timers, audio/video pacing, and cancel/seek wakes are stalled behind the disk wait.
2. **Batch head-of-line blocking:** In `OpenBatch` (or any deep queue), if SQE #1 blocks inside `io_uring_enter()`, SQEs #2..#N in the same submission batch aren't handed to the block layer until SQE #1 finishes.

### What unconditional punting costs
`IOSQE_ASYNC` pays an `io-wq` worker wakeup and context switch on **every** positioned read, even when the bytes are already in the Linux page cache (`stein-io` measures cached reads at **4–5x slower** when punted).

That tax hits the exact cases where `profluens` otherwise excels:
- Warm startup & repeated opens (`OpenAt` / `OpenBatch` / `Mp4SparseAt`)
- Rapid scrubbing over recently visited regions
- Sequential `FileSrc` playback once Linux's `POSIX_FADV_SEQUENTIAL` readahead catches up and serves subsequent windows straight from the page cache

The goal is to get **inline page-cache speed when pages are resident** while keeping **`io_uring_enter()` strictly non-blocking when they are not**.

---

## Approach 1 (Recommended): `RWF_NOWAIT` Fast Path + Per-FD Hysteresis

Instead of guessing whether a read will block, ask the kernel to try non-blocking inline first with `RWF_NOWAIT`, and punt to `io-wq` (`IOSQE_ASYNC`) only on misses — with a small per-fd hysteresis state machine so sustained cold reads don't pay a double-submit on every op.

### 1. Minimal `stein-io` addition

`stein-io::queue::Queue` already supports per-op punting via `Queue::push_punted()` (`crates/stein-io/src/queue.rs`). Adding a non-blocking buffered read option requires only passing `libc::RWF_NOWAIT` on the SQE (`opcode::Read::rw_flags` / `opcode::ReadFixed::rw_flags`):

- Either a `nowait: bool` field on `queue::Op::Read` (or a `Queue::push_nowait` helper alongside `Queue::push_punted`).
- Ignored / unsupported on non-Linux readiness backends (which don't use `io_uring`).

Turn off the ring-wide blunt switch in `lib/reactor/src/lib.rs`:
```rust
let setup = Setup {
    want: Want::Uring,
    single_issuer: true,
    fixed_buffers: 0,
    punt_reads: false,
};
```

### 2. Filesystem classification once on `open()`

`OsReactor::file_of()` (`lib/reactor/src/path.rs`) already calls `disk::Reads::in_order()`, which runs `fstatfs(fd)` (`lib/reactor/src/disk.rs`). Extend that single `fstatfs` check to also return whether the filesystem supports non-blocking buffered `RWF_NOWAIT` reads:

- **Start permanently punted (`ReadPunt::Always`):**
  - Rotational block devices (`slow == true`, sysfs `queue/rotational == 1`): spinning-disk benchmarks showed that Linux `filemap_get_pages` still triggers synchronous readahead and extent lookups inline under `IOCB_NOWAIT`, stalling `io_uring_enter()` for 78 to 305 ms.
  - `FUSE_SUPER_MAGIC` (`0x65735546`)
  - `SMB2_SUPER_MAGIC` (`0xFE534D42`) / `CIFS_SUPER_MAGIC` (`0xFF534D42`)
  - `NFS_SUPER_MAGIC` (`0x6969`)
  - `MSDOS_SUPER_MAGIC` (`0x4D44`) / `EXFAT_SUPER_MAGIC` (`0x2011BAB0`)
  - `NTFS3_SUPER_MAGIC` (`0x7366746E`) / `NTFS_SB_MAGIC` (`0x5346544E`)
  - Any unknown filesystem falls back cleanly on the first `-EOPNOTSUPP` (see below).
- **Start in adaptive inline mode (`ReadPunt::Inline`):**
  - Local non-rotational filesystems with `FMODE_NOWAIT` buffered reads (`ext4`, `xfs`, `btrfs`, `tmpfs`, `f2fs`, etc.), plus runtime submit-latency backoff and `Always` latching (`>= 10 ms`) for devices like USB HDD enclosures that misreport `rotational = 0`.

### 3. Per-`Slot` hysteresis state machine

Add a compact `ReadPunt` state to `Slot` in `lib/reactor/src/lib.rs`:

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadPunt {
    /// Try `RWF_NOWAIT` inline. `misses` counts consecutive `-EAGAIN` / partial hits.
    Inline { misses: u8 },
    /// Submit directly with `push_punted` (`IOSQE_ASYNC`). Every `PROBE_EVERY` reads,
    /// send one `RWF_NOWAIT` probe to detect when cache/readahead catches up.
    Punted { until_probe: u8 },
    /// Filesystem does not support `RWF_NOWAIT` (or returned `EOPNOTSUPP`).
    Always,
}
```

Suggested starting constants (tune with benchmarks):
- `MISS_THRESHOLD: u8 = 3` (flip `Inline -> Punted` after 3 consecutive misses)
- `PROBE_EVERY: u8 = 32` (while `Punted`, try 1 `RWF_NOWAIT` probe every 32 reads)

#### Submission decision (`OsReactor::start` in `lib/reactor/src/ops.rs`)
For `Op::Read` on `Tag::File`:
- `ReadPunt::Always` → `q.push_punted(op, idx)` (`IOSQE_ASYNC`, no `RWF_NOWAIT`)
- `ReadPunt::Inline { .. }` → `q.push_nowait(op, idx)` (`RWF_NOWAIT`, no `IOSQE_ASYNC`)
- `ReadPunt::Punted { until_probe: 0 }` → reset `until_probe = PROBE_EVERY` and send one `q.push_nowait(op, idx)` probe
- `ReadPunt::Punted { until_probe }` → decrement `until_probe` and send `q.push_punted(op, idx)`

Track on `Pending` whether the in-flight attempt used `nowait: bool` (1 bit/bool).

#### Completion handling (`OsReactor::landed_read` in `lib/reactor/src/ops.rs`)

When a `nowait == true` read lands:

| Kernel CQE result | Meaning | Action |
| --- | --- | --- |
| `Ok(n)` where `n == requested` (or `offset + n >= file_len`) | Full page-cache hit (or real EOF) | Set `slot.punt = ReadPunt::Inline { misses: 0 }`. Finish op normally — **zero `io-wq` wakeup!** |
| `Err(Errno::AGAIN)` | Cache miss (or locked folio) | Record a miss (`misses += 1`; if `>= MISS_THRESHOLD`, flip to `Punted { until_probe: PROBE_EVERY }`). Re-submit the **same** `Pending` immediately with `push_punted` (no `RWF_NOWAIT`). |
| `Ok(n)` where `0 < n < requested` | **Partial page-cache hit** (prefix cached, tail missing) *or* file shrank | Advance `p.progress += n` (just like `landed_write`), record a miss, and re-submit the remainder `(offset + p.progress, at + p.progress, len - p.progress)` via `push_punted` (no `RWF_NOWAIT`). If the punted follow-up returns `Ok(0)`, that confirms real EOF and finishes with `Ok(p.progress)`. |
| `Ok(0)` | EOF (file offset at/past end) | Finish normally with `Ok(p.progress)`. |
| `Err(Errno::OPNOTSUPP)` or `Err(Errno::INVAL)` | FS / kernel doesn't support `RWF_NOWAIT` on this fd | Permanently set `slot.punt = ReadPunt::Always` and re-submit via `push_punted`. |

> **Important detail on partial cache hits:** Linux `filemap_read` with `IOCB_NOWAIT` copies any leading resident folios and returns a short positive count rather than `-EAGAIN` when the tail misses. Handling `0 < n < requested` inside `OsReactor::landed_read` (advancing `p.progress` and punting the remainder) keeps short-read repair completely transparent to `FileSrc` and `OpenBatch`, and guarantees they never misinterpret a partial cache hit as EOF or trigger `FileSrc::abandon_from()`.

#### Optional seek / mode hint
- On `OpenMode::Random` (used by `OpenBatch`), `MISS_THRESHOLD = 2` is ideal: if a library is cold on disk, each file quickly avoids extra `-EAGAIN` round-trips, while a warm library runs 100% inline.
- When `FileSrc` seeks (a non-contiguous jump in `offset`), optionally resetting `until_probe = 0` lets the first post-seek read probe inline in case the user is scrubbing back into already-cached regions.

### Why this handles every workload cleanly

| Workload | Behavior |
| --- | --- |
| **Warm page cache** (re-opens, repeated seeks, hot library scan) | 100% inline `RWF_NOWAIT` hits — 4–5x lower per-read overhead, 0 `io-wq` wakeups |
| **Sequential `FileSrc` playback on cold file** | First 2–3 windows punt; once kernel `POSIX_FADV_SEQUENTIAL` readahead pulls ahead of playback, the next probe hits and switches steady-state playback to inline |
| **Cold random seeks / cold `OpenBatch` (non-rotational local FS)** | On non-rotational local storage, most cold misses return `-EAGAIN` quickly and punt while siblings punt directly; if kernel readahead or metadata lookups stall inline, submit-latency guards back off (`>= 2 ms`) and latch `ReadPunt::Always` (`>= 10 ms`) |
| **Rotational HDD / FUSE / SMB / NFS / FAT / NTFS** | Permanently punted (`ReadPunt::Always`) from open (or first `EOPNOTSUPP`) to avoid blocking the reactor |

---

## Approach 2 (Simpler Fallback, Zero `stein-io` Changes): FS + Submit-Latency Heuristic

If you want to experiment before adding `RWF_NOWAIT` to `stein-io`, you can still drop ring-wide `punt_reads: true` and choose between `Queue::push()` and `Queue::push_punted()` inside `OsReactor`:

1. **Always `push_punted` when:**
   - `slot.ordered` is true (rotational disk or FUSE) or `fstatfs` reports a network FS (`SMB`/`CIFS`/`NFS`).
   - Or the reactor is submitting a multi-file batch (`self.waiting.len() > 0` / multiple file reads queued together) and the previous submit was slow.
2. **Use inline `q.push` on local SSD/NVMe/tmpfs**, timing `self.q.submit()` (or individual read completion latency on that `Slot`):
   - If a submit blocks for `> 250–500 µs`, flip `slot.punt = Punted { until_probe: 32 }` so cold reads move to `io-wq`.
   - Every 32 reads, try one inline read again; if it finishes in `< 50 µs`, stay inline.

**Tradeoff vs. Approach 1:**
- **Pro:** Zero changes to `stein-io` and no short-read continuation logic in `landed_read`.
- **Con:** The *first* cold cache miss (or cold extent read) before the heuristic trips can still block `io_uring_enter()` once, stalling timers or sibling SQEs in a cold batch. Approach 1 (`RWF_NOWAIT` on non-rotational local filesystems, paired with `ReadPunt::Always` on rotational/FUSE/network storage and submit-latency backoff/latching) avoids most cold page-cache stalls while bounding edge cases where kernel metadata or readahead paths still block inline.

---

## Files to Touch (Approach 1)

1. **`../steinlibs/crates/stein-io/src/queue.rs` & `src/queue/uring.rs`**
   - Expose `RWF_NOWAIT` on `Op::Read` (e.g., `Queue::push_nowait` or a flag on `Op::Read`), wiring `.rw_flags(libc::RWF_NOWAIT)` on `opcode::Read` / `opcode::ReadFixed`.
2. **`lib/reactor/src/disk.rs`**
   - Extend the existing `fstatfs` helper to report `supports_nowait(fd)` alongside `in_order(fd, dev)` (no extra syscall).
3. **`lib/reactor/src/lib.rs`**
   - Set `punt_reads: false` in `queue()`.
   - Add `punt: ReadPunt` to `Slot` and `nowait: bool` to `Pending`.
4. **`lib/reactor/src/path.rs`**
   - Initialize `s.punt` in `file_of()` from `disk::supports_nowait`.
5. **`lib/reactor/src/ops.rs`**
   - Dispatch `Op::Read` to `push_nowait` vs `push_punted` based on `Slot::punt`.
   - Update `landed_read()` to handle `-EAGAIN`, `-EOPNOTSUPP`, and partial-hit short reads (`0 < n < requested`) by advancing `p.progress` and re-submitting the remainder via `push_punted`.

---

## Implementation Notes & Optimizations

Implemented across `stein-io` and `profluens-reactor` using Approach 1 plus the following refinements:

1. **`stein-io` `PushMode` + `Queue::push_nowait()`**: Replaced the per-slot `punt: bool` with a 1-byte `PushMode` (`Normal`, `Punted`, `Nowait`). `push_nowait()` sets `libc::RWF_NOWAIT` on `opcode::Read` and `opcode::ReadFixed` without `IOSQE_ASYNC`, and preserves the mode across `link()` chains.
2. **Inline per-device cache (`DeviceCache`, 16 entries, zero heap allocation)**:
   - Caches `fstatfs` + sysfs `rotational` (and btrfs device ioctl) results per `st_dev`, eliminating 3 to 5 synchronous syscalls per `open()` in `OpenBatch`.
   - Rotational HDDs (`slow == true`, along with FUSE) start directly in `ReadPunt::Always`. Spinning-disk benchmarks showed that Linux `filemap_get_pages` still triggers `page_cache_sync_ra`/`page_cache_async_ra` and extent lookups inline under `IOCB_NOWAIT`, stalling `io_uring_enter()` for 78 to 305 ms on HDDs.
   - Uses a 3-state `DeviceTemp` (`Unknown`, `Warm`, `Cold`) for `OpenMode::Random` on non-rotational devices: wave-1 sends 1 inline probe while siblings punt directly, flipping to `Warm` on a hit or `Cold` (backoff probes 8 -> 16 -> 32) on a miss.
   - Latches `nowait = false` per `st_dev` on `EOPNOTSUPP`/`EINVAL` or a >10 ms submit stall (catching USB HDD enclosures that misreport `rotational = 0`).
3. **Adaptive probe backoff, warming confirmation, & seek reset (`lib/reactor/src/punt.rs`)**:
   - While `Punted`, probe interval doubles on failed probes (`4 -> 8 -> 16 -> 32`).
   - A probe hit enters `Warming` (allowing 1 verification read inline while concurrent reads punt) before reopening full `Inline` depth, eliminating depth-8 miss bursts on cold NVMe streams.
   - Tracks `last_read_end` per slot so a non-contiguous seek on a sequential file resets `until_probe = 0` to catch scrubs into cached regions.
   - Submit latency guard in `OsReactor::submit_ring()` and `park()` backs off on >=2 ms stalls and latches `Always` on >=10 ms stalls.
4. **Clamped length & `PartialPunted` EOF disambiguation**:
   - `start_file_read` and `landed_read` compare `n` against the buffer-clamped requested length (`min(len, capacity - at)`), avoiding false short-read retries when callers pass `len = u32::MAX`.
   - Short `RWF_NOWAIT` reads (`0 < n < requested`) advance `progress` and re-submit the remainder via `push_punted` in state `ReadTry::PartialPunted`. If the punted follow-up returns `Ok(0)`, it confirms real EOF (counted as a hit, not a miss) and stays safe for `GrowingFileSrc`.
5. **Concurrency/size crossover (`CONCURRENT_INLINE_MAX_BYTES = 16 KiB`)**:
   - Benchmarks on NVMe showed that large (`64 KiB`) concurrent reads at depth 8 to 32 run 2x to 3x faster with `IOSQE_ASYNC` (24.7 GB/s vs 8.5 GB/s on `stream warm`, 3.7 ms vs 6.9 ms on `batch warm`) because `io-wq` parallelizes `copy_to_user` across CPU cores and keeps reactor timer jitter minimal.
   - Reads `<= 16 KiB` (small probes/headers) or reads with no other active non-cancelling file ops in flight (`file_active_ops == 0`, excluding cancelling ops and `fadvise`/`sync_file_range` hints) use `RWF_NOWAIT` inline to avoid the `io-wq` wakeup tax; larger reads when `file_active_ops > 0` go straight to `push_punted`.
6. **Urgent retry flush in `OsReactor::flush()`**:
   - Miss and partial-hit retries set `self.urgent = true`. When `flush()` reaps a miss while also returning completions in `self.done`, it submits the punted retries immediately so disk I/O overlaps with caller CPU work.
7. **Runtime policy & counters**:
   - `OsReactor::set_punting(ReadPunting::Adaptive | ReadPunting::Always)` and `OsReactor::punt_stats() -> PuntStats` allow A/B benchmarking in the same binary (`lib/reactor/examples/punt_bench.rs`).

---

## Verification & Benchmarks

Before shipping, measure all five regimes (and check `stein-arena::Counting` for zero steady-state allocations):

1. **Hot-cache `OpenBatch` (1,000+ MP4/MKV files):** Compare wall time and `io-wq` context switches (`perf stat -e cs`) against `punt_reads: true`.
2. **Cold-cache `OpenBatch` (`echo 3 > /proc/sys/vm/drop_caches` on NVMe and HDD):** Confirm `io_uring_enter()` submit latency stays sub-millisecond and batch parallelism doesn't regress.
3. **Sequential `FileSrc` playback (cold start → warm readahead):** Verify the periodic probe flips back to `Inline` once readahead catches up, and verify zero false EOFs on partial cache hits (add a unit test that populates the first page of a file in cache and drops the second page with `POSIX_FADV_DONTNEED`, then reads across the boundary).
4. **Playback + timer jitter test:** Run a cold-disk reader alongside a 1 ms periodic timer on the same `OsReactor` and assert max timer overshoot stays bounded (no disk-seek stalls inside `io_uring_enter()`).
5. **FUSE / tmpfs / ext4 / btrfs matrix:** Verify `FUSE` starts in `Always`, `tmpfs`/`ext4`/`btrfs` start in `Inline`, and simulated `EOPNOTSUPP` permanently latches `Always`.
