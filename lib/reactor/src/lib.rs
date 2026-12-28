//! OS backend of core's reactor contract over `stein-io`, io_uring where allowed and epoll
//! otherwise on Linux, kqueue on Apple targets. An op holds its `Buffer` from push to last
//! completion, and a cancel completes only once the kernel lets go, so a slot is never handed back
//! while the kernel may still write it.
#![deny(unsafe_code)]
#![allow(clippy::disallowed_types)]

mod bell;
mod disk;
mod file_pool;
mod hygiene;
mod lend;
mod ops;
mod path;
mod punt;
mod resolve;
mod sys;
#[cfg(test)]
mod tests;

use std::collections::{BinaryHeap, VecDeque};
use std::io::{self, ErrorKind};
use std::mem::ManuallyDrop;
use std::net::{SocketAddr, UdpSocket};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use profluens_core::buffer::Buffer;
use profluens_core::id::ElementId;
use profluens_core::io::{
    Completion, Handle, IoError, IoResult, Op, OpId, Reactor, ReactorFactory, Submission, Waker,
};
use profluens_core::pipeline::Pipeline;
use rustix::io::Errno;
use stein_io::queue::{self, Cqe, Key, Owned, Queue, Setup};

pub use disk::Reads;
/// Outside semver, for the tests and examples.
#[doc(hidden)]
pub use hygiene::{
    Hint, POSIX_FADV_DONTNEED, POSIX_FADV_RANDOM, POSIX_FADV_SEQUENTIAL, SYNC_FILE_RANGE_WRITE,
    StreamHygiene,
};
/// Outside semver, for the punt bench.
#[doc(hidden)]
pub use punt::{PuntStats, ReadPunting};
pub use stein_io::Backend;
pub use stein_io::queue::Want;
/// Outside semver, for the tests and examples.
#[doc(hidden)]
pub use sys::{fadvise, physical, sync_file_range};

use bell::EventBell;
use hygiene::HYGIENE_WINDOW;
use resolve::Resolver;

const MAX_OPS: usize = 256;
/// The least room [`OsReactor::sized`] gives, the bell's read and a cancel beside a few ops.
/// Outside semver, for the tests.
#[doc(hidden)]
pub const MIN_OPS: usize = 16;
const MAX_PENDING: usize = 1024;
const TABLE: usize = 64;
const MAX_SLOTS: usize = 4096;
const MAX_TIMERS: usize = 4096;
/// A timer further out fires this far out, which no run outlives.
const FARTHEST_TIMER: Duration = Duration::from_secs(100 * 365 * 24 * 3600);
const MAX_PARKED: usize = 64;
const MAX_FDS: usize = 1 << 16;
const NONE: u32 = u32::MAX;
const BELL: u64 = u64::MAX;
const HINT: u64 = 1 << 62;
const REAP: usize = 64;
/// Passes `run_once` leaves owed entries for the park's wait to carry before it enters itself.
/// Outside semver, for the tests.
#[doc(hidden)]
pub const HOLD: u8 = 2;
/// Passes epoll leaves a receive armed before unpolled, in a group that never parks.
const ARMED_HOLD: u8 = 16;

/// The OS reactor factory, the ring where it can be set up and the readiness backend otherwise.
// Cold path, once per pipeline.
#[allow(clippy::disallowed_methods)]
pub fn factory() -> ReactorFactory {
    Arc::new(|| Ok(Box::new(OsReactor::new()?) as Box<dyn Reactor>))
}

pub fn pipeline() -> Pipeline {
    profluens_memory::name::install();
    let mut p = Pipeline::new();
    p.set_reactor_factory(factory());
    p
}

// Cold path, once per factory.
#[allow(clippy::disallowed_methods)]
pub fn factory_on(want: Want) -> ReactorFactory {
    Arc::new(move || Ok(Box::new(OsReactor::on(want)?) as Box<dyn Reactor>))
}

// Empty static vector, no allocation.
#[allow(clippy::disallowed_methods)]
static PARKED: Mutex<Vec<UdpSocket>> = Mutex::new(Vec::new());

/// Leave a bound UDP socket for the reactor that binds its address to adopt. Outside semver, for
/// the tests.
#[doc(hidden)]
pub fn park_udp(sock: UdpSocket) -> Result<SocketAddr, IoError> {
    let addr = sock.local_addr().map_err(|e| io_error(&e))?;
    let mut parked = PARKED.lock().unwrap_or_else(|e| e.into_inner());
    if parked.len() >= MAX_PARKED {
        return Err(IoError::Full);
    }
    parked.push(sock);
    Ok(addr)
}

/// Kernel enters per reactor, added to the process totals on drop. Outside semver, for the tests
/// and the punt bench.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Enters {
    pub submits: u64,
    pub waits: u64,
}

