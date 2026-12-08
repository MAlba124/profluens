//! Bounded background thread pool for blocking file and path syscalls on readiness backends
//! (`epoll` and `kqueue`), preserving per-handle and path-op FIFO order while keeping slow storage
//! off the reactor thread.

#![allow(clippy::disallowed_methods)]

use std::collections::VecDeque;
use std::ffi::{CStr, OsStr};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use profluens_core::buffer::Buffer;
use profluens_core::io::{OpenMode, Waker};
use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;

use crate::bell::EventBell;
use crate::hygiene::{
    Hint, POSIX_FADV_DONTNEED, POSIX_FADV_RANDOM, POSIX_FADV_SEQUENTIAL, SYNC_FILE_RANGE_WRITE,
};
use crate::sys;

const BASE_WORKERS: usize = 4;
const MAX_WORKERS: usize = 16;
const MAX_QUEUED: usize = 4096;
const INITIAL_QUEUE_CAP: usize = 64;
#[allow(clippy::unnecessary_cast)]
const S_IFMT: u32 = libc::S_IFMT as u32;
#[allow(clippy::unnecessary_cast)]
const S_IFREG: u32 = libc::S_IFREG as u32;
#[allow(clippy::unnecessary_cast)]
const S_IFDIR: u32 = libc::S_IFDIR as u32;
#[allow(clippy::unnecessary_cast)]
const S_IFIFO: u32 = libc::S_IFIFO as u32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JobTag {
    Op(u32),
    Hint(u32),
    Detached,
}

/// Serialization lane inside the pool. Non-cancelled path ops stay strictly FIFO, cancelled path
/// ops still serialize against overlapping paths, same-handle ops stay strictly FIFO even across
/// cancellations, and independent closes/adopts run freely.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lane {
    Path([u64; 2]),
    Slot(u32),
    Any,
}

/// Slot indices still held by stuck workers when `FilePool::quiesce` times out.
pub(crate) struct BusySlots {
    slots: [u32; MAX_WORKERS],
    len: usize,
}

impl BusySlots {
    const EMPTY: Self = Self { slots: [0; MAX_WORKERS], len: 0 };

    pub(crate) fn as_slice(&self) -> &[u32] {
        &self.slots[..self.len]
    }

