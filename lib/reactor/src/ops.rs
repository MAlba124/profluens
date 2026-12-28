use std::io::{self, ErrorKind};
use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};

use profluens_core::io::{Handle, IoError, IoResult, Op, OpId, Submission};
use rustix::io::Errno;
use stein_io::Backend;
use stein_io::queue::{self, Cqe, Fd, Key};

use crate::file_pool::{FileDone, FileJob, FileOutcome, FileWork, JobTag, Lane};
use crate::punt::{
    CONCURRENT_INLINE_MAX_BYTES, RANDOM_MISS_THRESHOLD, ReadDispatch, ReadPunt, ReadTry,
};
use crate::{BELL, Gate, HINT, Kind, NONE, OsReactor, Slot, State, errno, io_error, sys};

pub(crate) enum Started {
    Flying,
    Wait,
    Done(IoResult),
}

/// The sides of its fd `kind` holds while on the queue, a read of a file only when kept in order.
fn side(kind: &Op, ordered: bool) -> (bool, bool) {
    match kind {
        Op::Recv { .. } | Op::Accept { .. } | Op::RecvMany { .. } => (true, false),
        Op::Read { .. } => (ordered, false),
        Op::Send { .. } | Op::SendTo { .. } | Op::SendMany { .. } => (false, true),
        _ => (false, false),
    }
}

/// The last offset a file can have. A read past it ends and a write fails.
const LAST_OFFSET: u64 = i64::MAX as u64;

/// The file position `progress` bytes past `offset`, None past [`LAST_OFFSET`].
fn file_at(offset: u64, progress: usize) -> Option<u64> {
    offset.checked_add(progress as u64).filter(|&at| at <= LAST_OFFSET)
}

/// Where a read goes on and how many of its `want` bytes a file can hold there, None for none.
fn file_span(offset: u64, progress: usize, want: usize) -> Option<(u64, usize)> {
    let at = file_at(offset, progress)?;
    let len = want.min(usize::try_from(LAST_OFFSET - at).unwrap_or(usize::MAX));
    (len > 0).then_some((at, len))
}

pub(crate) fn is_file(kind: &Op) -> bool {
    matches!(kind, Op::Read { .. } | Op::Write { .. }) || is_path(kind)
}

fn is_path(kind: &Op) -> bool {
    matches!(kind, Op::Open { .. } | Op::Stat { .. } | Op::Rename { .. } | Op::Unlink { .. })
}

pub(crate) fn moved(c: &Cqe) -> IoResult {
    match c.result() {
        Ok(n) => IoResult::Ok(n as usize),
        Err(e) => IoResult::Err(errno(e)),
    }
}

impl OsReactor {
    pub(crate) fn start(&mut self, idx: u32) -> Started {
        let Some(p) = self.ops[idx as usize].as_ref() else {
            return Started::Wait;
        };
        let (kind, on) = (p.kind, p.on);
        if is_path(&kind) {
            return self.start_path(idx);
        }
        let (fd, tag, busy_read, busy_write, ordered) = match self.slot(on) {
            // A close waits for the slot's flying count to drop, new work would hold it up.
            Ok(s) if s.closing != NONE => return Started::Done(IoResult::Err(IoError::BadHandle)),
            Ok(s) => (s.raw(), tag(&s.kind), s.busy_read, s.busy_write, s.ordered),
            Err(e) => return Started::Done(IoResult::Err(e)),
        };
        let (read, write) = side(&kind, ordered);
        if (read && busy_read) || (write && busy_write) {
            return Started::Wait;
        }
        if let (Op::Read { offset, at, len, .. }, Tag::File) = (kind, tag) {
            return self.start_file_read(idx, on, fd, offset, at, len);
        }
        // Nothing left to write skips the kernel, whose 0 would read as a full disk.
        if let (Op::Write { .. }, Tag::File) = (kind, tag)
            && let Some(pending) = self.ops[idx as usize].as_ref()
            && pending.buf.as_ref().is_some_and(|buf| buf.memory.len() <= pending.progress)
        {
            return Started::Done(IoResult::Ok(pending.progress));
        }
        if let (Op::Write { offset, .. }, Tag::File) = (kind, tag)
            && self.q.backend() != Backend::Uring
        {
            return self.start_file_write_pool(idx, on, offset);
        }
        let Some(p) = self.ops[idx as usize].as_mut() else {
            return Started::Wait;
        };
        let progress = p.progress;
        let Some(buf) = p.buf.as_mut() else {
            let op = match (kind, tag) {
                (Op::RecvMany { .. }, Tag::Stream | Tag::Udp) => return self.start_many(idx, on),
                (Op::Accept { .. }, Tag::Listener) => {
                    queue::Op::Accept { fd: Fd::Raw(fd), multi: false }
                }
                (Op::Accept { .. }, _) => return Started::Done(IoResult::Err(IoError::WrongKind)),
                (Op::Ready { .. }, _) => {
                    queue::Op::Poll { fd: Fd::Raw(fd), events: libc::POLLIN as u32, multi: false }
                }
                _ => return Started::Done(IoResult::Err(IoError::Unsupported)),
            };
            return self.push(idx, op);
        };
        let fd = Fd::Raw(fd);
        let op = match (kind, tag) {
            (Op::Write { offset, .. }, Tag::File) => {
                let Some(at) = file_at(offset, progress) else {
                    return Started::Done(IoResult::Err(errno(Errno::INVAL)));
                };
                queue::Op::Write { fd, mem: sys::from(buf, progress), at }
            }
            (Op::Recv { .. }, Tag::Stream | Tag::Udp) => {
                queue::Op::Recv { fd, mem: sys::into(buf) }
            }
            (Op::Recv { .. }, Tag::Pipe) => {
                queue::Op::Poll { fd, events: libc::POLLIN as u32, multi: false }
            }
            (Op::Send { skip, .. }, Tag::Stream | Tag::Udp)
                if buf.memory.len() <= skip as usize =>
            {
                return Started::Done(IoResult::Ok(0));
            }
            (Op::Send { skip, .. }, Tag::Stream | Tag::Udp) => {
                queue::Op::Send { fd, mem: sys::from(buf, skip as usize) }
            }
            (Op::SendTo { addr, .. }, Tag::Udp) => {
                queue::Op::SendTo { fd, mem: sys::from(buf, 0), to: addr }
            }
            (Op::SendMany { addr, segment, .. }, Tag::Udp) => {
                return self.start_send_many(idx, fd, addr, segment);
            }
            _ => return Started::Done(IoResult::Err(IoError::WrongKind)),
        };
        self.push(idx, op)
    }