static SUBMITS: AtomicU64 = AtomicU64::new(0);
static WAITS: AtomicU64 = AtomicU64::new(0);

#[allow(dead_code)]
pub(crate) fn enters() -> Enters {
    Enters { submits: SUBMITS.load(Ordering::Relaxed), waits: WAITS.load(Ordering::Relaxed) }
}

pub(crate) fn take_parked(addr: SocketAddr) -> Option<UdpSocket> {
    let mut parked = PARKED.lock().unwrap_or_else(|e| e.into_inner());
    let at = parked.iter().position(|p| p.local_addr().is_ok_and(|a| a == addr))?;
    Some(parked.swap_remove(at))
}

pub(crate) fn io_error(e: &io::Error) -> IoError {
    match e.kind() {
        ErrorKind::NotFound => IoError::NotFound,
        ErrorKind::PermissionDenied => IoError::Denied,
        ErrorKind::IsADirectory => IoError::NotAFile,
        ErrorKind::ConnectionRefused => IoError::Refused,
        ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted | ErrorKind::BrokenPipe => {
            IoError::Reset
        }
        ErrorKind::TimedOut => IoError::TimedOut,
        ErrorKind::HostUnreachable | ErrorKind::NetworkUnreachable => IoError::Unreachable,
        ErrorKind::AddrInUse => IoError::AddrInUse,
        _ => IoError::Os(e.raw_os_error().unwrap_or(0)),
    }
}

fn errno(e: Errno) -> IoError {
    io_error(&io::Error::from_raw_os_error(e.raw_os_error()))
}

/// `Unsupported` is the kernel or sandbox refusing the ring, which the factory falls back on.
fn setup_error(e: &stein_io::IoError) -> IoError {
    match e {
        stein_io::IoError::Kernel(no) => match *no {
            Errno::NOSYS | Errno::PERM | Errno::ACCESS | Errno::OPNOTSUPP => IoError::Unsupported,
            other => errno(other),
        },
        _ => IoError::Unsupported,
    }
}

enum Kind {
    Free,
    File { hygiene: StreamHygiene },
    Pipe,
    Tcp,
    Udp,
    Listener,
    Connecting,
}

struct Slot {
    generation: u32,
    kind: Kind,
    fd: Option<OwnedFd>,
    /// A receive, an accept or a read of a file kept in order is on the queue. The next waits,
    /// since the ring keeps no order on one fd.
    busy_read: bool,
    busy_write: bool,
    flying: u32,
    closing: u32,
    lent: Option<Box<lend::Lent>>,
    /// Reads of the file go out one at a time in submission order, see [`Reads`].
    ordered: bool,
    /// Backing device id (`st_dev`) for per-device cache state, zero for non-files.
    dev: u64,
    /// Per-file adaptive `RWF_NOWAIT` punting state.
    punt: punt::ReadPunt,
    /// Non-zero token when this open reserved a device-level probe that has not yet resolved.
    device_probe: u64,
    /// End offset of the last submitted read, for sequential seek detection.
    last_read_end: u64,
}

impl Slot {
    fn raw(&self) -> RawFd {
        self.fd.as_ref().map_or(-1, AsRawFd::as_raw_fd)
    }
}

/// Waiting -> Flying -> CancelOwed -> Cancelling -> landed, CancelOwed skipped when the queue
/// takes the cancel at once. An owed one is asked again after the queue moves.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Waiting,
    Flying,
    CancelOwed,
    Cancelling,
    Lent,
}

impl State {
    /// A cancel was wanted, so whatever lands is discarded.
    fn cancelled(self) -> bool {
        matches!(self, State::CancelOwed | State::Cancelling)
    }
}

struct Pending {
    op: OpId,
    element: ElementId,
    user: u64,
    kind: Op,
    buf: Option<Buffer>,
    on: Handle,
    key: Option<Key>,
    pool_flying: bool,
    state: State,
    progress: usize,
    block: u32,
    step: path::Step,
    bid: u16,
    read_try: punt::ReadTry,
}

#[derive(PartialEq, Eq)]
struct Timer {
    at: Instant,
    seq: u64,
    op: OpId,
    element: ElementId,
    user: u64,
}

impl Ord for Timer {
    // Reversed, so the max-heap's top is the earliest.
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (other.at, other.seq).cmp(&(self.at, self.seq))
    }
}

