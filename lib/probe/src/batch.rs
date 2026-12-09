//! Many files opened at once over one reactor. Each slot runs one [`OpenAt`], its opens and reads
//! go out as reactor ops, so a ring holds every slot's read in flight together.

// App-side setup before any pipeline, the slots and their buffers live for the batch.
#![allow(clippy::disallowed_methods)]

use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use profluens_core::buffer::{Buffer, BufferFlags};
use profluens_core::fetch::{Fetch, Need, Step};
use profluens_core::id::{ElementId, FormatId};
use profluens_core::io::{
    Completion, Handle, IoError, IoResult, Name, Op, OpId, OpenMode, Reactor, Submission,
};
use profluens_core::memory::{Memory, Pool};
use profluens_core::time::Timestamp;

use crate::{Caps, OpenAt, OpenError, Opened, Want};

/// Low-bit `user` tags of the ops, combined with the batch's unique stamp.
const OPEN: u64 = 1;
const READ: u64 = 2;
const CLOSE: u64 = 3;

static NEXT_BATCH: AtomicU64 = AtomicU64::new(1);

/// One wait in the reactor.
const PARK: Duration = Duration::from_millis(500);

/// Turns in a row the reactor holds nothing in flight while files wait on it, then they fail.
const IDLE_TURNS: u32 = 2;

/// How long ops in flight may go without a completion, a seeking disk under a deep queue takes
/// seconds.
pub const PATIENCE: Duration = Duration::from_secs(30);

/// Why one file of a batch has no [`Opened`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BatchError {
    Open(IoError),
    Read {
        need: Need,
        error: IoError,
    },
    /// No buffer of `len` bytes could be had for a read.
    NoBuffer {
        len: usize,
    },
    Fetch(OpenError),
    /// The reactor cancelled an op of the file.
    Cancelled,
    /// The reactor held none of the file's ops, or completed nothing for the batch's patience.
    Stalled,
}

impl fmt::Display for BatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BatchError::Open(error) => write!(f, "open: {error}"),
            BatchError::Read { need, error } => {
                write!(f, "{} bytes at byte {} cannot be read, {error}", need.len, need.at)
            }
            BatchError::NoBuffer { len } => write!(f, "no buffer of {len} bytes"),
            BatchError::Fetch(error) => error.fmt(f),
            BatchError::Cancelled => f.write_str("cancelled"),
            BatchError::Stalled => f.write_str("the reactor stalled"),
        }
    }
}

impl std::error::Error for BatchError {
    /// A refused open's cause, as [`OpenError`] gives it.
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            BatchError::Fetch(error) => error.source(),
            _ => None,
        }
    }
}

/// What one file's open read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reads {
    /// The machine's Needs answered, a short read finished in more ops counts once.
    pub needs: u32,
    pub bytes: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    Idle,
    Opening,
    Reading { need: Need, got: usize },
}

struct Slot {
    phase: Phase,
    /// The index of the path in the batch's input.
    input: usize,
    /// The op in flight, a completion of any other is a straggler of a file gone.
    op: OpId,
    handle: Handle,
    machine: Option<OpenAt>,
    /// The read buffer, out with the op while a read is in flight.
    buf: Option<Memory>,
    reads: Reads,
}

