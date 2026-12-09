# Matroska Demuxer & Index Optimizations for a Transcoding Service

## Context

In a transcoding service delivering over a slow network, network RTT and bandwidth are fixed ceilings — every millisecond shaved from container startup, index building, seeking, and scrubbing directly reduces time-to-first-frame.

`profluens_containers::mkv` is already fast (columnar SoA `Cues`, `MkvHeadAt` skipping `Attachments`, single-read tail `Cues` + `Tags`, adaptive `pull::Walk` windows, direct `CueRelativePosition` reads for sparse tracks). The notes below target the remaining CPU, memory-footprint, and I/O-round-trip costs that matter most when **many concurrent transcode workers** spin up pipelines per seek, scrub, or HLS/DASH segment.

See also: [`adaptive-read-punting.md`](./adaptive-read-punting.md) for eliminating `io-wq` context-switch overhead on cached and caught-up readahead reads.

---

## Priority 1: Eliminate Per-Run Index Rebuilds & Clones in `MkvDemux`

**Impact:** Saves **milliseconds per worker start / seek** on heavily-cued MKVs (e.g., Blu-ray remuxes with 30+ subtitle tracks and 100k–200k+ cue points).

### Current bottleneck (`plugins/containers/src/mkv/element.rs`)
Even when a worker starts with `MkvDemux::with_parsed(Arc<Parsed>)`, each new `MkvDemux` instance runs:
1. `cues_changed()` (`element.rs:1373`): allocates and computes from scratch:
   - `seek.ends: Vec<CueEnd>`
   - `seek.tails: Vec<Tail>`
   - `of_cues.spans: Vec<CaptionSpan>`
   - `of_cues.captions: Vec<Caption>` + `sort_unstable_by_key`
2. `publish()` → `cued_entries()` (`element.rs:1398, 1429`):
   - Runs `cue_entries_of()` (`index.rs:69`), allocating `keys`, `by_byte` (+ sort), `order` (+ sort), `text`, `BinaryHeap`, and `Vec<IndexEntry>`.
   - Clones `entries` and `captions` multiple times (`of.sets`, return from `cued_entries`, `self.rated = Some(index.clone())`, and `ctx.publish_index(index)`).

When a transcode worker only links video + 1 audio track, all subtitle cue work is wasted on every single worker spin-up.

### Improvements
1. **Share immutable `Cues`-derived data on `Arc<Parsed>`:**
   - Move track-independent summaries (`key_track`, `tails`, `aside` / placed caption tracks) into `Parsed` once at open time.
   - Change `profluens_core::pipeline::Index` to hold `Arc<[IndexEntry]>` and `Arc<[Caption]>` (instead of `Vec`), turning `publish()` and `self.rated` clones into O(1) refcount bumps.
2. **Skip unlinked subtitle work completely:**
   - Do not build `ends`, `spans`, or `captions` unless at least one subtitle/caption track is actually linked in the pipeline — or filter `cues.tracks()` to linked tracks *before* materializing `spans` / `captions`.
3. **Cache `Arc<[IndexEntry]>` per linked track set across workers:**
   - In a transcoding service, most workers over a file link the same `(video, audio[, sub])` set. Caching `(linked_mask, Arc<[IndexEntry]>)` on `Parsed` (or a small service-side wrapper) makes every subsequent segment/seek worker start with **zero cue sweeping and zero allocations**.

---

## Priority 2: Shrink `profluens_containers::mkv::Cues` (~20–24 B/cue → ~8–12 B/cue)