impl PartialOrd for Timer {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

pub struct OsReactor {
    /// Dropped by hand once drained, see the drop. Leaked with the kernel's memory otherwise.
    q: ManuallyDrop<Queue>,
    word: Box<[u8; 8]>,
    bell: Option<Arc<EventBell>>,
    bell_flying: bool,
    can_arm_bell: bool,
    ops: Vec<Option<Pending>>,
    free_ops: Vec<u32>,
    waiting: VecDeque<u32>,
    slots: Vec<Slot>,
    free_slots: Vec<u32>,
    timers: BinaryHeap<Timer>,
    timer_seq: u64,
    resolver: Resolver,
    file_pool: file_pool::FilePool,
    file_done: Vec<file_pool::FileDone>,
    blocks: Vec<Option<Box<[u8]>>>,
    free_blocks: Vec<u32>,
    done: Vec<(ElementId, Completion)>,
    /// Filled by each harvest, kept so an empty one writes nothing.
    scratch: Box<[Cqe]>,
    waker: Option<Waker>,
    queued: bool,
    nowait_devs: punt::PendingNowaitDevs,
    held: u8,
    urgent: bool,
    tells: bool,
    /// File ops on the queue or readiness file pool. Teardown waits for them.
    file_flying: u32,
    /// Non-cancelling file ops on the queue or pool, excluding fadvise hints.
    file_active_ops: u32,
    /// File ops in `waiting`, not yet out. Teardown waits for them too.
    file_waiting: u32,
    /// Whether the pump's pushes still reach the queue.
    gate: Gate,
    /// Ops left in [`State::CancelOwed`], an upper bound.
    cancels_owed: u32,
    hygiene_window: u64,
    reads: Reads,
    devices: punt::DeviceCache,
    punting: ReadPunting,
    punt_stats: PuntStats,
    enters: Enters,
    #[cfg(test)]
    faults: Faults,
}

/// A pump's pushes. Shut after the queue refused one, so the waiters behind it keep their order
/// and the queue is not asked again that pass. Off outside a pump.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Gate {
    Off,
    Open,
    Shut,
}

/// Failures the tests inject.
#[cfg(test)]
#[derive(Default)]
struct Faults {
    /// The teardown drain gives up at once.
    drain_fails: bool,
    /// Cancel requests the queue refuses next.
    refuse_cancels: u32,
    /// The next op push is refused with this enter errno, once.
    refuse_push: Option<Errno>,
    /// Treat `RWF_NOWAIT` read completions as `EOPNOTSUPP`.
    refuse_nowait: bool,
    /// Treat `RWF_NOWAIT` read completions as this specific errno.
    refuse_nowait_errno: Option<Errno>,
    /// Treat `RetryUnsupported` or `PartialPunted` continuation reads as this errno.
    refuse_retry_errno: Option<Errno>,
    /// Clamp `RWF_NOWAIT` `Ok(n)` completions to this byte count to force partial continuation.
    short_nowait_bytes: Option<usize>,
}

/// How long teardown waits for the kernel to let go, as long as the queue's own drop would.
const DRAIN: Duration = Duration::from_secs(2);

impl Drop for OsReactor {
    fn drop(&mut self) {
        SUBMITS.fetch_add(self.enters.submits, Ordering::Relaxed);
        WAITS.fetch_add(self.enters.waits, Ordering::Relaxed);
        let limit = self.drain();
        let busy = self.file_pool.quiesce(limit);
        for &slot_idx in busy.as_slice() {
            if let Some(fd) = self.slots.get_mut(slot_idx as usize).and_then(|slot| slot.fd.take())
            {
                self.file_pool.defer_close_fd(fd);
            }
        }
        if self.q.quiesce(limit) {
            // Nothing in flight on the ring, the fields below drop as they please.
            sys::drop_queue(&mut self.q);
            return;
        }
        self.abandon();
    }
}

impl OsReactor {
    pub fn new() -> Result<Self, IoError> {
        Self::on(Want::Any)
    }

    pub fn on(want: Want) -> Result<Self, IoError> {
        Self::sized(want, MAX_OPS)
    }

    /// Outside semver, for the tests.
    #[doc(hidden)]
    pub fn sized(want: Want, ops: usize) -> Result<Self, IoError> {
        Self::made(want, ops, Waits::Any)
    }

    /// [`sized`](Self::sized) for files only. On epoll there is no descriptor table, so a pipe or
    /// socket on it fails.
    pub fn files(want: Want, ops: usize) -> Result<Self, IoError> {
        Self::made(want, ops, Waits::Nothing)
    }