    /// The enter refusal a test injected in place of the next push, taken once.
    #[cfg(test)]
    pub(crate) fn injected_refusal(&mut self) -> Option<stein_io::IoError> {
        self.faults.refuse_push.take().map(stein_io::IoError::Kernel)
    }

    #[cfg(not(test))]
    #[inline(always)]
    pub(crate) fn injected_refusal(&mut self) -> Option<stein_io::IoError> {
        None
    }

    /// What stands in for the next push, the refusal of a shut pump or one a test injected.
    pub(crate) fn refusal(&mut self) -> Option<stein_io::IoError> {
        if self.gate == Gate::Shut {
            return Some(stein_io::IoError::OpsFull);
        }
        self.injected_refusal()
    }

    /// A push the queue refused. A full table, or a full SQ whose enter the kernel turned away
    /// for now, waits for a later pump and shuts this one. The flush enters and pumps once more.
    pub(crate) fn refused(&mut self, error: stein_io::IoError) -> Started {
        match error {
            stein_io::IoError::OpsFull => {}
            stein_io::IoError::Kernel(Errno::AGAIN | Errno::BUSY | Errno::INTR) => {
                self.urgent = true;
            }
            stein_io::IoError::Kernel(kernel) => {
                return Started::Done(IoResult::Err(errno(kernel)));
            }
            _ => return Started::Done(IoResult::Err(IoError::Unsupported)),
        }
        if self.gate == Gate::Open {
            self.gate = Gate::Shut;
        }
        Started::Wait
    }

    pub(crate) fn push(&mut self, idx: u32, op: queue::Op) -> Started {
        if let Some(error) = self.refusal() {
            return self.refused(error);
        }
        match self.q.push(op, idx as u64) {
            Ok(key) => {
                self.flying(idx, key);
                Started::Flying
            }
            Err(error) => self.refused(error),
        }
    }

    fn start_file_read(
        &mut self,
        idx: u32,
        on: Handle,
        raw_fd: RawFd,
        offset: u64,
        at: u32,
        len: u32,
    ) -> Started {
        let Some(pending) = self.ops[idx as usize].as_mut() else {
            return Started::Wait;
        };
        let progress = pending.progress;
        let read_try = pending.read_try;
        let Some(buf) = pending.buf.as_mut() else {
            return Started::Done(IoResult::Err(IoError::Unsupported));
        };
        let buf_cap = buf.memory.capacity();
        let start_at = (at as usize).min(buf_cap);
        let total_want = (len as usize).min(buf_cap - start_at);
        let Some((file_at, remaining)) =
            file_span(offset, progress, total_want.saturating_sub(progress))
        else {
            buf.memory.set_len(start_at + progress);
            return Started::Done(IoResult::Ok(progress));
        };
        if self.q.backend() != Backend::Uring {
            if raw_fd < 0 {
                return Started::Done(IoResult::Err(IoError::BadHandle));
            }
            let Some(buf) = self.ops[idx as usize].as_mut().and_then(|pending| pending.buf.take())
            else {
                return Started::Done(IoResult::Err(IoError::Unsupported));
            };
            return self.submit_pool_op(
                idx,
                Lane::Slot(on.slot()),
                None,
                FileWork::Read {
                    fd: raw_fd,
                    offset: file_at,
                    at: start_at + progress,
                    len: remaining,
                    buf,
                },
            );
        }
        let mem = sys::into_range(buf, (start_at + progress) as u32, remaining as u32);
        let op = queue::Op::Read { fd: Fd::Raw(raw_fd), mem, at: file_at };
        let is_retry = matches!(
            read_try,
            ReadTry::RetryPunted | ReadTry::RetryUnsupported | ReadTry::PartialPunted
        );
        let prefer_parallel = remaining > CONCURRENT_INLINE_MAX_BYTES && self.file_active_ops > 0;
        let dispatch = if is_retry || prefer_parallel {
            ReadDispatch::Punted
        } else {
            self.drop_lapsed_probe(on);
            match self.slot_mut(on) {
                Ok(slot) => {
                    if slot.last_read_end != 0 && offset != slot.last_read_end {
                        slot.punt.on_seek();
                    }
                    slot.punt.decide()
                }
                Err(error) => return Started::Done(IoResult::Err(error)),
            }
        };
        let pushed = match (self.refusal(), dispatch) {
            (Some(error), _) => Err(error),
            (None, ReadDispatch::Nowait) => self.q.push_nowait(op, idx as u64),
            (None, ReadDispatch::Punted) => self.q.push_punted(op, idx as u64),
        };
        match pushed {
            Ok(key) => {
                if dispatch == ReadDispatch::Nowait {
                    let (file_dev, token) =
                        self.slot(on).map_or((0, 0), |slot| (slot.dev, slot.device_probe));
                    self.nowait_devs.record(file_dev);
                    self.devices.probe_read(file_dev, token);
                }
                if let Some(pending) = self.ops[idx as usize].as_mut() {
                    pending.read_try = match (read_try, dispatch) {
                        (ReadTry::PartialPunted, _) => ReadTry::PartialPunted,
                        (ReadTry::RetryUnsupported, _) => ReadTry::RetryUnsupported,
                        (_, ReadDispatch::Nowait) => ReadTry::Nowait,
                        (_, ReadDispatch::Punted) => ReadTry::Punted,
                    };
                }
                if !is_retry {
                    if let Ok(slot) = self.slot_mut(on) {
                        if !prefer_parallel {
                            slot.punt.commit_dispatch(dispatch);
                        }
                        slot.last_read_end = offset.saturating_add(total_want as u64);
                    }
                    if dispatch == ReadDispatch::Punted {
                        self.punt_stats.punted_direct += 1;
                    }
                }
                self.flying(idx, key);
                Started::Flying
            }
            Err(error) => self.refused(error),
        }
    }