    fn push_unique(&mut self, slot: u32) {
        if self.len < MAX_WORKERS && !self.slots[..self.len].contains(&slot) {
            self.slots[self.len] = slot;
            self.len += 1;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FileType {
    Regular,
    Pipe,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileStat {
    pub(crate) len: u64,
    pub(crate) dev: u64,
    pub(crate) file_type: FileType,
}

pub(crate) enum FileWork {
    Open {
        mode: OpenMode,
    },
    Adopt {
        fd: OwnedFd,
        mode: OpenMode,
    },
    Close {
        fd: OwnedFd,
    },
    Stat,
    Rename {
        half: usize,
    },
    Unlink,
    Read {
        fd: RawFd,
        offset: u64,
        at: usize,
        len: usize,
        buf: Buffer,
    },
    Write {
        fd: RawFd,
        offset: u64,
        skip: usize,
        buf: Buffer,
    },
    Hint {
        fd: RawFd,
        hint: Hint,
    },
}

pub(crate) type PathBlock = (u32, Box<[u8]>);

pub(crate) struct FileJob {
    pub(crate) tag: JobTag,
    pub(crate) lane: Lane,
    pub(crate) block: Option<PathBlock>,
    pub(crate) work: FileWork,
}

pub(crate) enum FileOutcome {
    Opened {
        fd: OwnedFd,
        mode: OpenMode,
        stat: Option<FileStat>,
    },
    NotAFile,
    Stat {
        len: u64,
    },
    Unit,
    Read {
        buf: Buffer,
        bytes: Result<usize, Errno>,
    },
    Write {
        buf: Buffer,
        bytes: Result<usize, Errno>,
    },
    Err(Errno),
}

pub(crate) struct FileDone {
    pub(crate) tag: JobTag,
    pub(crate) block: Option<PathBlock>,
    pub(crate) outcome: FileOutcome,
}

struct ActiveJob {
    tag: JobTag,
    lane: Lane,
    detached: bool,
}

struct PoolState {
    pending: VecDeque<FileJob>,
    active: Vec<ActiveJob>,
    completed: Vec<FileDone>,
    deferred_fds: Vec<OwnedFd>,
    in_flight: usize,
    live_workers: usize,
    detached_workers: usize,
    next_worker_id: usize,
    shutdown: bool,
    bell: Option<Arc<EventBell>>,
    waker: Option<Waker>,
    #[cfg(test)]
    stall_path: Option<Arc<TestGate>>,
    #[cfg(test)]
    max_write_chunk: Option<usize>,
}

impl PoolState {
    fn new() -> Self {
        Self {
            pending: VecDeque::with_capacity(INITIAL_QUEUE_CAP),
            active: Vec::with_capacity(MAX_WORKERS),
            completed: Vec::with_capacity(INITIAL_QUEUE_CAP),
            deferred_fds: Vec::new(),
            in_flight: 0,
            live_workers: 0,
            detached_workers: 0,
            next_worker_id: 0,
            shutdown: false,
            bell: None,
            waker: None,
            #[cfg(test)]
            stall_path: None,
            #[cfg(test)]
            max_write_chunk: None,
        }
    }

    fn lane_busy(&self, lane: Lane) -> bool {
        match lane {
            Lane::Any => false,
            Lane::Slot(slot_idx) => {
                self.active.iter().any(|entry| entry.lane == Lane::Slot(slot_idx))
            }
            Lane::Path(hashes) => self.active.iter().any(|entry| {
                matches!(
                    entry.lane,
                    Lane::Path(active_hashes)
                        if !entry.detached || path_overlaps(active_hashes, hashes)
                )
            }),
        }
    }

    fn next_runnable(&self) -> Option<usize> {
        self.pending.iter().position(|job| !self.lane_busy(job.lane))
    }
}

struct Shared {
    ready: AtomicBool,
    state: Mutex<PoolState>,
    work_cv: Condvar,
    done_cv: Condvar,
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            ready: AtomicBool::new(false),
            state: Mutex::new(PoolState::new()),
            work_cv: Condvar::new(),
            done_cv: Condvar::new(),
        }
    }
}

/// Test-only barrier that pauses open jobs inside workers until released.
#[cfg(test)]
pub(crate) struct TestGate {
    state: Mutex<(usize, bool)>,
    cv: Condvar,
}

#[cfg(test)]
impl TestGate {
    pub(crate) fn new() -> Self {
        Self { state: Mutex::new((0, false)), cv: Condvar::new() }
    }

    pub(crate) fn wait_until_blocked(&self, want: usize, limit: Duration) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|err| err.into_inner());
        let Some(deadline) = Instant::now().checked_add(limit) else {
            while guard.0 < want {
                guard = self.cv.wait(guard).unwrap_or_else(|err| err.into_inner());
            }
            return true;
        };
        while guard.0 < want {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let (next, result) =
                self.cv.wait_timeout(guard, remaining).unwrap_or_else(|err| err.into_inner());
            guard = next;
            if result.timed_out() && guard.0 < want {
                return false;
            }
        }
        true
    }

    pub(crate) fn release(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|err| err.into_inner());
        guard.1 = true;
        self.cv.notify_all();
    }

    fn enter(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|err| err.into_inner());
        guard.0 += 1;
        self.cv.notify_all();
        while !guard.1 {
            guard = self.cv.wait(guard).unwrap_or_else(|err| err.into_inner());
        }
    }
}

pub(crate) fn path_lane(room: &[u8], second_at: Option<usize>) -> Lane {
    let first = cstr_at(room, 0).map_or(0, |path| hash_path(path.to_bytes()));
    let second = second_at.and_then(|at| cstr_at(room, at)).map_or(0, |path| hash_path(path.to_bytes()));
    Lane::Path([first, second])
}

fn hash_path(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    if hash == 0 { 1 } else { hash }
}

fn path_overlaps(first: [u64; 2], second: [u64; 2]) -> bool {
    first.iter().any(|&tag| tag != 0 && second.contains(&tag))
}

fn collect_busy_slots(active: &[ActiveJob]) -> BusySlots {
    let mut busy = BusySlots::EMPTY;
    for entry in active {
        if let Lane::Slot(slot_idx) = entry.lane {
            busy.push_unique(slot_idx);
        }
    }
    busy
}

fn defer_queued_fds(pending: &mut VecDeque<FileJob>, deferred: &mut Vec<OwnedFd>) {
    for job in pending.drain(..) {
        match job.work {
            FileWork::Close { fd } | FileWork::Adopt { fd, .. } => deferred.push(fd),
            _ => {}
        }
    }
}