    // Once per group.
    #[allow(clippy::disallowed_methods)]
    fn made(want: Want, ops: usize, waits: Waits) -> Result<Self, IoError> {
        let q = queue(want, ops.clamp(MIN_OPS, MAX_OPS), waits)?;
        let tells =
            matches!(q.ring_flags(), stein_io::RingFlags::Deferred | stein_io::RingFlags::Coop);
        let can_arm_bell = waits == Waits::Any || q.backend() == Backend::Uring;
        Ok(Self {
            q: ManuallyDrop::new(q),
            word: Box::new([0; 8]),
            bell: None,
            bell_flying: false,
            can_arm_bell,
            ops: Vec::with_capacity(TABLE),
            free_ops: Vec::with_capacity(TABLE),
            waiting: VecDeque::with_capacity(TABLE),
            slots: Vec::with_capacity(64),
            free_slots: Vec::with_capacity(64),
            timers: BinaryHeap::with_capacity(TABLE),
            timer_seq: 0,
            resolver: Resolver::new(),
            file_pool: file_pool::FilePool::new(),
            file_done: Vec::with_capacity(TABLE),
            blocks: Vec::with_capacity(16),
            free_blocks: Vec::with_capacity(16),
            done: Vec::with_capacity(TABLE),
            scratch: Box::new([Cqe::EMPTY; REAP]),
            waker: None,
            queued: false,
            nowait_devs: punt::PendingNowaitDevs::default(),
            held: 0,
            urgent: false,
            file_flying: 0,
            file_active_ops: 0,
            file_waiting: 0,
            gate: Gate::Off,
            cancels_owed: 0,
            hygiene_window: HYGIENE_WINDOW,
            reads: Reads::Auto,
            devices: punt::DeviceCache::new(),
            punting: ReadPunting::Adaptive,
            punt_stats: PuntStats::default(),
            enters: Enters::default(),
            tells,
            #[cfg(test)]
            faults: Faults::default(),
        })
    }

    pub fn backend(&self) -> Backend {
        self.q.backend()
    }

    fn drain(&self) -> Duration {
        #[cfg(test)]
        if self.faults.drain_fails {
            return Duration::ZERO;
        }
        DRAIN
    }

    /// The drain timed out, so the kernel may still read or write what the queue's entries name.
    /// The queue, the bell's word, the op table with its buffers and path blocks, and the
    /// provided buffer pages are leaked. On the ring a descriptor with ops in flight is leaked
    /// too, a punted op looks its number up when a worker issues it. The rest close.
    // Teardown, once.
    #[allow(clippy::disallowed_methods)]
    fn abandon(&mut self) {
        let word = std::mem::replace(&mut self.word, Box::new([0; 8]));
        std::mem::forget(word);
        std::mem::forget(std::mem::take(&mut self.ops));
        std::mem::forget(std::mem::take(&mut self.blocks));
        let ring = self.q.backend() == Backend::Uring;
        for s in &mut self.slots {
            std::mem::forget(s.lent.take());
            if ring && s.flying > 0 {
                std::mem::forget(s.fd.take());
            }
        }
    }

    /// Outside semver, for the tests and the punt bench.
    #[doc(hidden)]
    pub fn enters(&self) -> Enters {
        self.enters
    }

    /// Outside semver, for the tests.
    #[doc(hidden)]
    pub fn set_hygiene_window(&mut self, bytes: u64) {
        self.hygiene_window = bytes;
        for s in &mut self.slots {
            if let Kind::File { hygiene } = &mut s.kind {
                hygiene.set_window(bytes);
            }
        }
    }

    /// How reads of the files opened from now on go out, [`Reads::Auto`] by default. Only the
    /// ring keeps them in order, `epoll` reads a file in push order anyway.
    pub fn set_reads(&mut self, reads: Reads) {
        self.reads = reads;
    }

    /// How positioned file reads use `io_uring` workers for files opened from now on. Outside
    /// semver, for the punt bench.
    #[doc(hidden)]
    pub fn set_punting(&mut self, punting: ReadPunting) {
        self.punting = punting;
    }

    /// Outside semver, for the punt bench.
    #[doc(hidden)]
    pub fn punt_stats(&self) -> PuntStats {
        self.punt_stats
    }

    fn slot(&self, h: Handle) -> Result<&Slot, IoError> {
        match self.slots.get(h.slot() as usize) {
            Some(s) if s.generation == h.generation() && !matches!(s.kind, Kind::Free) => Ok(s),
            _ => Err(IoError::BadHandle),
        }
    }

    fn slot_mut(&mut self, h: Handle) -> Result<&mut Slot, IoError> {
        match self.slots.get_mut(h.slot() as usize) {
            Some(s) if s.generation == h.generation() && !matches!(s.kind, Kind::Free) => Ok(s),
            _ => Err(IoError::BadHandle),
        }
    }

