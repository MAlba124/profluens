//! Benchmark adaptive `RWF_NOWAIT` read punting against unconditional `IOSQE_ASYNC`.
//!
//! Run on NVMe or a mounted HDD partition, for example
//! `cargo run --release -p profluens-reactor --example punt_bench -- --dir
//! /run/media/merb/vol2/pf-punt-bench`

// Benchmark harness creates fixture files and times runs directly.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use profluens_core::buffer::{Buffer, BufferFlags};
use profluens_core::id::{ElementId, FormatId};
use profluens_core::io::{
    Handle, IoError, IoResult, Name, Op, OpId, OpenMode, Reactor, Submission,
};
use profluens_core::memory::Pool;
use profluens_core::time::Timestamp;
use profluens_reactor::{OsReactor, POSIX_FADV_DONTNEED, PuntStats, ReadPunting, Want, fadvise};

const BATCH_FILE_BYTES: usize = 128 * 1024;
const BATCH_HEAD_BYTES: u32 = 64 * 1024;
const BATCH_TAIL_BYTES: u32 = 16 * 1024;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;
const STREAM_DEPTH: usize = 8;
const PARK_TIMEOUT: Duration = Duration::from_millis(50);

#[derive(Debug)]
enum BenchError {
    Usage(String),
    Io(io::Error),
    Reactor(IoError),
    Verify(String),
}

impl fmt::Display for BenchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(msg) => write!(formatter, "usage error ({msg})"),
            Self::Io(err) => write!(formatter, "io error ({err})"),
            Self::Reactor(err) => write!(formatter, "reactor error ({err})"),
            Self::Verify(msg) => write!(formatter, "verification failed ({msg})"),
        }
    }
}

impl From<io::Error> for BenchError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<IoError> for BenchError {
    fn from(err: IoError) -> Self {
        Self::Reactor(err)
    }
}

struct Config {
    dir: PathBuf,
    files: usize,
    stream_mib: usize,
    depth: usize,
    keep: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            dir: std::env::temp_dir().join("pf-punt-bench"),
            files: 256,
            stream_mib: 128,
            depth: 32,
            keep: false,
        }
    }
}

struct RunSummary {
    elapsed: Duration,
    max_run_once: Duration,
    submits: u64,
    waits: u64,
    punt: PuntStats,
    total_bytes: u64,
}

fn parse_args() -> Result<Config, BenchError> {
    let mut cfg = Config::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dir" => {
                let value =
                    args.next().ok_or_else(|| BenchError::Usage("--dir needs path".into()))?;
                cfg.dir = PathBuf::from(value);
            }
            "--files" => {
                let value =
                    args.next().ok_or_else(|| BenchError::Usage("--files needs count".into()))?;
                cfg.files = value
                    .parse()
                    .map_err(|_| BenchError::Usage(format!("bad --files value {value}")))?;
            }
            "--stream-mib" => {
                let value = args
                    .next()
                    .ok_or_else(|| BenchError::Usage("--stream-mib needs MiB".into()))?;
                cfg.stream_mib = value
                    .parse()
                    .map_err(|_| BenchError::Usage(format!("bad --stream-mib value {value}")))?;
            }
            "--depth" => {
                let value =
                    args.next().ok_or_else(|| BenchError::Usage("--depth needs count".into()))?;
                cfg.depth = value
                    .parse()
                    .map_err(|_| BenchError::Usage(format!("bad --depth value {value}")))?;
            }
            "--keep" => cfg.keep = true,
            "--help" | "-h" => {
                return Err(BenchError::Usage(
                    "options --dir <path> --files <N> --stream-mib <M> --depth <D> --keep".into(),
                ));
            }
            other => return Err(BenchError::Usage(format!("unknown arg {other}"))),
        }
    }
    Ok(cfg)
}

fn bare_buffer(pool: &Pool) -> Buffer {
    let mut memory = pool.acquire();
    memory.set_len(0);
    Buffer {
        memory,
        pts: Timestamp::NONE,
        dts: Timestamp::NONE,
        duration: Timestamp::NONE,
        flags: BufferFlags::empty(),
        format: FormatId(0),
        sync: None,
    }
}