    fn start_file_write_pool(&mut self, idx: u32, on: Handle, offset: u64) -> Started {
        let raw_fd = match self.slot(on) {
            Ok(slot) if slot.raw() >= 0 => slot.raw(),
            _ => return Started::Done(IoResult::Err(IoError::BadHandle)),
        };
        let Some(pending) = self.ops[idx as usize].as_mut() else {
            return Started::Wait;
        };
        let progress = pending.progress;
        let Some(file_at) = file_at(offset, progress) else {
            return Started::Done(IoResult::Err(errno(Errno::INVAL)));
        };
        let Some(buf) = pending.buf.take() else {
            return Started::Done(IoResult::Err(IoError::Unsupported));
        };
        self.submit_pool_op(
            idx,
            Lane::Slot(on.slot()),
            None,
            FileWork::Write { fd: raw_fd, offset: file_at, skip: progress, buf },
        )
    }

    pub(crate) fn submit_pool_op(
        &mut self,
        idx: u32,
        lane: Lane,
        block: Option<(u32, Box<[u8]>)>,
        work: FileWork,
    ) -> Started {
        self.ensure_pool_bell();
        let job = FileJob { tag: JobTag::Op(idx), lane, block, work };
        match self.file_pool.submit(job) {
            Ok(()) => {
                self.pool_flying(idx);
                Started::Flying
            }
            Err(rejected) => {
                if let Some((block_id, room)) = rejected.block
                    && let Some(slot) = self.blocks.get_mut(block_id as usize)
                {
                    *slot = Some(room);
                }
                if let Some(pending) = self.ops[idx as usize].as_mut() {
                    match rejected.work {
                        FileWork::Read { buf, .. } | FileWork::Write { buf, .. } => {
                            pending.buf = Some(buf);
                        }
                        _ => {}
                    }
                }
                Started::Wait
            }
        }
    }

    fn pool_flying(&mut self, idx: u32) {
        let Some(pending) = self.ops[idx as usize].as_mut() else {
            return;
        };
        pending.pool_flying = true;
        pending.state = State::Flying;
        let (kind, on) = (pending.kind, pending.on);
        self.file_flying += 1;
        self.file_active_ops += 1;
        if let Ok(slot) = self.slot_mut(on) {
            let (read, write) = side(&kind, slot.ordered);
            slot.busy_read |= read;
            slot.busy_write |= write;
            slot.flying += 1;
        }
    }

    pub(crate) fn flying(&mut self, idx: u32, key: Key) {
        let Some(p) = self.ops[idx as usize].as_mut() else {
            return;
        };
        p.key = Some(key);
        p.state = State::Flying;
        self.queued = true;
        let (kind, on) = (p.kind, p.on);
        if is_file(&kind) {
            self.file_flying += 1;
            self.file_active_ops += 1;
        }
        if let Ok(s) = self.slot_mut(on) {
            let (read, write) = side(&kind, s.ordered);
            s.busy_read |= read;
            s.busy_write |= write;
            s.flying += 1;
        }
    }