    // Cold path, once per open or accept.
    #[allow(clippy::disallowed_methods)]
    fn insert(&mut self, kind: Kind, fd: OwnedFd) -> Result<Handle, IoError> {
        if let Some(i) = self.free_slots.pop() {
            let s = &mut self.slots[i as usize];
            (s.kind, s.fd, s.busy_read, s.busy_write, s.flying, s.closing, s.ordered) =
                (kind, Some(fd), false, false, 0, NONE, false);
            (s.dev, s.punt, s.device_probe, s.last_read_end) = (0, punt::ReadPunt::Always, 0, 0);
            if let Some(lent) = s.lent.as_mut() {
                lent.reset();
            }
            return Ok(Handle::new(i, s.generation));
        }
        if self.slots.len() >= MAX_SLOTS {
            return Err(IoError::Full);
        }
        let s = Slot {
            generation: 0,
            kind,
            fd: Some(fd),
            busy_read: false,
            busy_write: false,
            flying: 0,
            closing: NONE,
            lent: None,
            ordered: false,
            dev: 0,
            punt: punt::ReadPunt::Always,
            device_probe: 0,
            last_read_end: 0,
        };
        self.slots.push(s);
        Ok(Handle::new(self.slots.len() as u32 - 1, 0))
    }

    pub(crate) fn release_take_fd(&mut self, handle: Handle) -> Option<OwnedFd> {
        let Ok(slot) = self.slot_mut(handle) else { return None };
        let release_probe = (slot.device_probe != 0).then_some((slot.dev, slot.device_probe));
        slot.device_probe = 0;
        slot.kind = Kind::Free;
        slot.generation = slot.generation.wrapping_add(1);
        let fd = slot.fd.take();
        if let Some(fd) = &fd {
            // Epoll watched it by number, which the kernel reuses.
            self.q.forget(fd.as_raw_fd());
        }
        if let Some((file_dev, token)) = release_probe {
            self.devices.release_probe(file_dev, token);
        }
        self.free_slots.push(handle.slot());
        fd
    }

    fn release(&mut self, h: Handle) {
        drop(self.release_take_fd(h));
    }

    fn socket(&mut self, kind: Kind, fd: OwnedFd, addr: io::Result<SocketAddr>) -> IoResult {
        match addr.map_err(|e| io_error(&e)).and_then(|a| Ok((self.insert(kind, fd)?, a))) {
            Ok((handle, addr)) => IoResult::Socket { handle, addr },
            Err(e) => IoResult::Err(e),
        }
    }

    fn complete(&mut self, s: Submission, result: IoResult) {
        self.done.push((s.element, Completion { op: s.op, user: s.user, result, buf: s.buf }));
    }

    fn pend(&mut self, s: Submission, on: Handle) -> Option<u32> {
        let idx = match self.free_ops.pop() {
            Some(i) => i,
            None if self.ops.len() < MAX_PENDING => {
                self.ops.push(None);
                self.ops.len() as u32 - 1
            }
            None => {
                self.complete(s, IoResult::Err(IoError::Full));
                return None;
            }
        };
        let p = Pending {
            op: s.op,
            element: s.element,
            user: s.user,
            kind: s.kind,
            buf: s.buf,
            on,
            key: None,
            pool_flying: false,
            state: State::Waiting,
            progress: 0,
            block: NONE,
            step: path::Step::First,
            bid: 0,
            read_try: punt::ReadTry::Fresh,
        };
        self.ops[idx as usize] = Some(p);
        Some(idx)
    }

    fn finish(&mut self, idx: u32, result: IoResult) {
        let Some(p) = self.ops[idx as usize].take() else {
            return;
        };
        self.free_ops.push(idx);
        self.path_done(p.block);
        let c = Completion { op: p.op, user: p.user, result, buf: p.buf };
        self.done.push((p.element, c));
    }

    fn pump(&mut self) {
        if !self.bell_flying {
            self.arm_bell();
        }
        if self.cancels_owed > 0 {
            self.ask_owed();
        }
        // One turn of the list, so what waits again keeps its place among the rest.
        self.gate = Gate::Open;
        for _ in 0..self.waiting.len() {
            let Some(idx) = self.unwait() else {
                break;
            };
            match self.start(idx) {
                ops::Started::Flying => {}
                ops::Started::Wait => self.wait_at(idx, false),
                ops::Started::Done(result) => self.finish(idx, result),
            }
        }
        self.gate = Gate::Off;
    }

    /// Start `idx` again off its landing. A wait puts it ahead of the rest, which it went out
    /// before.
    fn restart(&mut self, idx: u32) {
        match self.start(idx) {
            ops::Started::Flying => {}
            ops::Started::Wait => self.wait_at(idx, true),
            ops::Started::Done(result) => self.finish(idx, result),
        }
    }

    /// Put `idx` on the waiting list, a file op counted so teardown waits for it.
    fn wait_at(&mut self, idx: u32, front: bool) {
        if self.ops[idx as usize].as_ref().is_some_and(|pending| ops::is_file(&pending.kind)) {
            self.file_waiting += 1;
        }
        if front {
            self.waiting.push_front(idx);
        } else {
            self.waiting.push_back(idx);
        }
    }