struct RunDir {
    path: PathBuf,
    owned_files: Vec<PathBuf>,
    keep: bool,
}

impl RunDir {
    fn create(parent: &Path, keep: bool) -> Result<Self, BenchError> {
        fs::create_dir_all(parent)?;
        let pid = std::process::id();
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |dur| dur.as_nanos());
        for attempt in 0u32..64 {
            let candidate = parent.join(format!("run-{pid}-{stamp}-{attempt}"));
            match fs::create_dir(&candidate) {
                Ok(()) => return Ok(Self { path: candidate, owned_files: Vec::new(), keep }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(BenchError::Io(err)),
            }
        }
        Err(BenchError::Verify("could not create unique run directory".into()))
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn register_file(&mut self, file_path: PathBuf) -> PathBuf {
        self.owned_files.push(file_path.clone());
        file_path
    }

    fn cleanup(&mut self) {
        if self.keep {
            return;
        }
        for file_path in self.owned_files.drain(..) {
            let _ = fs::remove_file(file_path);
        }
        let _ = fs::remove_dir(&self.path);
    }
}

impl Drop for RunDir {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn ensure_fixtures(
    cfg: &Config,
    run_dir: &mut RunDir,
) -> Result<(Vec<PathBuf>, PathBuf), BenchError> {
    let pattern: Vec<u8> = (0..STREAM_CHUNK_BYTES).map(|index| (index % 251) as u8).collect();
    let mut batch_paths = Vec::with_capacity(cfg.files);
    for file_index in 0..cfg.files {
        let path = run_dir.register_file(run_dir.path().join(format!("batch_{file_index:04}.bin")));
        let mut file = File::create(&path)?;
        for _ in 0..(BATCH_FILE_BYTES / STREAM_CHUNK_BYTES) {
            file.write_all(&pattern)?;
        }
        file.sync_data()?;
        batch_paths.push(path);
    }
    let stream_path = run_dir.register_file(run_dir.path().join("stream.bin"));
    let target_len = (cfg.stream_mib as u64) * 1024 * 1024;
    let mut file = File::create(&stream_path)?;
    let chunks = target_len / STREAM_CHUNK_BYTES as u64;
    for _ in 0..chunks {
        file.write_all(&pattern)?;
    }
    file.sync_data()?;
    Ok((batch_paths, stream_path))
}

fn evict_path(path: &Path) -> Result<(), BenchError> {
    let file = File::open(path)?;
    file.sync_all()?;
    fadvise(file.as_raw_fd(), 0, 0, POSIX_FADV_DONTNEED)?;
    Ok(())
}

fn evict_all(paths: &[PathBuf]) -> Result<(), BenchError> {
    for path in paths {
        evict_path(path)?;
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BatchPhase {
    Idle,
    Opening,
    Head,
    Tail,
}

struct BatchSlot {
    phase: BatchPhase,
    handle: Handle,
}

struct BatchState<'a> {
    slots: Vec<BatchSlot>,
    free_slots: Vec<usize>,
    subs: Vec<Submission>,
    pool: &'a Pool,
    next_op: u64,
    total_bytes: u64,
}

impl BatchState<'_> {
    fn handle_completion(
        &mut self,
        element: ElementId,
        comp: profluens_core::io::Completion,
    ) -> Result<(), BenchError> {
        if comp.user == 4 {
            return Ok(());
        }
        let slot_idx = element.0 as usize;
        let slot = &mut self.slots[slot_idx];
        match (slot.phase, comp.result) {
            (BatchPhase::Opening, IoResult::File { handle, .. }) => {
                slot.handle = handle;
                slot.phase = BatchPhase::Head;
                self.subs.push(Submission {
                    op: OpId(self.next_op),
                    element,
                    kind: Op::Read { handle, offset: 0, at: 0, len: BATCH_HEAD_BYTES },
                    buf: Some(bare_buffer(self.pool)),
                    user: 2,
                    fd: None,
                });
                self.next_op += 1;
                Ok(())
            }
            (BatchPhase::Head, IoResult::Ok(bytes)) => {
                self.total_bytes += bytes as u64;
                slot.phase = BatchPhase::Tail;
                let tail_offset = (BATCH_FILE_BYTES - BATCH_TAIL_BYTES as usize) as u64;
                self.subs.push(Submission {
                    op: OpId(self.next_op),
                    element,
                    kind: Op::Read {
                        handle: slot.handle,
                        offset: tail_offset,
                        at: 0,
                        len: BATCH_TAIL_BYTES,
                    },
                    buf: comp.buf.or_else(|| Some(bare_buffer(self.pool))),
                    user: 3,
                    fd: None,
                });
                self.next_op += 1;
                Ok(())
            }
            (BatchPhase::Tail, IoResult::Ok(bytes)) => {
                self.total_bytes += bytes as u64;
                let closing = slot.handle;
                slot.handle = Handle::NONE;
                slot.phase = BatchPhase::Idle;
                self.subs.push(Submission {
                    op: OpId(self.next_op),
                    element,
                    kind: Op::Close { handle: closing },
                    buf: None,
                    user: 4,
                    fd: None,
                });
                self.next_op += 1;
                self.free_slots.push(slot_idx);
                Ok(())
            }
            (_, IoResult::Err(err)) => Err(BenchError::Reactor(err)),
            _ => Err(BenchError::Verify("unexpected batch completion".into())),
        }
    }
}

fn run_batch_bench(
    paths: &[PathBuf],
    depth: usize,
    punting: ReadPunting,
    cold: bool,
) -> Result<RunSummary, BenchError> {
    if cold {
        evict_all(paths)?;
    }
    let mut reactor = OsReactor::on(Want::Uring)?;
    reactor.set_punting(punting);
    let pool = Pool::new(BATCH_HEAD_BYTES as usize);
    let slot_count = depth.clamp(1, paths.len().max(1));
    let mut state = BatchState {
        slots: (0..slot_count)
            .map(|_| BatchSlot { phase: BatchPhase::Idle, handle: Handle::NONE })
            .collect(),
        free_slots: (0..slot_count).rev().collect(),
        subs: Vec::with_capacity(slot_count * 2),
        pool: &pool,
        next_op: 1,
        total_bytes: 0,
    };
    let mut names = Vec::with_capacity(slot_count * 128);
    let mut comps = Vec::with_capacity(slot_count * 2);
    let mut next_path = 0usize;
    let mut max_run_once = Duration::ZERO;
    let started = Instant::now();

    loop {
        while next_path < paths.len() {
            let Some(slot_idx) = state.free_slots.pop() else { break };
            let raw_bytes = paths[next_path].as_os_str().as_encoded_bytes();
            let name = Name { off: names.len() as u32, len: raw_bytes.len() as u32 };
            names.extend_from_slice(raw_bytes);
            state.slots[slot_idx].phase = BatchPhase::Opening;
            state.subs.push(Submission {
                op: OpId(state.next_op),
                element: ElementId(slot_idx as u32),
                kind: Op::Open { path: name, mode: OpenMode::Random },
                buf: None,
                user: 1,
                fd: None,
            });
            state.next_op += 1;
            next_path += 1;
        }
        if state.free_slots.len() == slot_count {
            break;
        }
        reactor.submit(&mut state.subs, &names);
        names.clear();
        let step_start = Instant::now();
        reactor.run_once(&mut comps);
        max_run_once = max_run_once.max(step_start.elapsed());
        if comps.is_empty() {
            reactor.park(PARK_TIMEOUT);
            continue;
        }
        for (element, comp) in comps.drain(..) {
            state.handle_completion(element, comp)?;
        }
    }
    reactor.submit(&mut state.subs, &names);
    while !reactor.is_idle() {
        reactor.run_once(&mut comps);
        if comps.is_empty() {
            reactor.park(PARK_TIMEOUT);
        }
    }
    let enters = reactor.enters();
    Ok(RunSummary {
        elapsed: started.elapsed(),
        max_run_once,
        submits: enters.submits,
        waits: enters.waits,
        punt: reactor.punt_stats(),
        total_bytes: state.total_bytes,
    })
}

fn open_on_reactor(
    reactor: &mut OsReactor,
    path: &Path,
    mode: OpenMode,
) -> Result<(Handle, u64), BenchError> {
    let raw_bytes = path.as_os_str().as_encoded_bytes();
    let name = Name { off: 0, len: raw_bytes.len() as u32 };
    let mut subs = vec![Submission {
        op: OpId(1),
        element: ElementId(0),
        kind: Op::Open { path: name, mode },
        buf: None,
        user: 1,
        fd: None,
    }];
    let mut comps = Vec::new();
    reactor.submit(&mut subs, raw_bytes);
    loop {
        reactor.run_once(&mut comps);
        if let Some((_, comp)) = comps.drain(..).next() {
            return match comp.result {
                IoResult::File { handle, len, .. } => Ok((handle, len)),
                IoResult::Err(err) => Err(BenchError::Reactor(err)),
                _ => Err(BenchError::Verify("unexpected open result".into())),
            };
        }
        reactor.park(PARK_TIMEOUT);
    }
}

fn run_stream_bench(
    path: &Path,
    punting: ReadPunting,
    cold: bool,
) -> Result<RunSummary, BenchError> {
    if cold {
        evict_path(path)?;
    }
    let mut reactor = OsReactor::on(Want::Uring)?;
    reactor.set_punting(punting);
    let (handle, file_len) = open_on_reactor(&mut reactor, path, OpenMode::Read)?;
    let pool = Pool::new(STREAM_CHUNK_BYTES);
    let mut subs = Vec::with_capacity(STREAM_DEPTH);
    let mut comps = Vec::with_capacity(STREAM_DEPTH);
    let mut next_offset = 0u64;
    let mut next_op = 2u64;
    let mut in_flight = 0usize;
    let mut total_bytes = 0u64;
    let mut max_run_once = Duration::ZERO;
    let started = Instant::now();

    loop {
        while in_flight < STREAM_DEPTH && next_offset < file_len {
            let want = (file_len - next_offset).min(STREAM_CHUNK_BYTES as u64) as u32;
            subs.push(Submission {
                op: OpId(next_op),
                element: ElementId(0),
                kind: Op::Read { handle, offset: next_offset, at: 0, len: want },
                buf: Some(bare_buffer(&pool)),
                user: next_op,
                fd: None,
            });
            next_op += 1;
            next_offset += u64::from(want);
            in_flight += 1;
        }
        if !subs.is_empty() {
            reactor.submit(&mut subs, &[]);
        }
        if in_flight == 0 {
            break;
        }
        let step_start = Instant::now();
        reactor.run_once(&mut comps);
        max_run_once = max_run_once.max(step_start.elapsed());
        if comps.is_empty() {
            reactor.park(PARK_TIMEOUT);
            continue;
        }
        for (_, comp) in comps.drain(..) {
            in_flight = in_flight.saturating_sub(1);
            match comp.result {
                IoResult::Ok(bytes) => total_bytes += bytes as u64,
                IoResult::Err(err) => return Err(BenchError::Reactor(err)),
                _ => return Err(BenchError::Verify("unexpected stream completion".into())),
            }
        }
    }
    let enters = reactor.enters();
    Ok(RunSummary {
        elapsed: started.elapsed(),
        max_run_once,
        submits: enters.submits,
        waits: enters.waits,
        punt: reactor.punt_stats(),
        total_bytes,
    })
}

fn run_timer_jitter_bench(path: &Path, punting: ReadPunting) -> Result<(), BenchError> {
    evict_path(path)?;
    let mut reactor = OsReactor::on(Want::Uring)?;
    reactor.set_punting(punting);
    let (handle, file_len) = open_on_reactor(&mut reactor, path, OpenMode::Read)?;
    let pool = Pool::new(STREAM_CHUNK_BYTES);
    let interval = Duration::from_millis(1);
    let budget = Duration::from_millis(1500);
    let mut subs = Vec::with_capacity(STREAM_DEPTH + 1);
    let mut comps = Vec::with_capacity(STREAM_DEPTH + 4);
    let mut overshoots_us = Vec::with_capacity(2048);
    let mut next_offset = 0u64;
    let mut next_op = 2u64;
    let mut in_flight = 0usize;
    let mut bytes_read = 0u64;
    let started = Instant::now();
    let mut timer_due = Instant::now() + interval;
    let mut timer_pending = true;
    subs.push(Submission {
        op: OpId(next_op),
        element: ElementId(1),
        kind: Op::Timer { after: interval },
        buf: None,
        user: 0,
        fd: None,
    });
    next_op += 1;

    loop {
        let still_reading = started.elapsed() < budget && next_offset < file_len;
        while still_reading && in_flight < 4 && next_offset < file_len {
            let want = (file_len - next_offset).min(STREAM_CHUNK_BYTES as u64) as u32;
            subs.push(Submission {
                op: OpId(next_op),
                element: ElementId(0),
                kind: Op::Read { handle, offset: next_offset, at: 0, len: want },
                buf: Some(bare_buffer(&pool)),
                user: 1,
                fd: None,
            });
            next_op += 1;
            next_offset += u64::from(want);
            in_flight += 1;
        }
        if !subs.is_empty() {
            reactor.submit(&mut subs, &[]);
        }
        if !still_reading && in_flight == 0 && !timer_pending {
            break;
        }
        reactor.run_once(&mut comps);
        if comps.is_empty() {
            let wait = reactor.due_in().unwrap_or(interval).min(interval);
            reactor.park(wait);
            continue;
        }
        for (_, comp) in comps.drain(..) {
            if comp.user == 0 {
                timer_pending = false;
                let late = Instant::now().saturating_duration_since(timer_due);
                overshoots_us.push(late.as_micros() as u64);
                if started.elapsed() < budget && (next_offset < file_len || in_flight > 0) {
                    timer_due = Instant::now() + interval;
                    timer_pending = true;
                    subs.push(Submission {
                        op: OpId(next_op),
                        element: ElementId(1),
                        kind: Op::Timer { after: interval },
                        buf: None,
                        user: 0,
                        fd: None,
                    });
                    next_op += 1;
                }
            } else {
                in_flight = in_flight.saturating_sub(1);
                match comp.result {
                    IoResult::Ok(bytes) => bytes_read += bytes as u64,
                    IoResult::Err(err) => return Err(BenchError::Reactor(err)),
                    _ => {
                        return Err(BenchError::Verify("unexpected jitter read completion".into()));
                    }
                }
            }
        }
    }
    if overshoots_us.is_empty() {
        return Err(BenchError::Verify("timer jitter bench recorded zero timer ticks".into()));
    }
    overshoots_us.sort_unstable();
    let count = overshoots_us.len();
    let p50 = overshoots_us.get(count / 2).copied().unwrap_or(0);
    let p99 = overshoots_us.get((count * 99) / 100).copied().unwrap_or(0);
    let max_us = overshoots_us.last().copied().unwrap_or(0);
    let mib = bytes_read as f64 / (1024.0 * 1024.0);
    let label = if punting == ReadPunting::Always { "always  " } else { "adaptive" };
    println!(
        "jitter  {label}  ticks={count:4}  p50={p50:5}us  p99={p99:5}us  max={max_us:6}us  read={mib:6.1} MiB"
    );
    Ok(())
}

fn run_serial_small_bench(path: &Path, punting: ReadPunting) -> Result<RunSummary, BenchError> {
    let mut reactor = OsReactor::on(Want::Uring)?;
    reactor.set_punting(punting);
    let (handle, file_len) = open_on_reactor(&mut reactor, path, OpenMode::Random)?;
    let read_len = 4096u32;
    let ops_count = 4096u64;
    let pool = Pool::new(read_len as usize);
    let mut comps = Vec::with_capacity(4);
    let mut max_run_once = Duration::ZERO;
    let mut total_bytes = 0u64;
    let stride = (file_len / ops_count).max(u64::from(read_len)) & !4095;
    let started = Instant::now();

    for step in 0..ops_count {
        let offset = (step * stride) % file_len.saturating_sub(u64::from(read_len)).max(1);
        let mut subs = vec![Submission {
            op: OpId(10 + step),
            element: ElementId(0),
            kind: Op::Read { handle, offset, at: 0, len: read_len },
            buf: Some(bare_buffer(&pool)),
            user: step,
            fd: None,
        }];
        reactor.submit(&mut subs, &[]);
        loop {
            let step_start = Instant::now();
            reactor.run_once(&mut comps);
            max_run_once = max_run_once.max(step_start.elapsed());
            if let Some((_, comp)) = comps.pop() {
                match comp.result {
                    IoResult::Ok(bytes) => total_bytes += bytes as u64,
                    IoResult::Err(err) => return Err(BenchError::Reactor(err)),
                    _ => return Err(BenchError::Verify("unexpected serial completion".into())),
                }
                break;
            }
            reactor.park(PARK_TIMEOUT);
        }
    }
    let enters = reactor.enters();
    Ok(RunSummary {
        elapsed: started.elapsed(),
        max_run_once,
        submits: enters.submits,
        waits: enters.waits,
        punt: reactor.punt_stats(),
        total_bytes,
    })
}

fn run_partial_boundary_check(run_dir: &mut RunDir) -> Result<(), BenchError> {
    let path = run_dir.register_file(run_dir.path().join("partial_boundary.bin"));
    // Use 4 MiB so 2 MiB eviction crosses even large folios on Linux 6.x.
    let total_bytes = 4 * 1024 * 1024usize;
    let half = total_bytes / 2;
    let expected: Vec<u8> = (0..total_bytes).map(|index| ((index * 17) % 251) as u8).collect();
    fs::write(&path, &expected)?;
    let file = File::open(&path)?;
    file.sync_all()?;
    let mut scratch = vec![0u8; total_bytes];
    let mut reader = &file;
    reader.read_exact(&mut scratch)?;
    // Evict the second 2 MiB half so a 128 KiB read spanning the 2 MiB mark crosses cached->cold.
    fadvise(file.as_raw_fd(), half as u64, half as u64, POSIX_FADV_DONTNEED)?;
    drop(file);

    let mut reactor = OsReactor::on(Want::Uring)?;
    reactor.set_punting(ReadPunting::Adaptive);
    let (handle, _) = open_on_reactor(&mut reactor, &path, OpenMode::Random)?;
    let span = 128 * 1024usize;
    let start_offset = (half - span / 2) as u64;
    let pool = Pool::new(span);
    let mut comps = Vec::new();
    let mut subs = vec![Submission {
        op: OpId(10),
        element: ElementId(0),
        kind: Op::Read { handle, offset: start_offset, at: 0, len: u32::MAX },
        buf: Some(bare_buffer(&pool)),
        user: 0,
        fd: None,
    }];
    reactor.submit(&mut subs, &[]);
    loop {
        reactor.run_once(&mut comps);
        if let Some((_, comp)) = comps.pop() {
            if comp.result != IoResult::Ok(span) {
                return Err(BenchError::Verify(format!("short result {:?}", comp.result)));
            }
            let Some(buf) = comp.buf else {
                return Err(BenchError::Verify("missing read buffer".into()));
            };
            let want = &expected[start_offset as usize..start_offset as usize + span];
            if buf.memory.data() != want {
                return Err(BenchError::Verify("partial boundary byte mismatch".into()));
            }
            break;
        }
        reactor.park(PARK_TIMEOUT);
    }
    let stats = reactor.punt_stats();
    if stats.nowait_partials == 0 {
        if stats.punted_direct > 0 {
            println!(
                "partial boundary skipped (storage punts directly, hits={} misses={} partials={} punted={})",
                stats.nowait_hits, stats.nowait_misses, stats.nowait_partials, stats.punted_direct
            );
            return Ok(());
        }
        return Err(BenchError::Verify(format!(
            "partial boundary read did not exercise partial continuation (hits={} misses={} partials={} punted={})",
            stats.nowait_hits, stats.nowait_misses, stats.nowait_partials, stats.punted_direct
        )));
    }
    println!(
        "partial boundary ok  hits={}  misses={}  partials={}  punted={}",
        stats.nowait_hits, stats.nowait_misses, stats.nowait_partials, stats.punted_direct
    );
    Ok(())
}

fn print_summary(label: &str, rate_unit: &str, rate: f64, summary: &RunSummary) {
    let ms = summary.elapsed.as_secs_f64() * 1000.0;
    let max_us = summary.max_run_once.as_micros();
    let punt = summary.punt;
    println!(
        "{label:<16} {ms:8.2} ms  {rate:8.1} {rate_unit:<7} max_step={max_us:6}us  enters={}/{}  hits={} misses={} partials={} punted={}",
        summary.submits,
        summary.waits,
        punt.nowait_hits,
        punt.nowait_misses,
        punt.nowait_partials,
        punt.punted_direct,
    );
}

fn best_of<F>(rounds: usize, mut run_once_fn: F) -> Result<RunSummary, BenchError>
where
    F: FnMut() -> Result<RunSummary, BenchError>,
{
    let mut best = run_once_fn()?;
    for _ in 1..rounds {
        let candidate = run_once_fn()?;
        if candidate.elapsed < best.elapsed {
            best = candidate;
        }
    }
    Ok(best)
}

fn run() -> Result<(), BenchError> {
    let cfg = parse_args()?;
    let mut run_dir = RunDir::create(&cfg.dir, cfg.keep)?;
    println!(
        "dir={}  run_dir={}  files={}  stream_mib={}  depth={}",
        cfg.dir.display(),
        run_dir.path().display(),
        cfg.files,
        cfg.stream_mib,
        cfg.depth
    );
    let (batch_paths, stream_path) = ensure_fixtures(&cfg, &mut run_dir)?;

    for (cold, name) in [(true, "cold"), (false, "warm")] {
        let rounds = if cold { 1 } else { 3 };
        for (punting, mode) in
            [(ReadPunting::Always, "always"), (ReadPunting::Adaptive, "adaptive")]
        {
            let summary =
                best_of(rounds, || run_batch_bench(&batch_paths, cfg.depth, punting, cold))?;
            let rate = cfg.files as f64 / summary.elapsed.as_secs_f64().max(1e-9);
            print_summary(&format!("batch {name} {mode}"), "files/s", rate, &summary);
        }
    }

    for (cold, name) in [(true, "cold"), (false, "warm")] {
        let rounds = if cold { 1 } else { 3 };
        for (punting, mode) in
            [(ReadPunting::Always, "always"), (ReadPunting::Adaptive, "adaptive")]
        {
            let summary = best_of(rounds, || run_stream_bench(&stream_path, punting, cold))?;
            let mib = summary.total_bytes as f64 / (1024.0 * 1024.0);
            let rate = mib / summary.elapsed.as_secs_f64().max(1e-9);
            print_summary(&format!("stream {name} {mode}"), "MiB/s", rate, &summary);
        }
    }

    for (punting, mode) in [(ReadPunting::Always, "always"), (ReadPunting::Adaptive, "adaptive")] {
        let summary = best_of(3, || run_serial_small_bench(&stream_path, punting))?;
        let rate = 4096.0 / summary.elapsed.as_secs_f64().max(1e-9);
        print_summary(&format!("serial 4k {mode}"), "ops/s", rate, &summary);
    }

    run_timer_jitter_bench(&stream_path, ReadPunting::Always)?;
    run_timer_jitter_bench(&stream_path, ReadPunting::Adaptive)?;
    run_partial_boundary_check(&mut run_dir)?;
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("punt_bench failed ({err})");
            ExitCode::FAILURE
        }
    }
}