    pub(crate) fn grounded(&mut self, idx: u32) -> (Op, Handle, State) {
        let Some(p) = self.ops[idx as usize].as_mut() else {
            return (Op::Close { handle: Handle::NONE }, Handle::NONE, State::Waiting);
        };
        let (kind, on, state, was_pool) = (p.kind, p.on, p.state, p.pool_flying);
        p.key = None;
        p.pool_flying = false;
        p.state = State::Waiting;
        if was_pool || is_file(&kind) {
            self.file_flying = self.file_flying.saturating_sub(1);
            if !state.cancelled() {
                self.file_active_ops = self.file_active_ops.saturating_sub(1);
            }
        }
        if let Ok(s) = self.slot_mut(on) {
            let (read, write) = side(&kind, s.ordered);
            s.busy_read &= !read;
            s.busy_write &= !write;
            s.flying = s.flying.saturating_sub(1);
        }
        (kind, on, state)
    }

    pub(crate) fn landed_file_done(&mut self, done: FileDone) {
        if let Some((block_id, room)) = done.block
            && let Some(slot) = self.blocks.get_mut(block_id as usize)
        {
            *slot = Some(room);
        }
        let idx = match done.tag {
            JobTag::Hint(slot_idx) => return self.landed_hint(slot_idx),
            JobTag::Detached => return,
            JobTag::Op(idx) => idx,
        };
        if !self.ops.get(idx as usize).and_then(Option::as_ref).is_some_and(|p| p.pool_flying) {
            return;
        }
        let (kind, on, state) = self.grounded(idx);
        let outcome = match done.outcome {
            FileOutcome::Read { buf, bytes } => {
                if let Some(pending) = self.ops[idx as usize].as_mut() {
                    pending.buf = Some(buf);
                }
                if state.cancelled() {
                    self.finish(idx, IoResult::Cancelled);
                    return self.closable(on);
                }
                match (kind, bytes) {
                    (Op::Read { handle, offset, at, .. }, Ok(count)) => {
                        let (progress, start_at) =
                            self.ops[idx as usize].as_ref().map_or((0, 0), |pending| {
                                let cap = pending.buf.as_ref().map_or(0, |b| b.memory.capacity());
                                (pending.progress, (at as usize).min(cap))
                            });
                        let total = progress + count;
                        if let Some(buf) =
                            self.ops[idx as usize].as_mut().and_then(|pending| pending.buf.as_mut())
                        {
                            buf.memory.set_len(start_at + total);
                        }
                        let hint = match self.slot_mut(handle) {
                            Ok(Slot { kind: Kind::File { hygiene }, .. }) => {
                                hygiene.on_read(offset, total)
                            }
                            _ => None,
                        };
                        if let Some(hint) = hint {
                            self.hint(handle, hint);
                        }
                        self.finish(idx, IoResult::Ok(total));
                    }
                    (_, Err(err)) => self.finish(idx, IoResult::Err(errno(err))),
                    _ => self.finish(idx, IoResult::Err(IoError::Unsupported)),
                }
                return self.closable(on);
            }
            FileOutcome::Write { buf, bytes } => {
                if let Some(pending) = self.ops[idx as usize].as_mut() {
                    pending.buf = Some(buf);
                }
                if state.cancelled() {
                    self.finish(idx, IoResult::Cancelled);
                    return self.closable(on);
                }
                self.finish_write_step(idx, bytes);
                return self.closable(on);
            }
            other => other,
        };
        if state.cancelled() {
            if let FileOutcome::Opened { fd, .. } = outcome {
                self.file_pool.close_detached(fd);
            }
            self.finish(idx, IoResult::Cancelled);
            return self.closable(on);
        }
        match outcome {
            FileOutcome::Opened { fd, mode, stat } => self.opened_pool(idx, fd, mode, stat),
            FileOutcome::NotAFile => self.finish(idx, IoResult::Err(IoError::NotAFile)),
            FileOutcome::Stat { len } => {
                self.finish(idx, IoResult::File { handle: Handle::NONE, len, in_order: false });
            }
            FileOutcome::Unit => self.finish(idx, IoResult::Ok(0)),
            FileOutcome::Err(err) => self.finish(idx, IoResult::Err(errno(err))),
            FileOutcome::Read { .. } | FileOutcome::Write { .. } => {}
        }
        self.closable(on);
    }

    pub(crate) fn closable(&mut self, on: Handle) {
        let close = match self.slot(on) {
            Ok(s) if s.flying == 0 && s.closing != NONE => s.closing,
            _ => return,
        };
        self.close_now(on, close);
    }