    /// The first waiting op, off the list and its count.
    fn unwait(&mut self) -> Option<u32> {
        let idx = self.waiting.pop_front()?;
        self.uncount_wait(idx);
        Some(idx)
    }

    /// Take `idx` off the waiting list, cancelled before it went out.
    pub(crate) fn drop_wait(&mut self, idx: u32) {
        let Some(at) = self.waiting.iter().position(|waiter| *waiter == idx) else {
            return;
        };
        self.waiting.remove(at);
        self.uncount_wait(idx);
    }

    fn uncount_wait(&mut self, idx: u32) {
        if self.ops[idx as usize].as_ref().is_some_and(|pending| ops::is_file(&pending.kind)) {
            self.file_waiting = self.file_waiting.saturating_sub(1);
        }
    }

    /// Advise the kernel on the file at `on`. Dropped when the queue has no room.
    fn hint(&mut self, on: Handle, hint: Hint) {
        // Darwin maps SyncFileRange to a blocking whole-file fsync and ignores DONTNEED.
        #[cfg(target_vendor = "apple")]
        if matches!(hint, Hint::Sync { .. } | Hint::Drop { .. }) {
            return;
        }
        if self.q.backend() != Backend::Uring {
            let Ok(slot) = self.slot(on) else { return };
            let fd = slot.raw();
            if fd < 0 {
                return;
            }
            self.ensure_pool_bell();
            let job = file_pool::FileJob {
                tag: file_pool::JobTag::Hint(on.slot()),
                lane: file_pool::Lane::Slot(on.slot()),
                block: None,
                work: file_pool::FileWork::Hint { fd, hint },
            };
            if self.file_pool.submit(job).is_err() {
                return;
            }
            self.file_flying += 1;
            if let Ok(slot) = self.slot_mut(on) {
                slot.flying += 1;
            }
            return;
        }
        let Ok(s) = self.slot(on) else { return };
        let fd = queue::Fd::Raw(s.raw());
        let window = |len: u64| len.min(u64::from(u32::MAX)) as u32;
        let op = match hint {
            Hint::Sequential => {
                queue::Op::Fadvise { fd, at: 0, len: 0, advice: POSIX_FADV_SEQUENTIAL }
            }
            Hint::Random => queue::Op::Fadvise { fd, at: 0, len: 0, advice: POSIX_FADV_RANDOM },
            Hint::Drop { at, len } => {
                queue::Op::Fadvise { fd, at, len: window(len), advice: POSIX_FADV_DONTNEED }
            }
            Hint::Sync { at, len } => {
                queue::Op::SyncFileRange { fd, at, len: window(len), flags: SYNC_FILE_RANGE_WRITE }
            }
        };
        if self.q.push(op, HINT | u64::from(on.slot())).is_err() {
            return;
        }
        self.queued = true;
        self.file_flying += 1;
        if let Ok(s) = self.slot_mut(on) {
            s.flying += 1;
        }
    }

    fn landed_hint(&mut self, at: u32) {
        self.file_flying -= 1;
        let Some(s) = self.slots.get_mut(at as usize) else {
            return;
        };
        s.flying = s.flying.saturating_sub(1);
        let on = Handle::new(at, s.generation);
        self.closable(on);
    }

    fn harvest(&mut self) {
        let mut got = std::mem::take(&mut self.scratch);
        loop {
            let n = self.q.reap(&mut got);
            for c in &got[..n] {
                self.landed(*c);
            }
            if n < REAP {
                break;
            }
        }
        self.scratch = got;
    }

    /// What only an enter moves, and whether a push since the last enter is in it.
    fn owed(&mut self) -> (bool, bool) {
        match self.q.backend() {
            Backend::Uring => (self.queued, self.queued),
            _ => {
                let owed = self.q.in_flight() > self.bell_flying as usize;
                self.queued &= owed;
                (owed, self.queued)
            }
        }
    }

    fn has_nowait_queued(&self) -> bool {
        !self.nowait_devs.is_empty()
    }

    // The backend reads the clock only when guarding a `nowait` submission against storage stalls.
    #[allow(clippy::disallowed_methods)]
    fn submit_ring(&mut self) {
        let started = (!self.nowait_devs.is_empty()).then(Instant::now);
        self.enters.submits += 1;
        // A refused enter leaves entries in the SQ, so they stay owed whatever the error.
        // Off the ring a submit looks at no descriptor, only a tick does.
        let _ = match self.q.backend() {
            Backend::Uring => self.q.submit(),
            _ => self.q.tick(Some(Duration::ZERO)),
        };
        self.queued = self.q.unsubmitted();
        if let Some(started) = started {
            let elapsed = started.elapsed();
            let pending = std::mem::take(&mut self.nowait_devs);
            self.guard_nowait_latency(elapsed, &pending);
            self.nowait_devs = pending;
        }
        if !self.queued {
            self.nowait_devs.clear();
        }
    }