impl Slot {
    fn idle() -> Slot {
        Slot {
            phase: Phase::Idle,
            input: 0,
            op: OpId(u64::MAX),
            handle: Handle::NONE,
            machine: None,
            buf: None,
            reads: Reads::default(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DetachedKind {
    Opening,
    Closing(Handle),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct DetachedOp {
    slot: u32,
    op: OpId,
    user: u64,
    kind: DetachedKind,
}

/// Opens paths `depth` at a time over a caller's reactor. One per thread, reused across runs.
///
/// Requires exclusive use of the reactor during [`OpenBatch::run`] and [`OpenBatch::drain`],
/// because `Reactor::run_once` drains the reactor's completion stream.
pub struct OpenBatch {
    want: Want,
    caps: Caps,
    pool: Pool,
    slots: Vec<Slot>,
    free: Vec<u32>,
    detached: Vec<DetachedOp>,
    subs: Vec<Submission>,
    names: Vec<u8>,
    comps: Vec<(ElementId, Completion)>,
    batch_tag: u64,
    next_op: u32,
    patience: Duration,
}

impl OpenBatch {
    pub fn new(depth: usize, want: Want, caps: Caps) -> OpenBatch {
        let depth = depth.clamp(1, u32::MAX as usize >> 1);
        let mut slots = Vec::with_capacity(depth);
        slots.resize_with(depth, Slot::idle);
        OpenBatch {
            want,
            caps,
            // a window buffer per slot, larger reads come from the heap and go back at the end
            pool: Pool::bounded(caps.window.max(1), depth as u32),
            slots,
            free: (0..depth as u32).rev().collect(),
            detached: Vec::with_capacity(depth),
            subs: Vec::with_capacity(2 * depth),
            names: Vec::with_capacity(depth * 128),
            comps: Vec::with_capacity(2 * depth),
            batch_tag: NEXT_BATCH.fetch_add(1, Ordering::Relaxed) << 2,
            next_op: 0,
            patience: PATIENCE,
        }
    }

    /// How long ops in flight may go without a completion before their files fail, [`PATIENCE`]
    /// by default.
    pub fn set_patience(&mut self, patience: Duration) {
        self.patience = patience;
    }

    pub fn depth(&self) -> usize {
        self.slots.len()
    }

    /// Detached opens or closes still waiting to settle on the reactor after a timed-out run.
    pub fn lingering(&self) -> usize {
        self.detached.len() + self.subs.len()
    }

    /// Drains any lingering detached opens or closes left behind by an earlier timed-out run.
    /// Requires exclusive use of `reactor` for the duration of the call, because
    /// `Reactor::run_once` consumes the reactor's completion stream. Returns `true` when every
    /// batch-owned handle has been closed and settled.
    pub fn drain(&mut self, reactor: &mut dyn Reactor) -> bool {
        self.drain_closes(reactor);
        self.lingering() == 0
    }

    /// Opens every path, calling `emit` once per path with its input index, in completion order.
    /// Paths go out in input order, so a caller sorting them by where they lie keeps a disk's
    /// head moving one way.
    ///
    /// The caller must grant exclusive access to `reactor` for the duration of this call. If
    /// patience expires before cancelled opens or closes settle, [`OpenBatch::lingering`] is
    /// nonzero and [`OpenBatch::drain`] can reclaim them later on the same reactor.
    pub fn run<P, E>(&mut self, reactor: &mut dyn Reactor, paths: &[P], mut emit: E)
    where
        P: AsRef<Path>,
        E: FnMut(usize, Result<Opened, BatchError>, Reads),
    {
        let mut next = 0;
        let mut idle_turns = 0u32;
        let mut last_progress = Instant::now();
        loop {
            while next < paths.len() {
                let Some(idx) = self.free.pop() else { break };
                self.admit(idx as usize, next, paths[next].as_ref());
                next += 1;
            }
            if self.free.len() == self.slots.len() {
                break;
            }
            reactor.submit(&mut self.subs, &self.names);
            self.names.clear();
            reactor.run_once(&mut self.comps);
            let mut made_progress = false;
            let mut comps = std::mem::take(&mut self.comps);
            for (element, completion) in comps.drain(..) {
                made_progress |= self.complete(element.0 as usize, completion, &mut emit);
            }
            self.comps = comps;
            if made_progress {
                idle_turns = 0;
                last_progress = Instant::now();
                continue;
            }
            if !self.subs.is_empty() {
                if last_progress.elapsed() >= self.patience {
                    idle_turns = 0;
                    last_progress = Instant::now();
                    self.stall_active(&mut emit);
                }
                continue;
            }
            idle_turns = if reactor.is_idle() { idle_turns + 1 } else { 0 };
            let mut elapsed = last_progress.elapsed();
            if idle_turns == 0 && elapsed < self.patience {
                let wait = PARK.min(self.patience.saturating_sub(elapsed));
                let _ = reactor.park(wait);
                elapsed = last_progress.elapsed();
            }
            if idle_turns >= IDLE_TURNS || elapsed >= self.patience {
                idle_turns = 0;
                last_progress = Instant::now();
                self.stall_active(&mut emit);
            }
        }
        self.drain_closes(reactor);
    }

    fn stall_active<E>(&mut self, emit: &mut E)
    where
        E: FnMut(usize, Result<Opened, BatchError>, Reads),
    {
        for idx in 0..self.slots.len() {
            match self.slots[idx].phase {
                Phase::Idle => {}
                Phase::Opening => {
                    let op = self.slots[idx].op;
                    self.cancel(idx, op);
                    self.detached.push(DetachedOp {
                        slot: idx as u32,
                        op,
                        user: self.user_tag(OPEN),
                        kind: DetachedKind::Opening,
                    });
                    self.finish(idx, Err(BatchError::Stalled), emit);
                }
                Phase::Reading { .. } => {
                    let op = self.slots[idx].op;
                    self.cancel(idx, op);
                    self.finish(idx, Err(BatchError::Stalled), emit);
                }
            }
        }
    }

    /// Sends pending closes and waits for all batch-owned closes and cancelled opens to settle,
    /// closing any late open handles so none outlive the run.
    fn drain_closes(&mut self, reactor: &mut dyn Reactor) {
        if self.subs.is_empty() && self.detached.is_empty() {
            return;
        }
        let mut idle_turns = 0u32;
        let mut last_progress = Instant::now();
        while !self.subs.is_empty() || !self.detached.is_empty() {
            if !self.subs.is_empty() {
                reactor.submit(&mut self.subs, &self.names);
                self.names.clear();
            }
            reactor.run_once(&mut self.comps);
            let mut made_progress = false;
            let mut comps = std::mem::take(&mut self.comps);
            for (_, completion) in comps.drain(..) {
                made_progress |= self.complete_detached(&completion);
            }
            self.comps = comps;
            if self.subs.is_empty() && self.detached.is_empty() {
                break;
            }
            if made_progress {
                idle_turns = 0;
                last_progress = Instant::now();
                continue;
            }
            let mut elapsed = last_progress.elapsed();
            if elapsed >= self.patience {
                break;
            }
            if !self.subs.is_empty() {
                if !reactor.is_idle() {
                    let wait = PARK.min(self.patience.saturating_sub(elapsed));
                    let _ = reactor.park(wait);
                } else {
                    std::thread::yield_now();
                }
                continue;
            }
            idle_turns = if reactor.is_idle() { idle_turns + 1 } else { 0 };
            if idle_turns == 0 && elapsed < self.patience {
                let wait = PARK.min(self.patience.saturating_sub(elapsed));
                let _ = reactor.park(wait);
                elapsed = last_progress.elapsed();
            }
            if idle_turns >= IDLE_TURNS || elapsed >= self.patience {
                break;
            }
        }
        self.comps.clear();
    }

    fn user_tag(&self, kind: u64) -> u64 {
        self.batch_tag | kind
    }

    fn op_id(&mut self, idx: usize) -> OpId {
        self.next_op = self.next_op.wrapping_add(1);
        OpId(((idx as u64) << 32) | u64::from(self.next_op))
    }

    fn admit(&mut self, idx: usize, input: usize, path: &Path) {
        let bytes = path.as_os_str().as_encoded_bytes();
        let name = Name { off: self.names.len() as u32, len: bytes.len() as u32 };
        self.names.extend_from_slice(bytes);
        let op = self.op_id(idx);
        let slot = &mut self.slots[idx];
        slot.phase = Phase::Opening;
        slot.input = input;
        slot.op = op;
        slot.reads = Reads::default();
        self.subs.push(Submission {
            op,
            element: ElementId(idx as u32),
            kind: Op::Open { path: name, mode: OpenMode::Random },
            buf: None,
            user: self.user_tag(OPEN),
            fd: None,
        });
    }

    fn complete_detached(&mut self, completion: &Completion) -> bool {
        let Some(pos) = self
            .detached
            .iter()
            .position(|entry| entry.op == completion.op && entry.user == completion.user)
        else {
            return false;
        };
        let entry = self.detached.swap_remove(pos);
        match entry.kind {
            DetachedKind::Opening => {
                if let IoResult::File { handle, .. } = completion.result {
                    self.close(entry.slot as usize, handle);
                }
                true
            }
            DetachedKind::Closing(handle) => {
                if completion.result == IoResult::Err(IoError::Full) {
                    self.close(entry.slot as usize, handle);
                    false
                } else {
                    true
                }
            }
        }
    }

    /// Processes one completion, returning `true` only when it advanced an active slot, bytes
    /// read or the file done.
    fn complete<E>(&mut self, idx: usize, completion: Completion, emit: &mut E) -> bool
    where
        E: FnMut(usize, Result<Opened, BatchError>, Reads),
    {
        let expected_user = match self.slots.get(idx).map(|slot| slot.phase) {
            Some(Phase::Opening) => self.user_tag(OPEN),
            Some(Phase::Reading { .. }) => self.user_tag(READ),
            _ => 0,
        };
        let matches_active = self.slots.get(idx).is_some_and(|slot| {
            slot.phase != Phase::Idle
                && completion.op == slot.op
                && completion.user == expected_user
        });
        if !matches_active {
            let _ = self.complete_detached(&completion);
            return false;
        }
        let slot = &mut self.slots[idx];
        match (slot.phase, completion.result) {
            (Phase::Opening, IoResult::File { handle, len, .. }) => {
                slot.handle = handle;
                slot.machine = Some(OpenAt::new(len, self.want, self.caps));
                self.pump(idx, emit);
            }
            (Phase::Opening, IoResult::Err(error)) => {
                self.finish(idx, Err(BatchError::Open(error)), emit)
            }
            (Phase::Reading { need, got }, IoResult::Ok(n)) => {
                slot.buf = completion.buf.map(|buf| buf.memory);
                let got = got + n;
                if n > 0 && got < need.len {
                    slot.phase = Phase::Reading { need, got };
                    self.submit_read(idx, need, got);
                    return true;
                }
                let (Some(machine), Some(buf)) = (slot.machine.as_mut(), slot.buf.as_ref()) else {
                    self.finish(idx, Err(BatchError::Cancelled), emit);
                    return true;
                };
                let landed = got.min(buf.len());
                machine.buf()[..landed].copy_from_slice(&buf.data()[..landed]);
                machine.filled(landed);
                slot.reads.needs += 1;
                slot.reads.bytes += landed as u64;
                self.pump(idx, emit);
                // an empty read that asks another is no progress, a file read past its end stalls
                return landed > 0 || self.slots[idx].phase == Phase::Idle;
            }
            (Phase::Reading { need, .. }, IoResult::Err(error)) => {
                self.finish(idx, Err(BatchError::Read { need, error }), emit)
            }
            _ => self.finish(idx, Err(BatchError::Cancelled), emit),
        }
        true
    }

    /// Polls the slot's machine until it is done or waits on a read.
    fn pump<E>(&mut self, idx: usize, emit: &mut E)
    where
        E: FnMut(usize, Result<Opened, BatchError>, Reads),
    {
        loop {
            let Some(machine) = self.slots[idx].machine.as_mut() else {
                return self.finish(idx, Err(BatchError::Cancelled), emit);
            };
            match machine.poll() {
                Ok(Step::Done(opened)) => return self.finish(idx, Ok(opened), emit),
                Err(error) => return self.finish(idx, Err(BatchError::Fetch(error)), emit),
                Ok(Step::Need(need)) if need.len == 0 => machine.filled(0),
                Ok(Step::Need(need)) => {
                    if !self.room(idx, need.len) {
                        return self.finish(idx, Err(BatchError::NoBuffer { len: need.len }), emit);
                    }
                    self.slots[idx].phase = Phase::Reading { need, got: 0 };
                    return self.submit_read(idx, need, 0);
                }
            }
        }
    }

    /// Makes the slot's buffer hold `len` bytes, a window slot when it fits one.
    fn room(&mut self, idx: usize, len: usize) -> bool {
        let slot = &mut self.slots[idx];
        if slot.buf.as_ref().is_some_and(|buf| buf.capacity() >= len) {
            return true;
        }
        slot.buf = None;
        let fits = len <= self.pool.slot_size();
        slot.buf = match fits.then(|| self.pool.try_acquire()).flatten() {
            Some(buf) => Some(buf),
            None => self.pool.acquire_exact(len),
        };
        slot.buf.is_some()
    }

    fn submit_read(&mut self, idx: usize, need: Need, got: usize) {
        let op = self.op_id(idx);
        let user = self.user_tag(READ);
        let slot = &mut self.slots[idx];
        slot.op = op;
        let Some(memory) = slot.buf.take() else { return };
        self.subs.push(Submission {
            op,
            element: ElementId(idx as u32),
            kind: Op::Read {
                handle: slot.handle,
                offset: need.at + got as u64,
                at: got as u32,
                len: (need.len - got) as u32,
            },
            buf: Some(Buffer {
                memory,
                pts: Timestamp::ZERO,
                dts: Timestamp::ZERO,
                duration: Timestamp::ZERO,
                flags: BufferFlags::default(),
                format: FormatId(0),
                sync: None,
            }),
            user,
            fd: None,
        });
    }

    fn cancel(&mut self, idx: usize, target: OpId) {
        if target == OpId(u64::MAX) {
            return;
        }
        let op = self.op_id(idx);
        self.subs.push(Submission {
            op,
            element: ElementId(idx as u32),
            kind: Op::Cancel { target },
            buf: None,
            user: 0,
            fd: None,
        });
    }

    fn close(&mut self, idx: usize, handle: Handle) {
        if handle.is_none() {
            return;
        }
        let op = self.op_id(idx);
        let user = self.user_tag(CLOSE);
        self.detached.push(DetachedOp {
            slot: idx as u32,
            op,
            user,
            kind: DetachedKind::Closing(handle),
        });
        self.subs.push(Submission {
            op,
            element: ElementId(idx as u32),
            kind: Op::Close { handle },
            buf: None,
            user,
            fd: None,
        });
    }

    /// Emits the file's result, closes it and frees the slot. A heap buffer past the window goes.
    fn finish<E>(&mut self, idx: usize, result: Result<Opened, BatchError>, emit: &mut E)
    where
        E: FnMut(usize, Result<Opened, BatchError>, Reads),
    {
        let slot = &mut self.slots[idx];
        let (input, reads, handle) = (slot.input, slot.reads, slot.handle);
        slot.phase = Phase::Idle;
        slot.op = OpId(u64::MAX);
        slot.handle = Handle::NONE;
        slot.machine = None;
        if slot.buf.as_ref().is_some_and(|buf| buf.capacity() > self.pool.slot_size()) {
            slot.buf = None;
        }
        self.close(idx, handle);
        self.free.push(idx as u32);
        emit(input, result, reads);
    }
}