pub(crate) struct FilePool {
    shared: Arc<Shared>,
    workers: Vec<JoinHandle<()>>,
}

impl FilePool {
    pub(crate) fn new() -> Self {
        Self { shared: Arc::default(), workers: Vec::new() }
    }

    #[cfg(test)]
    pub(crate) fn set_test_path_gate(&mut self, gate: Option<Arc<TestGate>>) {
        let mut state = self.shared.state.lock().unwrap_or_else(|err| err.into_inner());
        state.stall_path = gate;
    }

    #[cfg(test)]
    pub(crate) fn set_test_max_write_chunk(&mut self, chunk: Option<usize>) {
        let mut state = self.shared.state.lock().unwrap_or_else(|err| err.into_inner());
        state.max_write_chunk = chunk;
    }

    #[cfg(test)]
    pub(crate) fn live_workers(&self) -> usize {
        self.shared.state.lock().unwrap_or_else(|err| err.into_inner()).live_workers
    }

    pub(crate) fn set_wake(&mut self, bell: Option<Arc<EventBell>>, waker: Option<Waker>) {
        let mut state = self.shared.state.lock().unwrap_or_else(|err| err.into_inner());
        state.bell = bell;
        state.waker = waker;
    }

    #[allow(clippy::result_large_err)]
    pub(crate) fn submit(&mut self, job: FileJob) -> Result<(), FileJob> {
        if self.workers.is_empty() && !self.spawn_base_workers() {
            return Err(job);
        }
        let mut state = self.shared.state.lock().unwrap_or_else(|err| err.into_inner());
        if state.pending.len() >= MAX_QUEUED {
            return Err(job);
        }
        state.in_flight += 1;
        state.pending.push_back(job);
        self.shared.work_cv.notify_one();
        Ok(())
    }

    /// Cancels a queued job before any worker picks it up, returning it to restore its buffer and
    /// path block. If the job is already running on a worker, marks it detached (keeping same-path
    /// and same-handle serialization intact) and spawns a bounded rescue worker if all workers are
    /// pinned on cancelled ops.
    pub(crate) fn cancel(&mut self, idx: u32) -> Option<FileJob> {
        let mut state = self.shared.state.lock().unwrap_or_else(|err| err.into_inner());
        let tag = JobTag::Op(idx);
        if let Some(pos) = state.pending.iter().position(|job| job.tag == tag) {
            let job = state.pending.remove(pos)?;
            state.in_flight = state.in_flight.saturating_sub(1);
            return Some(job);
        }
        let mut spawn_rescue = false;
        if let Some(running) =
            state.active.iter_mut().find(|entry| entry.tag == tag && !entry.detached)
        {
            running.detached = true;
            state.detached_workers += 1;
            self.shared.work_cv.notify_all();
            let healthy = state.live_workers.saturating_sub(state.detached_workers);
            if healthy == 0 && state.live_workers < MAX_WORKERS {
                state.live_workers += 1;
                state.next_worker_id += 1;
                spawn_rescue = true;
            }
        }
        let rescue_id = state.next_worker_id;
        drop(state);
        if spawn_rescue {
            let shared = Arc::clone(&self.shared);
            let name = format!("pf-reactor-io-r{rescue_id}");
            if std::thread::Builder::new()
                .name(name)
                .spawn(move || worker_loop(&shared, true))
                .is_err()
            {
                let mut state = self.shared.state.lock().unwrap_or_else(|err| err.into_inner());
                state.live_workers = state.live_workers.saturating_sub(1);
            }
        }
        None
    }

    pub(crate) fn ready(&self) -> bool {
        self.shared.ready.load(Ordering::Acquire)
    }

    pub(crate) fn take(&mut self, out: &mut Vec<FileDone>) {
        if !self.shared.ready.load(Ordering::Relaxed)
            || !self.shared.ready.swap(false, Ordering::AcqRel)
        {
            return;
        }
        let mut state = self.shared.state.lock().unwrap_or_else(|err| err.into_inner());
        out.append(&mut state.completed);
    }