    pub(crate) fn landed(&mut self, c: Cqe) {
        if c.user == BELL {
            self.bell_flying = false;
            if let Some(bell) = &self.bell {
                bell.heard();
            }
            return;
        }
        if c.user & HINT != 0 {
            return self.landed_hint(c.user as u32);
        }
        let idx = c.user as u32;
        let Some(p) =
            self.ops.get(idx as usize).and_then(Option::as_ref).filter(|p| p.key.is_some())
        else {
            return;
        };
        if let Op::RecvMany { .. } = p.kind {
            let on = p.on;
            return self.landed_many(idx, &c, on);
        }
        let (kind, on, state) = self.grounded(idx);
        if state.cancelled() {
            if matches!(kind, Op::Read { .. }) {
                self.abort_pending_read_probe(idx, on);
            }
            if matches!(kind, Op::Connect { .. }) {
                self.release(on);
            }
            // An accept that won the race made a connection nobody will hear of.
            if matches!(kind, Op::Accept { .. }) && c.res >= 0 {
                drop(sys::adopt(c.res as RawFd));
            }
            if is_path(&kind) {
                self.path_cancelled(idx, &c);
            }
            self.finish(idx, IoResult::Cancelled);
            return self.closable(on);
        }
        if is_path(&kind) {
            self.landed_path(idx, &c);
            return self.closable(on);
        }
        match kind {
            Op::Read { handle, offset, at, len } => {
                self.landed_read(idx, &c, handle, offset, at, len)
            }
            Op::Write { .. } => self.landed_write(idx, &c),
            Op::Connect { addr } => self.landed_connect(idx, &c, on, addr),
            Op::Accept { .. } => self.landed_accept(idx, &c),
            Op::Recv { .. } if self.slot(on).is_ok_and(|s| matches!(s.kind, Kind::Pipe)) => {
                self.landed_pipe(idx, &c, on)
            }
            Op::Recv { .. } => {
                let result = moved(&c);
                if let (IoResult::Ok(n), Some(Some(p))) = (result, self.ops.get_mut(idx as usize))
                    && let Some(b) = p.buf.as_mut()
                {
                    b.memory.set_len(n);
                }
                self.finish(idx, result);
            }
            _ => self.finish(idx, moved(&c)),
        }
        self.closable(on);
    }

    fn landed_read(&mut self, idx: u32, cqe: &Cqe, handle: Handle, offset: u64, at: u32, len: u32) {
        let Some(pending) = self.ops[idx as usize].as_ref() else {
            return;
        };
        let (read_try, progress) = (pending.read_try, pending.progress);
        let (start_at, total_want) = pending.buf.as_ref().map_or((0, 0), |buf| {
            let cap = buf.memory.capacity();
            let from = (at as usize).min(cap);
            (from, (len as usize).min(cap - from))
        });
        let result = self.read_result(read_try, cqe);
        if read_try == ReadTry::Nowait && self.handle_nowait_read(idx, result, handle, total_want) {
            return;
        }
        let bytes = match result {
            Ok(count) => {
                let count = count as usize;
                match read_try {
                    ReadTry::PartialPunted => {
                        if count == 0 {
                            self.record_read_hit(handle);
                        } else {
                            self.punt_stats.nowait_partials += 1;
                            self.record_read_miss(handle);
                        }
                    }
                    ReadTry::RetryUnsupported => self.latch_nowait_unsupported(handle),
                    _ => {}
                }
                count
            }
            Err(_) if read_try == ReadTry::PartialPunted && progress > 0 => {
                // Linux buffered reads return the copied prefix before surfacing a later error.
                self.punt_stats.nowait_partials += 1;
                self.record_read_miss(handle);
                0
            }
            Err(error) => {
                if matches!(
                    read_try,
                    ReadTry::Nowait | ReadTry::RetryUnsupported | ReadTry::PartialPunted
                ) {
                    self.abort_read_probe(handle);
                }
                return self.finish(idx, IoResult::Err(errno(error)));
            }
        };
        let total = progress + bytes;
        if let Some(buf) = self.ops[idx as usize].as_mut().and_then(|pending| pending.buf.as_mut())
        {
            buf.memory.set_len(start_at + total);
        }
        let hint = match self.slot_mut(handle) {
            Ok(Slot { kind: Kind::File { hygiene }, .. }) => hygiene.on_read(offset, total),
            _ => None,
        };
        if let Some(hint) = hint {
            self.hint(handle, hint);
        }
        self.finish(idx, IoResult::Ok(total));
    }

    fn read_result(&self, read_try: ReadTry, cqe: &Cqe) -> Result<u32, Errno> {
        #[cfg(test)]
        {
            if read_try == ReadTry::Nowait {
                if let Some(err) = self.faults.refuse_nowait_errno {
                    return Err(err);
                }
                if self.faults.refuse_nowait {
                    return Err(Errno::OPNOTSUPP);
                }
                if let (Some(limit), Ok(count)) = (self.faults.short_nowait_bytes, cqe.result()) {
                    return Ok(count.min(limit as u32));
                }
            }
            if matches!(read_try, ReadTry::RetryUnsupported | ReadTry::PartialPunted)
                && let Some(err) = self.faults.refuse_retry_errno
            {
                return Err(err);
            }
        }
        #[cfg(not(test))]
        let _ = read_try;
        cqe.result()
    }

    fn handle_nowait_read(
        &mut self,
        idx: u32,
        result: Result<u32, Errno>,
        handle: Handle,
        total_want: usize,
    ) -> bool {
        match result {
            Ok(count) if count == 0 || count as usize >= total_want => {
                self.record_read_hit(handle);
                false
            }
            Ok(count) => {
                if let Some(pending) = self.ops[idx as usize].as_mut() {
                    pending.progress = count as usize;
                    pending.read_try = ReadTry::PartialPunted;
                }
                self.urgent = true;
                self.restart(idx);
                true
            }
            Err(Errno::AGAIN) => {
                self.punt_stats.nowait_misses += 1;
                self.record_read_miss(handle);
                if let Some(pending) = self.ops[idx as usize].as_mut() {
                    pending.read_try = ReadTry::RetryPunted;
                }
                self.urgent = true;
                self.restart(idx);
                true
            }
            Err(Errno::OPNOTSUPP | Errno::INVAL) => {
                // Retry unflagged first before downgrading the device so invalid requests do not
                // disable NOWAIT for unrelated opens.
                if let Some(pending) = self.ops[idx as usize].as_mut() {
                    pending.read_try = ReadTry::RetryUnsupported;
                }
                self.urgent = true;
                self.restart(idx);
                true
            }
            Err(_) => false,
        }
    }

