//! Opens, stats, renames and unlinks as queue entries, so a cold cache stalls a kernel worker
//! and not the group. Names are copied into reused blocks held until the op lands.

use std::ffi::OsStr;
use std::os::fd::{AsFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use profluens_core::io::{Handle, IoError, IoResult, NO_LEN, Op, OpenMode, Submission};
use rustix::io::Errno;
use stein_io::queue::{self, Cqe, Mem, STATX_LEN};
use stein_io::{Backend, CWD, Mode, OFlags};

use crate::file_pool::{FileStat, FileType, FileWork, Lane, path_lane};
use crate::hygiene::Hint;
use crate::ops::Started;
use crate::{Kind, NONE, OsReactor, StreamHygiene, errno, punt, sys};

const SMALL: usize = 1024;
pub(crate) const SMALL_NAME: usize = (SMALL - STATX_LEN) / 2 - 1;
/// The longest name the kernel takes (`PATH_MAX` less its terminator).
const MAX_NAME: usize = 4095;
const LARGE: usize = 2 * (MAX_NAME + 1) + STATX_LEN;
const MAX_BLOCKS: usize = 256;
// `mode_t` is u16 on Darwin and 32-bit Android, the bits are the same.
#[allow(clippy::unnecessary_cast)]
const S_IFMT: u32 = libc::S_IFMT as u32;
#[allow(clippy::unnecessary_cast)]
const S_IFREG: u32 = libc::S_IFREG as u32;
#[allow(clippy::unnecessary_cast)]
const S_IFDIR: u32 = libc::S_IFDIR as u32;
#[allow(clippy::unnecessary_cast)]
const S_IFIFO: u32 = libc::S_IFIFO as u32;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Step {
    First,
    Unlink,
    Create,
    Again,
}

fn layout(size: usize) -> (usize, usize) {
    let half = (size - STATX_LEN) / 2;
    (half, size - STATX_LEN)
}

fn name(block: &mut [u8], at: usize) -> Mem {
    let len = block[at..].iter().position(|b| *b == 0).map_or(0, |n| n + 1);
    sys::block(block, at, len)
}

impl OsReactor {
    pub(crate) fn path_submit(&mut self, s: Submission, names: &[u8]) {
        let (a, b) = match s.kind {
            Op::Open { path, .. } | Op::Stat { path } | Op::Unlink { path } => {
                (path.of(names), &[][..])
            }
            Op::Rename { from, to } => (from.of(names), to.of(names)),
            _ => return self.complete(s, IoResult::Err(IoError::Unsupported)),
        };
        if a.contains(&0) || b.contains(&0) {
            return self.complete(s, IoResult::Err(IoError::Os(Errno::INVAL.raw_os_error())));
        }
        if a.len().max(b.len()) > MAX_NAME {
            return self.complete(s, IoResult::Err(IoError::Os(Errno::NAMETOOLONG.raw_os_error())));
        }
        let Some(block) = self.take_block(a.len().max(b.len()) > SMALL_NAME) else {
            return self.complete(s, IoResult::Err(IoError::Full));
        };
        let Some(room) = self.blocks[block as usize].as_deref_mut() else {
            return self.complete(s, IoResult::Err(IoError::Full));
        };
        let (half, _) = layout(room.len());
        room[..a.len()].copy_from_slice(a);
        room[a.len()] = 0;
        room[half..half + b.len()].copy_from_slice(b);
        room[half + b.len()] = 0;
        let Some(idx) = self.pend(s, Handle::NONE) else {
            return self.free_block(block);
        };
        if let Some(p) = self.ops[idx as usize].as_mut() {
            p.block = block;
        }
        self.wait_at(idx, false);
    }

    // Made once and kept, a small one grown at the limit.
    #[allow(clippy::disallowed_methods)]
    fn take_block(&mut self, large: bool) -> Option<u32> {
        let size = if large { LARGE } else { SMALL };
        if let Some(at) = self
            .free_blocks
            .iter()
            .rposition(|b| self.blocks[*b as usize].as_ref().is_some_and(|room| room.len() == size))
        {
            return Some(self.free_blocks.swap_remove(at));
        }
        if self.blocks.len() < MAX_BLOCKS {
            self.blocks.push(Some(vec![0; size].into_boxed_slice()));
            return Some(self.blocks.len() as u32 - 1);
        }
        // Only the other class is free. A large block holds a short name as it is, a small
        // one is replaced by a large. A free block is no op's, so the kernel holds none.
        let block = self.free_blocks.pop()?;
        if large || self.blocks[block as usize].is_none() {
            self.blocks[block as usize] = Some(vec![0; size].into_boxed_slice());
        }
        Some(block)
    }

    pub(crate) fn free_block(&mut self, block: u32) {
        self.free_blocks.push(block);
    }

    pub(crate) fn start_path(&mut self, idx: u32) -> Started {
        let Some(p) = self.ops[idx as usize].as_ref() else {
            return Started::Wait;
        };
        let (kind, step, block) = (p.kind, p.step, p.block);
        if self.q.backend() != Backend::Uring {
            return self.start_path_pool(idx, kind, block);
        }
        let Some(room) = self.blocks[block as usize].as_deref_mut() else {
            return Started::Done(IoResult::Err(IoError::Os(Errno::INVAL.raw_os_error())));
        };
        let (half, at) = layout(room.len());
        let (first, second) = (name(room, 0), name(room, half));
        let out = sys::block(room, at, STATX_LEN);
        let read = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let create =
            OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let op = match (kind, step) {
            (Op::Open { mode: OpenMode::Create, .. }, Step::First) => {
                queue::Op::Statx { dir: CWD, path: first, out, follow: false }
            }
            (Op::Open { mode: OpenMode::Create, .. }, Step::Unlink) => {
                queue::Op::Unlink { dir: CWD, path: first, rmdir: false }
            }
            (Op::Open { mode: OpenMode::Create, .. }, _) => queue::Op::Open {
                dir: CWD,
                path: first,
                flags: create,
                mode: Mode::from_raw_mode(0o666),
            },
            (Op::Open { .. }, _) => {
                queue::Op::Open { dir: CWD, path: first, flags: read, mode: Mode::empty() }
            }
            (Op::Stat { .. }, _) => queue::Op::Statx { dir: CWD, path: first, out, follow: true },
            (Op::Rename { .. }, _) => {
                queue::Op::Rename { from_dir: CWD, from: first, to_dir: CWD, to: second }
            }
            (Op::Unlink { .. }, _) => queue::Op::Unlink { dir: CWD, path: first, rmdir: false },
            _ => return Started::Done(IoResult::Err(IoError::Unsupported)),
        };
        self.push(idx, op)
    }

    fn start_path_pool(&mut self, idx: u32, kind: Op, block: u32) -> Started {
        let Some(room) = self.blocks[block as usize].take() else {
            return Started::Done(IoResult::Err(IoError::Os(Errno::INVAL.raw_os_error())));
        };
        let (half, _) = layout(room.len());
        let (lane, work) = match kind {
            Op::Open { mode, .. } => (path_lane(&room, None), FileWork::Open { mode }),
            Op::Stat { .. } => (path_lane(&room, None), FileWork::Stat),
            Op::Unlink { .. } => (path_lane(&room, None), FileWork::Unlink),
            Op::Rename { .. } => (path_lane(&room, Some(half)), FileWork::Rename { half }),
            _ => {
                self.blocks[block as usize] = Some(room);
                return Started::Done(IoResult::Err(IoError::Unsupported));
            }
        };
        self.submit_pool_op(idx, lane, Some((block, room)), work)
    }

    pub(crate) fn landed_path(&mut self, idx: u32, c: &Cqe) {
        let Some(p) = self.ops[idx as usize].as_ref() else {
            return;
        };
        let (kind, step) = (p.kind, p.step);
        match (kind, step) {
            (Op::Open { mode: OpenMode::Create, .. }, _) => self.step_create(idx, c, step),
            (Op::Open { mode, .. }, _) => match c.result() {
                Ok(fd) => self.opened(idx, sys::adopt(fd as RawFd), mode),
                Err(e) => self.finish(idx, IoResult::Err(errno(e))),
            },
            (Op::Stat { .. }, _) => {
                let result = match (c.result(), self.statx(idx)) {
                    (Ok(_), Some((_, len))) => {
                        IoResult::File { handle: Handle::NONE, len, in_order: false }
                    }
                    (Ok(_), None) => IoResult::Err(IoError::Os(Errno::IO.raw_os_error())),
                    (Err(e), _) => IoResult::Err(errno(e)),
                };
                self.finish(idx, result);
            }
            _ => self.finish(idx, crate::ops::moved(c)),
        }
    }

    /// A file served on the descriptor the submission owns, which the reactor closes.
    pub(crate) fn adopt(&mut self, mut s: Submission, mode: OpenMode) {
        if mode == OpenMode::Create {
            return self.complete(s, IoResult::Err(IoError::Unsupported));
        }
        let Some(dup_fd) = s.fd.take() else {
            return self.complete(s, IoResult::Err(errno(Errno::BADF)));
        };
        if self.q.backend() != Backend::Uring {
            let Some(idx) = self.pend(s, Handle::NONE) else {
                return;
            };
            match self.submit_pool_op(idx, Lane::Any, None, FileWork::Adopt { fd: dup_fd, mode }) {
                Started::Flying => {}
                Started::Wait => self.finish(idx, IoResult::Err(IoError::Full)),
                Started::Done(result) => self.finish(idx, result),
            }
            return;
        }
        let result = self.file_of(dup_fd, mode);
        self.complete(s, result);
    }

    fn opened(&mut self, idx: u32, fd: OwnedFd, mode: OpenMode) {
        let result = self.file_of(fd, mode);
        self.finish(idx, result);
    }

    /// Completes a readiness-pool open without running any syscalls on the reactor thread.
    pub(crate) fn opened_pool(
        &mut self,
        idx: u32,
        fd: OwnedFd,
        mode: OpenMode,
        stat: Option<FileStat>,
    ) {
        if mode == OpenMode::Create {
            let mut hygiene = StreamHygiene::with_window(self.hygiene_window);
            hygiene.disable_read();
            let result = match self.insert(Kind::File { hygiene }, fd) {
                Ok(handle) => IoResult::File { handle, len: 0, in_order: false },
                Err(err) => IoResult::Err(err),
            };
            return self.finish(idx, result);
        }
        let Some(stat) = stat else {
            return self.finish(idx, IoResult::Err(IoError::Os(Errno::IO.raw_os_error())));
        };
        let pipe = stat.file_type == FileType::Pipe;
        let kind = if pipe {
            Kind::Pipe
        } else {
            let mut hygiene = StreamHygiene::with_window(self.hygiene_window);
            if mode != OpenMode::ReadOnce {
                hygiene.disable_read();
            }
            Kind::File { hygiene }
        };
        let result = match self.insert(kind, fd) {
            Ok(handle) if pipe => IoResult::File { handle, len: NO_LEN, in_order: false },
            Ok(handle) => {
                if let Ok(slot) = self.slot_mut(handle) {
                    slot.ordered = false;
                    slot.dev = stat.dev;
                    slot.punt = punt::ReadPunt::Always;
                    slot.device_probe = 0;
                    slot.last_read_end = 0;
                }
                IoResult::File { handle, len: stat.len, in_order: false }
            }
            Err(err) => IoResult::Err(err),
        };
        self.finish(idx, result);
    }

    fn file_of(&mut self, fd: OwnedFd, mode: OpenMode) -> IoResult {
        let st = match rustix::fs::fstat(&fd) {
            Ok(st) => st,
            Err(e) => return IoResult::Err(errno(e)),
        };
        let len = st.st_size as u64;
        #[allow(clippy::unnecessary_cast)]
        let file_bits = (st.st_mode as u32) & S_IFMT;
        let kind = match file_bits {
            S_IFDIR => return IoResult::Err(IoError::NotAFile),
            S_IFIFO => Kind::Pipe,
            _ => {
                let mut hygiene = StreamHygiene::with_window(self.hygiene_window);
                // Only a read-once file drops pages behind the read, a rerun would otherwise go to
                // disk.
                if mode != OpenMode::ReadOnce {
                    hygiene.disable_read();
                }
                Kind::File { hygiene }
            }
        };
        let pipe = matches!(kind, Kind::Pipe);
        let file_dev = dev(&st);
        let (ordered, read_punt, device_probe) =
            if !pipe && self.q.backend() == stein_io::Backend::Uring {
                let storage = self.devices.classify(fd.as_fd(), file_dev);
                let in_order = self.reads.resolve_in_order(storage.slow);
                let random = mode == OpenMode::Random;
                let (read_punt, device_probe) = self.devices.initial_punt(
                    file_dev,
                    storage.tries_inline(random),
                    random,
                    self.punting,
                );
                (in_order, read_punt, device_probe)
            } else {
                (false, punt::ReadPunt::Always, 0)
            };
        match self.insert(kind, fd) {
            Ok(handle) if pipe => IoResult::File { handle, len: NO_LEN, in_order: false },
            Ok(handle) => {
                if let Ok(slot) = self.slot_mut(handle) {
                    slot.ordered = ordered;
                    slot.dev = file_dev;
                    slot.punt = read_punt;
                    slot.device_probe = device_probe;
                    slot.last_read_end = 0;
                }
                let hint = if mode == OpenMode::Random { Hint::Random } else { Hint::Sequential };
                self.hint(handle, hint);
                IoResult::File { handle, len, in_order: ordered }
            }
            Err(e) => {
                if device_probe != 0 {
                    self.devices.release_probe(file_dev, device_probe);
                }
                IoResult::Err(e)
            }
        }
    }

    /// A create unlinks a regular file instead of truncating. Truncating a large file frees extents
    /// through the journal and stalls the first writes (ext4 over LUKS, 1.5 to 3 s). A symlink is
    /// kept.
    fn step_create(&mut self, idx: u32, c: &Cqe, step: Step) {
        match step {
            Step::First => {
                let regular = c.result().is_ok()
                    && self.statx(idx).is_some_and(|st| st.0 & S_IFMT == S_IFREG);
                self.next_step(idx, if regular { Step::Unlink } else { Step::Create });
            }
            // An unlink that failed leaves the open to truncate.
            Step::Unlink => self.next_step(idx, Step::Create),
            Step::Create if c.result() == Err(Errno::NOENT) && self.make_parent(idx) => {
                self.next_step(idx, Step::Again);
            }
            _ => match c.result() {
                Ok(fd) => {
                    let mut hygiene = StreamHygiene::with_window(self.hygiene_window);
                    hygiene.disable_read();
                    let result = match self.insert(Kind::File { hygiene }, sys::adopt(fd as RawFd))
                    {
                        Ok(handle) => {
                            self.hint(handle, Hint::Sequential);
                            IoResult::File { handle, len: 0, in_order: false }
                        }
                        Err(e) => IoResult::Err(e),
                    };
                    self.finish(idx, result);
                }
                Err(e) => self.finish(idx, IoResult::Err(errno(e))),
            },
        }
    }

    // The reactor makes a create's parent directories.
    #[allow(clippy::disallowed_methods)]
    fn make_parent(&mut self, idx: u32) -> bool {
        let Some(block) = self.ops[idx as usize].as_ref().map(|p| p.block) else {
            return false;
        };
        let Some(room) = self.blocks[block as usize].as_deref() else {
            return false;
        };
        let len = room.iter().position(|b| *b == 0).unwrap_or(0);
        let path = Path::new(OsStr::from_bytes(&room[..len]));
        path.parent()
            .is_some_and(|dir| !dir.as_os_str().is_empty() && std::fs::create_dir_all(dir).is_ok())
    }

    fn next_step(&mut self, idx: u32, step: Step) {
        if let Some(p) = self.ops[idx as usize].as_mut() {
            p.step = step;
        }
        self.restart(idx);
    }

    fn statx(&self, idx: u32) -> Option<(u32, u64)> {
        let block = self.ops[idx as usize].as_ref()?.block;
        let room = self.blocks.get(block as usize)?.as_deref()?;
        let st = queue::statx_of(&room[layout(room.len()).1..])?;
        Some((u32::from(st.stx_mode), st.stx_size))
    }

    pub(crate) fn path_cancelled(&mut self, idx: u32, c: &Cqe) {
        let Some(p) = self.ops[idx as usize].as_ref() else {
            return;
        };
        let opens = match (p.kind, p.step) {
            (Op::Open { mode: OpenMode::Create, .. }, step) => {
                matches!(step, Step::Create | Step::Again)
            }
            (Op::Open { .. }, step) => step == Step::First,
            _ => false,
        };
        if opens && c.res >= 0 {
            drop(sys::adopt(c.res as RawFd));
        }
    }

    pub(crate) fn path_done(&mut self, block: u32) {
        if block != NONE {
            self.free_block(block);
        }
    }
}

/// The device number, an `i32` on Darwin.
#[allow(clippy::unnecessary_cast)]
fn dev(st: &rustix::fs::Stat) -> u64 {
    st.st_dev as u64
}