    /// Waits up to `timeout` for any worker completion, used when no poller bell is armed.
    pub(crate) fn wait(&self, timeout: Duration) -> bool {
        let mut state = self.shared.state.lock().unwrap_or_else(|err| err.into_inner());
        if !state.completed.is_empty() {
            return true;
        }
        if timeout.is_zero() {
            return false;
        }
        let Some(deadline) = Instant::now().checked_add(timeout) else {
            while state.completed.is_empty() {
                state = self.shared.done_cv.wait(state).unwrap_or_else(|err| err.into_inner());
            }
            return true;
        };
        while state.completed.is_empty() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let (next, result) =
                self.shared.done_cv.wait_timeout(state, remaining).unwrap_or_else(|err| err.into_inner());
            state = next;
            if result.timed_out() && state.completed.is_empty() {
                return false;
            }
        }
        true
    }

    /// Signals workers to stop and waits up to `limit` for running file syscalls to finish.
    /// Returns the slot indices still held by any stuck workers if `limit` expires.
    pub(crate) fn quiesce(&mut self, limit: Duration) -> BusySlots {
        if self.workers.is_empty() {
            return BusySlots::EMPTY;
        }
        let mut state = self.shared.state.lock().unwrap_or_else(|err| err.into_inner());
        state.shutdown = true;
        let mut dropped_jobs = std::mem::take(&mut state.pending);
        state.in_flight = state.in_flight.saturating_sub(dropped_jobs.len());
        self.shared.work_cv.notify_all();
        let deadline = Instant::now() + limit;
        while state.in_flight > 0 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                defer_queued_fds(&mut dropped_jobs, &mut state.deferred_fds);
                let busy = collect_busy_slots(&state.active);
                drop(state);
                drop(dropped_jobs);
                return busy;
            }
            let (next, result) =
                self.shared.done_cv.wait_timeout(state, remaining).unwrap_or_else(|err| err.into_inner());
            state = next;
            if result.timed_out() && state.in_flight > 0 {
                defer_queued_fds(&mut dropped_jobs, &mut state.deferred_fds);
                let busy = collect_busy_slots(&state.active);
                drop(state);
                drop(dropped_jobs);
                return busy;
            }
        }
        drop(state);
        drop(dropped_jobs);
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
        BusySlots::EMPTY
    }

    /// Offloads closing an orphaned descriptor onto the worker pool without emitting a completion.
    pub(crate) fn close_detached(&mut self, fd: OwnedFd) {
        let job = FileJob {
            tag: JobTag::Detached,
            lane: Lane::Any,
            block: None,
            work: FileWork::Close { fd },
        };
        let _ = self.submit(job);
    }

    /// Hands ownership of a descriptor still used by a timed-out worker to the pool so the worker
    /// closes it as soon as its syscall returns, instead of leaking it permanently.
    pub(crate) fn defer_close_fd(&mut self, fd: OwnedFd) {
        let mut state = self.shared.state.lock().unwrap_or_else(|err| err.into_inner());
        if state.in_flight > 0 {
            state.deferred_fds.push(fd);
        } else {
            drop(state);
            drop(fd);
        }
    }

    fn spawn_base_workers(&mut self) -> bool {
        for worker_index in 0..BASE_WORKERS {
            let shared = Arc::clone(&self.shared);
            let name = format!("pf-reactor-io-{worker_index}");
            match std::thread::Builder::new()
                .name(name)
                .spawn(move || worker_loop(&shared, false))
            {
                Ok(handle) => {
                    self.workers.push(handle);
                    let mut state = self.shared.state.lock().unwrap_or_else(|err| err.into_inner());
                    state.live_workers += 1;
                }
                Err(_) if !self.workers.is_empty() => break,
                Err(_) => return false,
            }
        }
        !self.workers.is_empty()
    }
}