    fn latch_nowait_unsupported(&mut self, handle: Handle) {
        self.punt_stats.nowait_unsupported += 1;
        let Ok(slot) = self.slot_mut(handle) else { return };
        let file_dev = slot.dev;
        slot.device_probe = 0;
        slot.punt.latch_always();
        self.devices.mark_no_nowait(file_dev);
        if file_dev != 0 {
            for sibling in &mut self.slots {
                if matches!(sibling.kind, Kind::File { .. }) && sibling.dev == file_dev {
                    sibling.device_probe = 0;
                    sibling.punt.latch_always();
                }
            }
        }
    }

    fn abort_read_probe(&mut self, handle: Handle) {
        if let Ok(slot) = self.slot_mut(handle) {
            slot.punt.on_probe_aborted();
            let (file_dev, token) = (slot.dev, slot.device_probe);
            self.devices.probe_aborted(file_dev, token);
        }
    }

    /// Punt a file whose device probe went to a later open, it reads as if opened without one.
    fn drop_lapsed_probe(&mut self, handle: Handle) {
        let held = self.slot(handle).map_or((0, 0), |slot| (slot.dev, slot.device_probe));
        if held.1 == 0 || !self.devices.probe_lapsed(held.0, held.1) {
            return;
        }
        if let Ok(slot) = self.slot_mut(handle) {
            slot.device_probe = 0;
            slot.punt = ReadPunt::punted(RANDOM_MISS_THRESHOLD);
        }
    }

    fn abort_pending_read_probe(&mut self, idx: u32, handle: Handle) {
        let is_probe = self.ops[idx as usize].as_ref().is_some_and(|pending| {
            matches!(
                pending.read_try,
                ReadTry::Nowait | ReadTry::PartialPunted | ReadTry::RetryUnsupported
            )
        });
        if is_probe {
            self.abort_read_probe(handle);
        }
    }

    fn record_read_hit(&mut self, handle: Handle) {
        self.punt_stats.nowait_hits += 1;
        if let Ok(slot) = self.slot_mut(handle) {
            let file_dev = slot.dev;
            slot.device_probe = 0;
            slot.punt.on_hit();
            self.devices.on_hit(file_dev);
        }
    }

    fn record_read_miss(&mut self, handle: Handle) {
        if let Ok(slot) = self.slot_mut(handle) {
            let (file_dev, token) = (slot.dev, std::mem::take(&mut slot.device_probe));
            slot.punt.on_miss();
            self.devices.on_miss(file_dev, token);
        }
    }

    fn landed_write(&mut self, idx: u32, c: &Cqe) {
        self.finish_write_step(idx, c.result().map(|count| count as usize));
    }

    fn finish_write_step(&mut self, idx: u32, result: Result<usize, Errno>) {
        let n = match result {
            Ok(0) => return self.finish(idx, IoResult::Err(errno(Errno::NOSPC))),
            Ok(n) => n,
            Err(e) => return self.finish(idx, IoResult::Err(errno(e))),
        };
        let Some(p) = self.ops[idx as usize].as_mut() else {
            return;
        };
        let (from, len) = (p.progress, p.buf.as_ref().map_or(0, |b| b.memory.len()));
        p.progress = (from + n).min(len);
        let (total, kind) = (p.progress, p.kind);
        let Op::Write { handle, offset } = kind else {
            return;
        };
        let hints = match self.slot_mut(handle) {
            Ok(Slot { kind: Kind::File { hygiene }, .. }) => {
                hygiene.on_write(offset + from as u64, n)
            }
            _ => [None, None],
        };
        for hint in hints.into_iter().flatten() {
            self.hint(handle, hint);
        }
        if total == len {
            return self.finish(idx, IoResult::Ok(total));
        }
        self.restart(idx);
    }

    fn landed_connect(&mut self, idx: u32, c: &Cqe, on: Handle, addr: SocketAddr) {
        match c.result() {
            Ok(_) => {
                if let Ok(s) = self.slot_mut(on) {
                    s.kind = Kind::Tcp;
                }
                self.finish(idx, IoResult::Socket { handle: on, addr });
            }
            Err(e) => {
                self.release(on);
                self.finish(idx, IoResult::Err(errno(e)));
            }
        }
    }

    fn landed_accept(&mut self, idx: u32, c: &Cqe) {
        let result = match c.result() {
            Ok(fd) => {
                let fd = sys::adopt(fd as RawFd);
                let peer = c.addr.ok_or_else(|| io::Error::from(ErrorKind::NotConnected));
                self.socket(Kind::Tcp, fd, peer)
            }
            Err(e) => IoResult::Err(errno(e)),
        };
        self.finish(idx, result);
    }