**Impact:** Cuts `Cues` RAM in half (allowing ~2× more movies' `Arc<Parsed>` to stay warm in memory), fits a typical 2-hour movie's video seek index (~3,000 cues → ~24–36 KiB) inside **L1d cache**, doubles timestamps per 64-byte cache line during `partition_point`, and speeds up cold `Cues::parse()`.

### Current layout (`plugins/containers/src/mkv/cues.rs`)
Per cue on a video track with `CueRelativePosition`:
- `times`: `u64` nanoseconds (8 B)
- `clusters`: `u64` byte offset (8 B)
- `relative`: `u32` (4 B)
- Optional `duration`: `u32` ticks or `u64` wide (4–8 B)
- **Total:** 20–24 B/cue.

### Improvements
1. **Store `times` as `u32` ticks (8 B → 4 B/cue):**
   - `Cues` already stores `tick: u64` (`TimestampScale`, typically `1_000_000` ns = 1 ms).
   - `u32::MAX` at 1 ms ticks is **49.7 days**. Keep a `WIDE` (`u64`) fallback only when a track's max tick exceeds `u32::MAX` (same pattern as `duration_at`).
   - In `TrackView::floor(t_ns)`, divide once (`let target = t_ns / self.tick;`) and binary-search the `u32` slice — **16 entries per 64-byte cache line instead of 8**.
2. **Store `clusters` as narrow `u32` or block-base + `u32` delta (8 B → ~4 B/cue):**
   - For files ≤ 4 GiB: store `clusters` directly as `u32` (matching `profluens_containers::mp4::stbl::Offsets::Narrow`).
   - For > 4 GiB 4K remuxes: store one `u64` base offset per 64 cues (`bases: Box<[u64]>`) and `u32` deltas `cluster[i] - bases[i >> 6]` (falling back to `u64` only if any 64-cue block spans ≥ 4 GiB). Lookup is `bases[i >> 6] + u64::from(deltas[i])` — branchless, ~4.125 B/cue even on 100 GB files.
3. **Cut `Cues::parse()` from 4 passes to 2 (or 1) + support track filtering:**
   - Currently `build()` calls `each_point()` twice (count pass + fill pass), and `each_point()` calls `children()` twice per `CuePoint` (once for `CUE_TIME`, once for `CUE_TRACK_POSITIONS`) (`cues.rs:419-440`) = **4 walks over every `CuePoint`**.
   - In ~99.9% of MKVs, `CUE_TIME` comes *before* `CUE_TRACK_POSITIONS`. Parse `CUE_TIME` and `CUE_TRACK_POSITIONS` in a single pass per `CuePoint`, falling back to a second scan of that `CuePoint` only if a `CueTrackPositions` appeared before `CueTime`.
   - Add an optional track-filter predicate/bitmask to `Cues::parse_for(...)` so a transcode job that only cares about specific tracks skips parsing and storing 30+ irrelevant subtitle tracks (5–10× less RAM and parse time on anime / Blu-ray remuxes).

---

## Priority 3: Avoid Extra First-Seek Continuation Reads on Fresh Transcode Workers

**Impact:** Eliminates an extra storage round-trip (~60 to 150 us on NVMe, 5 to 20 ms on HDD/SMB/FUSE) on the first seek of freshly spawned transcode workers when the keyframe fits within the `LEAD_MAX` (4 MiB) cap.

### 1. Pre-seed `key_bytes` / `walk.lead` from `Parsed`
- `MkvDemux` sizes the first post-seek read (`walk.lead`) using `key_bytes + key_bytes / 4 + LEAD_SLACK`, clamped to `[LEAD_MIN = 128 KiB, LEAD_MAX = 4 MiB]`. Typical keyframes below the 4 MiB cap arrive in one read, while frames exceeding the lead window still issue an explicit continuation read for the remaining bytes.
- However, `key_bytes` starts at `0` on every new `MkvDemux` instance. On 4K high-bitrate streams where IDR keyframes are 300 to 800 KiB, a fresh worker reads 128 KiB (or `bitrate * 150 ms`) and must issue a **second serial read** for the remainder of the IDR frame.
- **Fix:** Store an estimated/observed `key_bytes: u32` (e.g., seeded from `Cues` typical cluster size / video bitrate, or updated via an `AtomicU32` on `Parsed` after the first keyframe is observed) and initialize `MkvDemux.key_bytes` from it in `MkvDemux::with_parsed()`. Frames larger than `LEAD_MAX` will still fall back to the continuation read path.

### 2. Service-level session patterns (already supported by `profluens_containers::mkv`)
- **Cache `Arc<Opened>` / `Arc<Parsed>`** in an LRU cache keyed by `(file_id / inode, mtime, len)` so every seek, scrub, and HLS/DASH segment starts with **0 header reads and 0 Cues reads**.
- **Construct seek/segment workers with:**
  ```rust
  MkvDemux::with_parsed(parsed)
      .with_held_start()
      .without_extras()
  ```
  - `with_parsed`: reuses parsed tracks + `Cues` with zero re-parsing.
  - `with_held_start`: prevents reading byte 0 before the initial seek arrives.
  - `without_extras`: skips reading/parsing `Attachments` (fonts) and `Chapters` on workers that don't need them.

---

## Priority 4: Shrink Per-Worker `MkvDemux` Footprint

**Impact:** Faster worker construction and lower RSS / better cache locality when running dozens of concurrent transcodes.

In `plugins/containers/src/mkv/element.rs:1012-1230`:
- **`reader: MatroskaReader`** is embedded directly in `MkvDemux` even though pulled range-mode (`FileSrc`) uses `pull: Pulled` instead. Put `MatroskaReader` behind `Option<Box<MatroskaReader>>`, allocated only if pushed input arrives.
- **`side_buf: Box<[u8]>`** (`profluens_video::side::SIDE_CAP`) is eagerly allocated on every `MkvDemux`, even for SDR or audio-only streams that never carry `BlockAdditions`. Allocate lazily on first `t35` / side-data hit.
- **`pad_tracks`** clones each `Track` (including `codec_id`, `codec_private`, `language`, `name`) out of `Arc<Parsed>`. Storing only a `track_idx: u16` into `seek.parsed.tracks` (plus per-pad runtime state) avoids duplicating track metadata and `CodecPrivate` per worker.

---

## Transcoding Pipeline Note (Beyond the Demuxer)

Once demuxer startup and keyframe seek sit under **~0.1–0.5 ms** on NVMe:
- **Snap HLS/DASH segment starts & scrub previews to container keyframes (`IndexEntry.time_ns`)** wherever possible — decoding 1 IDR frame takes ~1–5 ms (HW) vs. 15–150 ms to decode 30–120 frames from the preceding IDR to a mid-GOP timestamp.
- **Avoid `io-wq` punts on hot cache / caught-up readahead** using the `RWF_NOWAIT` + hysteresis design in [`adaptive-read-punting.md`](./adaptive-read-punting.md).

---

## Suggested Files to Touch

| Item | Files |
| --- | --- |
| Share `OfCues` / `Arc<[IndexEntry]>` / skip unlinked subtitles | `core/src/pipeline.rs` (or `Index` definition), `plugins/containers/src/mkv/parsed.rs`, `plugins/containers/src/mkv/index.rs`, `plugins/containers/src/mkv/element.rs` |
| Narrow `u32` ticks + narrow/block-delta `clusters` + fast `Cues::parse` | `plugins/containers/src/mkv/cues.rs` |
| Seed `key_bytes` / `walk.lead` across workers | `plugins/containers/src/mkv/parsed.rs`, `plugins/containers/src/mkv/element.rs` |
| Trim `MkvDemux` per-worker struct & lazy buffers | `plugins/containers/src/mkv/element.rs` |