fn worker_loop(shared: &Shared, rescue: bool) {
    loop {
        let (job, test_gate, max_write_chunk) = {
            let mut state = shared.state.lock().unwrap_or_else(|err| err.into_inner());
            loop {
                if let Some(pos) = state.next_runnable()
                    && let Some(job) = state.pending.remove(pos)
                {
                    state.active.push(ActiveJob { tag: job.tag, lane: job.lane, detached: false });
                    #[cfg(test)]
                    let gate = matches!(job.work, FileWork::Open { .. })
                        .then(|| state.stall_path.clone())
                        .flatten();
                    #[cfg(not(test))]
                    let gate: Option<()> = None;
                    #[cfg(test)]
                    let chunk = state.max_write_chunk;
                    #[cfg(not(test))]
                    let chunk: Option<usize> = None;
                    break (job, gate, chunk);
                }
                if state.shutdown
                    || (rescue && state.pending.is_empty() && state.detached_workers == 0)
                {
                    state.live_workers = state.live_workers.saturating_sub(1);
                    shared.done_cv.notify_all();
                    return;
                }
                state = shared.work_cv.wait(state).unwrap_or_else(|err| err.into_inner());
            }
        };

        #[cfg(test)]
        if let Some(gate) = test_gate {
            gate.enter();
        }
        #[cfg(not(test))]
        let _ = test_gate;

        let (block, outcome) = execute(job.block, job.work, max_write_chunk);
        let notify_caller = job.tag != JobTag::Detached;
        let (bell, waker, deferred) = {
            let mut state = shared.state.lock().unwrap_or_else(|err| err.into_inner());
            let mut retire_rescue = false;
            if let Some(pos) = state.active.iter().position(|entry| entry.tag == job.tag) {
                let finished = state.active.swap_remove(pos);
                if finished.detached {
                    state.detached_workers = state.detached_workers.saturating_sub(1);
                    retire_rescue =
                        state.detached_workers == 0 && state.live_workers > BASE_WORKERS;
                }
            }
            state.in_flight = state.in_flight.saturating_sub(1);
            let deferred = if state.shutdown && state.in_flight == 0 {
                std::mem::take(&mut state.deferred_fds)
            } else {
                Vec::new()
            };
            if notify_caller && !state.shutdown {
                state.completed.push(FileDone { tag: job.tag, block, outcome });
                shared.ready.swap(true, Ordering::AcqRel);
            }
            if retire_rescue {
                shared.work_cv.notify_all();
            } else if !state.pending.is_empty() {
                shared.work_cv.notify_one();
            }
            shared.done_cv.notify_all();
            if notify_caller {
                (state.bell.clone(), state.waker.clone(), deferred)
            } else {
                (None, None, deferred)
            }
        };
        drop(deferred);
        if let Some(waker) = waker {
            waker.wake();
        } else if let Some(bell) = bell {
            bell.ring();
        }
    }
}

fn cstr_at(room: &[u8], at: usize) -> Option<&CStr> {
    room.get(at..).and_then(|slice| CStr::from_bytes_until_nul(slice).ok())
}

fn execute(
    block: Option<PathBlock>,
    work: FileWork,
    max_write_chunk: Option<usize>,
) -> (Option<PathBlock>, FileOutcome) {
    let outcome = match work {
        FileWork::Open { mode } => {
            match block.as_ref().and_then(|(_, room)| cstr_at(room, 0)) {
                Some(path) => open_file(path, mode),
                None => FileOutcome::Err(Errno::INVAL),
            }
        }
        FileWork::Adopt { fd, mode } => stat_and_hint(fd, mode),
        FileWork::Close { fd } => {
            drop(fd);
            FileOutcome::Unit
        }
        FileWork::Stat => match block.as_ref().and_then(|(_, room)| cstr_at(room, 0)) {
            Some(path) => match rustix::fs::stat(path) {
                Ok(st) => FileOutcome::Stat { len: st.st_size.max(0) as u64 },
                Err(err) => FileOutcome::Err(err),
            },
            None => FileOutcome::Err(Errno::INVAL),
        },
        FileWork::Rename { half } => {
            match block
                .as_ref()
                .and_then(|(_, room)| Some((cstr_at(room, 0)?, cstr_at(room, half)?)))
            {
                Some((from, to)) => match rustix::fs::rename(from, to) {
                    Ok(()) => FileOutcome::Unit,
                    Err(err) => FileOutcome::Err(err),
                },
                None => FileOutcome::Err(Errno::INVAL),
            }
        }
        FileWork::Unlink => match block.as_ref().and_then(|(_, room)| cstr_at(room, 0)) {
            Some(path) => match rustix::fs::unlink(path) {
                Ok(()) => FileOutcome::Unit,
                Err(err) => FileOutcome::Err(err),
            },
            None => FileOutcome::Err(Errno::INVAL),
        },
        FileWork::Read { fd, offset, at, len, mut buf } => {
            let full = buf.memory.as_mut_full();
            let from = at.min(full.len());
            let to = from + len.min(full.len() - from);
            let bytes = retry_eintr(|| sys::pread_raw(fd, &mut full[from..to], offset));
            FileOutcome::Read { buf, bytes }
        }
        FileWork::Write { fd, offset, skip, buf } => {
            let data = buf.memory.data();
            let slice = data.get(skip..).unwrap_or(&[]);
            let bytes = write_all_raw(fd, slice, offset, max_write_chunk);
            FileOutcome::Write { buf, bytes }
        }
        FileWork::Hint { fd, hint } => {
            run_hint(fd, hint);
            FileOutcome::Unit
        }
    };
    (block, outcome)
}