    /// A pipe turned readable or its writer left. Polled first, since a read with no writer yet
    /// says end.
    fn landed_pipe(&mut self, idx: u32, c: &Cqe, on: Handle) {
        if let Err(e) = c.result() {
            return self.finish(idx, IoResult::Err(errno(e)));
        }
        // A close waits for its ops, so the slot is the one the op started on.
        let Some(pipe) = self.slots.get(on.slot() as usize).and_then(|s| s.fd.as_ref()) else {
            return;
        };
        let Some(buf) = self.ops[idx as usize].as_mut().and_then(|p| p.buf.as_mut()) else {
            return;
        };
        match rustix::io::read(pipe.as_fd(), buf.memory.as_mut_full()) {
            Ok(n) => {
                buf.memory.set_len(n);
                self.finish(idx, IoResult::Ok(n));
            }
            Err(Errno::AGAIN | Errno::INTR) => self.restart(idx),
            Err(e) => self.finish(idx, IoResult::Err(errno(e))),
        }
    }

    pub(crate) fn connect(&mut self, s: Submission, addr: SocketAddr) {
        let family = match addr {
            SocketAddr::V4(_) => rustix::net::AddressFamily::INET,
            SocketAddr::V6(_) => rustix::net::AddressFamily::INET6,
        };
        let fd = match stream_socket(family) {
            Ok(fd) => fd,
            Err(e) => return self.complete(s, IoResult::Err(errno(e))),
        };
        let raw = fd.as_raw_fd();
        let on = match self.insert(Kind::Connecting, fd) {
            Ok(on) => on,
            Err(e) => return self.complete(s, IoResult::Err(e)),
        };
        let Some(idx) = self.pend(s, on) else {
            return self.release(on);
        };
        if let Started::Done(result) =
            self.push(idx, queue::Op::Connect { fd: Fd::Raw(raw), to: addr })
        {
            self.release(on);
            self.finish(idx, result);
        } else if self.ops[idx as usize].as_ref().is_some_and(|p| p.state == State::Waiting) {
            self.release(on);
            self.finish(idx, IoResult::Err(IoError::Full));
        }
    }

    // Cold path, socket setup.
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn setup_op(&mut self, s: Submission) {
        let result = match s.kind {
            Op::Bind { addr } => {
                let sock = crate::take_parked(addr).map_or_else(|| UdpSocket::bind(addr), Ok);
                match sock.and_then(|u| u.set_nonblocking(true).map(|()| u)) {
                    Ok(u) => {
                        let local = u.local_addr();
                        self.socket(Kind::Udp, OwnedFd::from(u), local)
                    }
                    Err(e) => IoResult::Err(io_error(&e)),
                }
            }
            Op::Listen { addr } => {
                match TcpListener::bind(addr).and_then(|l| l.set_nonblocking(true).map(|()| l)) {
                    Ok(l) => {
                        let local = l.local_addr();
                        self.socket(Kind::Listener, OwnedFd::from(l), local)
                    }
                    Err(e) => IoResult::Err(io_error(&e)),
                }
            }
            Op::Peer { handle, addr } => match self.slot(handle) {
                Ok(Slot { kind: Kind::Udp, fd: Some(fd), .. }) => {
                    match rustix::net::connect(fd.as_fd(), &addr) {
                        Ok(()) => IoResult::Ok(0),
                        Err(e) => IoResult::Err(errno(e)),
                    }
                }
                Ok(_) => IoResult::Err(IoError::WrongKind),
                Err(e) => IoResult::Err(e),
            },
            _ => IoResult::Err(IoError::Unsupported),
        };
        self.complete(s, result);
    }

    /// Close `handle`. Its ops complete as cancelled first, those on the queue once the kernel lets
    /// go.
    pub(crate) fn close(&mut self, s: Submission, handle: Handle) {
        match self.slot(handle) {
            Err(e) => return self.complete(s, IoResult::Err(e)),
            Ok(slot) if slot.closing != NONE => {
                return self.complete(s, IoResult::Err(IoError::BadHandle));
            }
            Ok(_) => {}
        }
        for i in 0..self.ops.len() as u32 {
            if self.ops[i as usize]
                .as_ref()
                .is_some_and(|p| p.on == handle && !matches!(p.kind, Op::Close { .. }))
            {
                self.cancel_at(i);
            }
        }
        let is_pool_file = self.q.backend() != Backend::Uring
            && self.slot(handle).is_ok_and(|slot| matches!(slot.kind, Kind::File { .. }));
        if !is_pool_file && self.slot(handle).is_ok_and(|slot| slot.flying == 0) {
            self.release(handle);
            return self.complete(s, IoResult::Ok(0));
        }
        let Some(idx) = self.pend(s, Handle::NONE) else {
            return;
        };
        match self.slot_mut(handle) {
            Ok(slot) if slot.flying > 0 => slot.closing = idx,
            _ => self.close_now(handle, idx),
        }
    }

    pub(crate) fn close_now(&mut self, handle: Handle, close: u32) {
        let is_pool_file = self.q.backend() != Backend::Uring
            && self.slot(handle).is_ok_and(|slot| matches!(slot.kind, Kind::File { .. }));
        if is_pool_file && let Some(fd) = self.release_take_fd(handle) {
            if matches!(
                self.submit_pool_op(close, Lane::Any, None, FileWork::Close { fd }),
                Started::Flying
            ) {
                return;
            }
        } else {
            self.release(handle);
        }
        self.finish(close, IoResult::Ok(0));
    }