    fn guard_nowait_latency(&mut self, elapsed: Duration, pending: &punt::PendingNowaitDevs) {
        if elapsed < punt::SLOW_SUBMIT_BACKOFF {
            return;
        }
        let latch = elapsed >= punt::SLOW_SUBMIT_LATCH;
        self.devices.on_slow_submit(pending, latch);
        for slot in &mut self.slots {
            if matches!(slot.kind, Kind::File { .. }) && pending.contains(slot.dev) {
                slot.device_probe = 0;
                slot.punt.on_slow_submit(latch);
            }
        }
    }

    // Lazily arms an internal bell for readiness file-pool wakeups when `set_waker` was not called.
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn ensure_pool_bell(&mut self) {
        if self.bell.is_some() || !self.can_arm_bell {
            return;
        }
        if let Ok(bell) = EventBell::new() {
            let bell = Arc::new(bell);
            self.bell = Some(Arc::clone(&bell));
            self.arm_bell();
            if self.bell_flying {
                self.file_pool.set_wake(Some(bell), self.waker.clone());
            } else {
                self.bell = None;
            }
        }
    }

    fn reap_file_pool(&mut self) {
        if !self.file_pool.ready() {
            return;
        }
        let mut ready = std::mem::take(&mut self.file_done);
        self.file_pool.take(&mut ready);
        for done in ready.drain(..) {
            self.landed_file_done(done);
        }
        self.file_done = ready;
    }

    /// Enter once if the pass needs it, else leave the enter to the park.
    fn flush(&mut self) {
        let (owed, fresh) = self.owed();
        let task = self.tells && !self.queued && self.q.pending();
        let delivers = fresh && !self.done.is_empty();
        let hold = if fresh { HOLD } else { ARMED_HOLD };
        if !task && !(owed && (self.urgent || delivers || self.held >= hold)) {
            self.held = if owed { self.held.saturating_add(1) } else { 0 };
            return;
        }
        (self.held, self.urgent) = (0, false);
        self.submit_ring();
        self.harvest();
        self.pump();
        // Push punted retries immediately when completions are about to be returned to the caller.
        if self.urgent && self.queued && !self.done.is_empty() {
            (self.held, self.urgent) = (0, false);
            self.submit_ring();
        }
    }

    fn arm_bell(&mut self) {
        let Some(bell) = self.bell.as_ref() else {
            return;
        };
        let wait = bell.wait(&mut self.word);
        if self.q.push(wait, BELL).is_ok() {
            self.bell_flying = true;
            self.queued = true;
        }
    }

    // The backend reads the clock.
    #[allow(clippy::disallowed_methods)]
    fn fire_timers(&mut self) {
        let now = Instant::now();
        while self.timers.peek().is_some_and(|t| t.at <= now) {
            let Some(t) = self.timers.pop() else { break };
            let c = Completion { op: t.op, user: t.user, result: IoResult::Ok(0), buf: None };
            self.done.push((t.element, c));
        }
    }