fn write_all_raw(
    fd: RawFd,
    mut slice: &[u8],
    mut offset: u64,
    max_chunk: Option<usize>,
) -> Result<usize, Errno> {
    if slice.is_empty() {
        return retry_eintr(|| sys::pwrite_raw(fd, slice, offset));
    }
    let mut written = 0usize;
    while !slice.is_empty() {
        let step = match max_chunk {
            Some(limit) if limit > 0 => &slice[..slice.len().min(limit)],
            _ => slice,
        };
        match retry_eintr(|| sys::pwrite_raw(fd, step, offset)) {
            Ok(0) => return Err(Errno::NOSPC),
            Ok(count) => {
                written += count;
                offset = offset.saturating_add(count as u64);
                slice = &slice[count..];
            }
            Err(err) => return Err(err),
        }
    }
    Ok(written)
}

fn stat_and_hint(fd: OwnedFd, mode: OpenMode) -> FileOutcome {
    let stat = match rustix::fs::fstat(&fd) {
        Ok(st) => st,
        Err(err) => return FileOutcome::Err(err),
    };
    #[allow(clippy::unnecessary_cast)]
    let file_bits = (stat.st_mode as u32) & S_IFMT;
    if file_bits == S_IFDIR {
        return FileOutcome::NotAFile;
    }
    let file_type = if file_bits == S_IFIFO { FileType::Pipe } else { FileType::Regular };
    if file_type == FileType::Regular {
        let hint = if mode == OpenMode::Random { Hint::Random } else { Hint::Sequential };
        run_hint(fd.as_raw_fd(), hint);
    }
    #[allow(clippy::unnecessary_cast)]
    let file_dev = stat.st_dev as u64;
    FileOutcome::Opened {
        fd,
        mode,
        stat: Some(FileStat { len: stat.st_size.max(0) as u64, dev: file_dev, file_type }),
    }
}

fn open_file(path: &CStr, mode: OpenMode) -> FileOutcome {
    if mode != OpenMode::Create {
        let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd = match retry_eintr(|| rustix::fs::open(path, flags, Mode::empty())) {
            Ok(fd) => fd,
            Err(err) => return FileOutcome::Err(err),
        };
        return stat_and_hint(fd, mode);
    }
    if let Ok(st) = rustix::fs::lstat(path) {
        #[allow(clippy::unnecessary_cast)]
        let file_mode = st.st_mode as u32;
        if file_mode & S_IFMT == S_IFREG {
            let _ = rustix::fs::unlink(path);
        }
    }
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let create_mode = Mode::from_raw_mode(0o666);
    let opened = match retry_eintr(|| rustix::fs::open(path, flags, create_mode)) {
        Err(Errno::NOENT) => {
            let os_path = Path::new(OsStr::from_bytes(path.to_bytes()));
            if let Some(parent) = os_path.parent().filter(|dir| !dir.as_os_str().is_empty())
                && std::fs::create_dir_all(parent).is_ok()
            {
                retry_eintr(|| rustix::fs::open(path, flags, create_mode))
            } else {
                Err(Errno::NOENT)
            }
        }
        other => other,
    };
    match opened {
        Ok(fd) => {
            run_hint(fd.as_raw_fd(), Hint::Sequential);
            FileOutcome::Opened { fd, mode, stat: None }
        }
        Err(err) => FileOutcome::Err(err),
    }
}

fn run_hint(fd: RawFd, hint: Hint) {
    match hint {
        Hint::Sequential => {
            let _ = sys::fadvise(fd, 0, 0, POSIX_FADV_SEQUENTIAL);
        }
        Hint::Random => {
            let _ = sys::fadvise(fd, 0, 0, POSIX_FADV_RANDOM);
        }
        Hint::Drop { at, len } => {
            let _ = sys::fadvise(fd, at, len, POSIX_FADV_DONTNEED);
        }
        Hint::Sync { at, len } => {
            let _ = sys::sync_file_range(fd, at, len, SYNC_FILE_RANGE_WRITE);
        }
    }
}

fn retry_eintr<T>(mut call: impl FnMut() -> Result<T, Errno>) -> Result<T, Errno> {
    loop {
        match call() {
            Err(Errno::INTR) => continue,
            other => return other,
        }
    }
}