    pub(crate) fn cancel(&mut self, target: OpId) {
        let found = self.ops.iter().position(|p| {
            p.as_ref().is_some_and(|p| p.op == target && !matches!(p.kind, Op::Close { .. }))
        });
        if let Some(i) = found {
            return self.cancel_at(i as u32);
        }
        if let Some(t) = self.take_timer(target) {
            let c = profluens_core::io::Completion {
                op: t.op,
                user: t.user,
                result: IoResult::Cancelled,
                buf: None,
            };
            return self.done.push((t.element, c));
        }
        if let Some(done) = self.resolver.cancel(target) {
            self.done.push(done);
        }
    }

    /// The queue's cancel, false when it refused the request.
    fn queue_cancel(&mut self, key: Key) -> bool {
        #[cfg(test)]
        if self.faults.refuse_cancels > 0 {
            self.faults.refuse_cancels -= 1;
            return false;
        }
        self.q.cancel(key)
    }

    /// Ask the queue to cancel the op at `idx`, flying or owed a cancel. A refusal (no ring
    /// room, or a completion the queue holds unreaped) leaves it owed, asked again by `pump`.
    pub(crate) fn ask_cancel(&mut self, idx: u32) {
        let (key, was_active_file) = match self.ops[idx as usize].as_ref() {
            Some(pending) if matches!(pending.state, State::Flying | State::CancelOwed) => {
                (pending.key, pending.state == State::Flying && is_file(&pending.kind))
            }
            _ => return,
        };
        let Some(key) = key else { return };
        let asked = self.queue_cancel(key);
        if let Some(pending) = self.ops[idx as usize].as_mut() {
            pending.state = if asked { State::Cancelling } else { State::CancelOwed };
        }
        if was_active_file {
            self.file_active_ops = self.file_active_ops.saturating_sub(1);
        }
        if asked {
            (self.queued, self.urgent) = (true, true);
        } else {
            self.cancels_owed += 1;
        }
    }

    /// Ask again for the cancels the queue refused, once it moved.
    #[cold]
    pub(crate) fn ask_owed(&mut self) {
        self.cancels_owed = 0;
        for i in 0..self.ops.len() as u32 {
            if self.ops[i as usize].as_ref().is_some_and(|p| p.state == State::CancelOwed) {
                self.ask_cancel(i);
            }
        }
    }

    fn cancel_at(&mut self, idx: u32) {
        let Some(p) = self.ops[idx as usize].as_mut() else {
            return;
        };
        let many = matches!(p.kind, Op::RecvMany { .. });
        let is_read = matches!(p.kind, Op::Read { .. });
        let on = p.on;
        if p.pool_flying && p.state == State::Flying {
            if let Some(job) = self.file_pool.cancel(idx) {
                if let Some((block_id, room)) = job.block
                    && let Some(slot) = self.blocks.get_mut(block_id as usize)
                {
                    *slot = Some(room);
                }
                if let Some(pending) = self.ops[idx as usize].as_mut() {
                    match job.work {
                        FileWork::Read { buf, .. } | FileWork::Write { buf, .. } => {
                            pending.buf = Some(buf);
                        }
                        _ => {}
                    }
                }
                let _ = self.grounded(idx);
                if is_read {
                    self.abort_pending_read_probe(idx, on);
                }
                self.finish(idx, IoResult::Cancelled);
                self.closable(on);
            } else if let Some(pending) = self.ops[idx as usize].as_mut() {
                pending.state = State::Cancelling;
                self.file_active_ops = self.file_active_ops.saturating_sub(1);
            }
            return;
        }
        match (p.state, p.key) {
            (State::Flying | State::CancelOwed, Some(_)) => {
                // An explicit cancel ends a drying receive as cancelled, not dry.
                if many {
                    self.undry(on);
                }
                self.ask_cancel(idx);
            }
            (State::Waiting, _) => {
                self.drop_wait(idx);
                if many {
                    self.unarm(idx, on);
                }
                if is_read {
                    self.abort_pending_read_probe(idx, on);
                }
                self.finish(idx, IoResult::Cancelled);
            }
            (State::Lent, _) => self.unlend(idx),
            (State::Cancelling, _) if many => {
                self.undry(on);
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tag {
    File,
    Pipe,
    Stream,
    Udp,
    Listener,
    Other,
}

fn tag(kind: &Kind) -> Tag {
    match kind {
        Kind::File { .. } => Tag::File,
        Kind::Pipe => Tag::Pipe,
        Kind::Tcp => Tag::Stream,
        Kind::Udp => Tag::Udp,
        Kind::Listener => Tag::Listener,
        Kind::Connecting | Kind::Free => Tag::Other,
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn stream_socket(family: rustix::net::AddressFamily) -> Result<OwnedFd, Errno> {
    let flags = rustix::net::SocketFlags::NONBLOCK | rustix::net::SocketFlags::CLOEXEC;
    rustix::net::socket_with(family, rustix::net::SocketType::STREAM, flags, None)
}

/// Darwin takes no socket flags, so they are set after. A fork racing it may inherit the socket.
#[cfg(target_vendor = "apple")]
fn stream_socket(family: rustix::net::AddressFamily) -> Result<OwnedFd, Errno> {
    let fd = rustix::net::socket(family, rustix::net::SocketType::STREAM, None)?;
    rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
    rustix::fs::fcntl_setfl(&fd, rustix::fs::OFlags::NONBLOCK)?;
    Ok(fd)
}