    pub(crate) fn take_timer(&mut self, op: OpId) -> Option<Timer> {
        let at = self.timers.iter().position(|t| t.op == op)?;
        // Rare against pushes and fires, a cancel rebuilds the heap without it.
        let mut all = std::mem::take(&mut self.timers).into_vec();
        let t = all.swap_remove(at);
        self.timers = BinaryHeap::from(all);
        Some(t)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Waits {
    Any,
    Nothing,
}

/// The ring is single issuer and needs no descriptor table. File reads dispatch per-op with
/// `RWF_NOWAIT` or `IOSQE_ASYNC` via adaptive punting, so page cache misses never stall
/// `io_uring_enter`. Epoll and kqueue size a table up to [`MAX_FDS`]. Apple targets have no ring.
fn queue(want: Want, ops: usize, waits: Waits) -> Result<Queue, IoError> {
    let ring = || {
        let mut setup = Setup::new(Want::Uring);
        setup.single_issuer = true;
        Queue::new(Owned::new(ops, 0), setup).map_err(|r| setup_error(&r.error))
    };
    let ready = |want: Want| {
        let setup = Setup::new(want);
        let fds = if waits == Waits::Any { fd_room() } else { 0 };
        Queue::new(Owned::new(ops, fds), setup).map_err(|r| setup_error(&r.error))
    };
    match want {
        Want::Uring => ring(),
        Want::Epoll | Want::Kqueue => ready(want),
        #[cfg(target_os = "linux")]
        Want::Any => ring().or_else(|_| ready(Want::READINESS)),
        #[cfg(not(target_os = "linux"))]
        Want::Any => ready(Want::READINESS),
        _ => ready(want),
    }
}

fn fd_room() -> usize {
    let limit = rustix::process::getrlimit(rustix::process::Resource::Nofile);
    limit.current.map_or(MAX_FDS, |n| n as usize).clamp(1024, MAX_FDS)
}

impl Reactor for OsReactor {
    // The backend reads the clock.
    #[allow(clippy::disallowed_methods)]
    fn submit(&mut self, subs: &mut Vec<Submission>, names: &[u8]) {
        for s in subs.drain(..) {
            match s.kind {
                Op::Open { .. } | Op::Stat { .. } | Op::Rename { .. } | Op::Unlink { .. } => {
                    self.path_submit(s, names)
                }
                Op::Adopt { mode } => self.adopt(s, mode),
                Op::Lend { .. } => self.lend(s),
                Op::Close { handle } => self.close(s, handle),
                Op::Resolve { .. } | Op::Lookup { .. } => {
                    if let Some(done) = self.resolver.start(s, names, self.waker.as_ref()) {
                        self.done.push(done);
                    }
                }
                Op::Connect { addr } => self.connect(s, addr),
                Op::Bind { .. } | Op::Listen { .. } | Op::Peer { .. } => self.setup_op(s),
                Op::Read { handle, .. }
                | Op::Write { handle, .. }
                | Op::Accept { handle }
                | Op::Recv { handle }
                | Op::Send { handle, .. }
                | Op::SendTo { handle, .. }
                | Op::RecvMany { handle }
                | Op::SendMany { handle, .. }
                | Op::Ready { handle } => {
                    if let Some(idx) = self.pend(s, handle) {
                        self.wait_at(idx, false);
                    }
                }
                Op::Timer { after } if self.timers.len() < MAX_TIMERS => {
                    let (at, seq) = (Instant::now() + after.min(FARTHEST_TIMER), self.timer_seq);
                    self.timer_seq += 1;
                    self.timers.push(Timer { at, seq, op: s.op, element: s.element, user: s.user });
                }
                Op::Timer { .. } => self.complete(s, IoResult::Err(IoError::Full)),
                Op::Cancel { target } => self.cancel(target),
            }
        }
        self.pump();
    }

    fn run_once(&mut self, out: &mut Vec<(ElementId, Completion)>) {
        out.clear();
        self.resolver.take(&mut self.done);
        self.reap_file_pool();
        self.harvest();
        self.pump();
        self.flush();
        if !self.timers.is_empty() {
            self.fire_timers();
        }
        out.append(&mut self.done);
    }

    // The backend reads the clock.
    #[allow(clippy::disallowed_methods)]
    fn due_in(&self) -> Option<Duration> {
        let next = self.timers.peek()?.at;
        Some(next.saturating_duration_since(Instant::now()))
    }

    /// A file op counts from its submit, waiting or pushed, so entries owed to the kernel only
    /// count through it. The rest, the bell's wait among them, land on an outside event.
    fn is_idle(&self) -> bool {
        self.done.is_empty() && self.file_flying == 0 && self.file_waiting == 0
    }

    // Once per group.
    #[allow(clippy::disallowed_methods)]
    fn set_waker(&mut self, waker: Waker) {
        if let Some(bell) = self.bell.as_ref() {
            let bell = Arc::clone(bell);
            waker.set_bell(Arc::new(move || bell.ring()));
        } else if self.can_arm_bell
            && let Ok(bell) = EventBell::new()
        {
            let bell = Arc::new(bell);
            self.bell = Some(Arc::clone(&bell));
            self.arm_bell();
            if self.bell_flying {
                waker.set_bell(Arc::new(move || bell.ring()));
            } else {
                self.bell = None;
            }
        }
        self.waker = Some(waker);
        self.file_pool.set_wake(self.bell.clone(), self.waker.clone());
    }

    // The backend reads the clock only when guarding a `nowait` submission.
    #[allow(clippy::disallowed_methods)]
    fn park(&mut self, timeout: Duration) -> bool {
        if !self.done.is_empty() || self.file_pool.ready() {
            return true;
        }
        if self.has_nowait_queued() {
            (self.held, self.urgent) = (0, false);
            self.submit_ring();
            if self.q.ready() {
                return true;
            }
        }
        (self.held, self.urgent) = (0, false);
        if self.bell.is_none() && self.q.backend() != Backend::Uring && self.file_flying > 0 {
            self.enters.waits += 1;
            return self.file_pool.wait(timeout);
        }
        self.enters.waits += 1;
        // A signal cut wait is a spurious wake. A refused enter keeps its entries owed.
        let _ = self.q.tick(Some(timeout));
        self.queued = self.q.unsubmitted();
        self.q.ready() || self.file_pool.ready()
    }
}
