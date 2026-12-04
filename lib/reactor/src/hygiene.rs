//! Page cache hygiene for files streamed once (`posix_fadvise`, `sync_file_range`). Without it a
//! 1.6 GB remux under a 3 GiB cgroup froze about 5 s while reclaim drained dirty pages.
//!
//! Off Linux the advice keeps Linux's numbers, which stein-io's kqueue backend and
//! [`crate::fadvise`] map to the closest Darwin call.

#[cfg(target_os = "linux")]
pub const POSIX_FADV_SEQUENTIAL: i32 = libc::POSIX_FADV_SEQUENTIAL;
/// No readahead, a read brings in its own pages only.
#[cfg(target_os = "linux")]
pub const POSIX_FADV_RANDOM: i32 = libc::POSIX_FADV_RANDOM;
/// Free the cached pages of a range. Dirty pages stay, so writes kick writeback a window ahead.
#[cfg(target_os = "linux")]
pub const POSIX_FADV_DONTNEED: i32 = libc::POSIX_FADV_DONTNEED;
#[cfg(target_os = "linux")]
pub const SYNC_FILE_RANGE_WRITE: u32 = libc::SYNC_FILE_RANGE_WRITE;

#[cfg(not(target_os = "linux"))]
pub const POSIX_FADV_SEQUENTIAL: i32 = 2;
/// No readahead, a read brings in its own pages only.
#[cfg(not(target_os = "linux"))]
pub const POSIX_FADV_RANDOM: i32 = 1;
/// Does nothing on Darwin.
#[cfg(not(target_os = "linux"))]
pub const POSIX_FADV_DONTNEED: i32 = 4;
/// A whole file `fsync(2)` on Darwin.
#[cfg(not(target_os = "linux"))]
pub const SYNC_FILE_RANGE_WRITE: u32 = 2;

/// Forward progress between hints, far above any readahead window so dropping never races it.
pub const HYGIENE_WINDOW: u64 = 64 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hint {
    Sequential,
    Random,
    Drop { at: u64, len: u64 },
    Sync { at: u64, len: u64 },
}

/// Ranges a side parks above a gap, at most one per op in flight, so it covers the deepest
/// credit count.
const REORDER: usize = 64;

/// Hygiene of one file, fed completed op ranges. Ops in flight complete in any order, so a side
/// hints only over its contiguous completed run and parks what lands above a gap. An op over
/// completed bytes, below hinted bytes, or past a gap wider than a window turns that side off for
/// good, so random access never thrashes.
pub struct StreamHygiene {
    window: u64,
    read: Side,
    write: Side,
}

#[derive(Default)]
struct Side {
    off: bool,
    started: bool,
    hinted: bool,
    /// The contiguous completed run. Hints never pass its end.
    start: u64,
    end: u64,
    synced: u64,
    dropped: u64,
    /// Completed ranges above the run, by start descending so the lowest pops.
    parked: Vec<(u64, u64)>,
}

impl Side {
    fn advance(&mut self, offset: u64, len: usize, window: u64) -> bool {
        if self.off || len == 0 {
            return false;
        }
        let stop = offset.saturating_add(len as u64);
        if !self.started {
            (self.started, self.start, self.end) = (true, offset, stop);
            (self.dropped, self.synced) = (offset, offset);
            return true;
        }
        let lowest = self.parked.last().map_or(u64::MAX, |&(at, _)| at);
        let fits = if offset == self.end && stop <= lowest {
            self.end = stop;
            true
        } else if offset >= self.end {
            self.park(offset, stop)
        } else {
            // Below the run only an op that completed late before any hint fits.
            stop <= self.start && !self.hinted && self.lower(offset, stop)
        };
        while let Some(&(at, to)) = self.parked.last()
            && at == self.end
        {
            self.end = to;
            self.parked.pop();
        }
        let gap = self.parked.first().map_or(0, |&(_, top)| top - self.end);
        if !fits || gap > window {
            self.off = true;
            self.parked.clear();
            return false;
        }
        true
    }

    /// Parks `offset..stop` above the run end, merged with its neighbours. False when it overlaps
    /// completed bytes or the park is full.
    fn park(&mut self, offset: u64, stop: u64) -> bool {
        let at = self.parked.partition_point(|&(start, _)| start > offset);
        let above = at.checked_sub(1).and_then(|idx| self.parked.get(idx).copied());
        let below = self.parked.get(at).copied();
        if above.is_some_and(|(start, _)| stop > start)
            || below.is_some_and(|(_, end)| end > offset)
        {
            return false;
        }
        let joins_above = above.is_some_and(|(start, _)| start == stop);
        let joins_below = below.is_some_and(|(_, end)| end == offset);
        match (joins_below, joins_above) {
            (true, true) => {
                self.parked[at].1 = self.parked[at - 1].1;
                self.parked.remove(at - 1);
            }
            (true, false) => self.parked[at].1 = stop,
            (false, true) => self.parked[at - 1].0 = offset,
            (false, false) => return self.insert(at, (offset, stop)),
        }
        true
    }

    /// Takes `offset..stop` below the run as the new run, parking the old one above a gap.
    fn lower(&mut self, offset: u64, stop: u64) -> bool {
        if stop < self.start && !self.insert(self.parked.len(), (self.start, self.end)) {
            return false;
        }
        if stop < self.start {
            self.end = stop;
        }
        (self.start, self.dropped, self.synced) = (offset, offset, offset);
        true
    }

    fn insert(&mut self, at: usize, range: (u64, u64)) -> bool {
        if self.parked.len() >= REORDER {
            return false;
        }
        // Once per side, at its first reordered op.
        if self.parked.capacity() == 0 {
            self.parked.reserve_exact(REORDER);
        }
        self.parked.insert(at, range);
        true
    }
}

impl StreamHygiene {
    pub fn new() -> Self {
        Self::with_window(HYGIENE_WINDOW)
    }

    pub fn with_window(window: u64) -> Self {
        Self { window: window.max(1), read: Side::default(), write: Side::default() }
    }

    pub fn set_window(&mut self, window: u64) {
        self.window = window.max(1);
    }

    pub fn disable_read(&mut self) {
        self.read.off = true;
    }

    pub fn disable_write(&mut self) {
        self.write.off = true;
    }

    pub fn on_read(&mut self, offset: u64, len: usize) -> Option<Hint> {
        let r = &mut self.read;
        if !r.advance(offset, len, self.window) || r.end - r.dropped < self.window {
            return None;
        }
        let hint = Hint::Drop { at: r.dropped, len: r.end - r.dropped };
        (r.dropped, r.hinted) = (r.end, true);
        Some(hint)
    }

    pub fn on_write(&mut self, offset: u64, len: usize) -> [Option<Hint>; 2] {
        let w = &mut self.write;
        if !w.advance(offset, len, self.window) || w.end - w.synced < self.window {
            return [None, None];
        }
        let sync = Hint::Sync { at: w.synced, len: w.end - w.synced };
        // Never drop pages that were just dirtied, the kernel leaves them.
        let mut drop = None;
        if w.synced > w.dropped {
            drop = Some(Hint::Drop { at: w.dropped, len: w.synced - w.dropped });
            w.dropped = w.synced;
        }
        (w.synced, w.hinted) = (w.end, true);
        [Some(sync), drop]
    }
}

impl Default for StreamHygiene {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
// The replay keeps its own op lists.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::{Hint, StreamHygiene};

    const OP: u64 = 64 << 10;
    const OPS: usize = 256;
    const WINDOW: u64 = 1 << 20;

    fn covers_outstanding(at: u64, len: u64, outstanding: &[bool]) -> bool {
        outstanding.iter().enumerate().any(|(op, &flying)| {
            let start = op as u64 * OP;
            flying && start < at + len && at < start + OP
        })
    }

    /// Feeds a sequential stream of `OPS` ops with `pick` choosing which in-flight op completes.
    /// Like filesrc, an op is submitted only within `depth` of the oldest in flight. Asserts no
    /// hint covers an op still in flight. Returns the bytes dropped and synced.
    fn replay(
        writes: bool,
        depth: usize,
        mut pick: impl FnMut(usize) -> usize,
    ) -> (StreamHygiene, u64, u64) {
        let mut hygiene = StreamHygiene::with_window(WINDOW);
        let mut outstanding = vec![false; OPS];
        let mut flying: Vec<usize> = Vec::new();
        let (mut submitted, mut dropped, mut synced) = (0usize, 0u64, 0u64);
        while submitted < OPS || !flying.is_empty() {
            while submitted < OPS
                && submitted < flying.iter().min().map_or(submitted, |&o| o) + depth
            {
                outstanding[submitted] = true;
                flying.push(submitted);
                submitted += 1;
            }
            let op = flying.remove(pick(flying.len()) % flying.len());
            outstanding[op] = false;
            let hints = match writes {
                true => hygiene.on_write(op as u64 * OP, OP as usize),
                false => [hygiene.on_read(op as u64 * OP, OP as usize), None],
            };
            for hint in hints.into_iter().flatten() {
                let (at, len) = match hint {
                    Hint::Drop { at, len } => (at, len),
                    Hint::Sync { at, len } => (at, len),
                    other => panic!("unexpected hint {other:?}"),
                };
                assert!(
                    !covers_outstanding(at, len, &outstanding),
                    "{hint:?} over an op in flight"
                );
                match hint {
                    Hint::Drop { .. } => {
                        assert_eq!(at, dropped, "drops are contiguous");
                        dropped += len;
                    }
                    _ => {
                        assert_eq!(at, synced, "syncs are contiguous");
                        synced += len;
                    }
                }
            }
        }
        (hygiene, dropped, synced)
    }

    fn lcg(state: &mut u64) -> usize {
        *state =
            state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        (*state >> 33) as usize
    }

    #[test]
    fn sequential_reads_completing_out_of_order_keep_dropping_behind() {
        let total = OPS as u64 * OP;
        // Every other pair swapped, the first two included.
        let mut turn = 0usize;
        let (hygiene, dropped, _) = replay(false, 2, |flying| {
            turn += 1;
            if flying == 2 && turn % 2 == 1 { 1 } else { 0 }
        });
        assert!(!hygiene.read.off, "swapped completions turned read hygiene off");
        assert!(dropped + WINDOW > total, "dropped {dropped} of {total}");

        let mut seed = 7u64;
        let (hygiene, dropped, _) = replay(false, 8, |_| lcg(&mut seed));
        assert!(!hygiene.read.off, "reordered completions turned read hygiene off");
        assert!(dropped + WINDOW > total, "dropped {dropped} of {total}");
    }

    #[test]
    fn sequential_writes_completing_out_of_order_keep_syncing_behind() {
        let total = OPS as u64 * OP;
        let mut turn = 0usize;
        let (hygiene, dropped, synced) = replay(true, 2, |flying| {
            turn += 1;
            if flying == 2 && turn % 3 == 1 { 1 } else { 0 }
        });
        assert!(!hygiene.write.off, "swapped completions turned write hygiene off");
        assert!(synced + WINDOW > total, "synced {synced} of {total}");
        assert!(dropped + 2 * WINDOW > total, "dropped {dropped} of {total}");

        let mut seed = 11u64;
        let (hygiene, _, synced) = replay(true, 16, |_| lcg(&mut seed));
        assert!(!hygiene.write.off, "reordered completions turned write hygiene off");
        assert!(synced + WINDOW > total, "synced {synced} of {total}");
    }

    #[test]
    fn random_reads_turn_hygiene_off_without_hinting() {
        let mut seed = 3u64;
        let mut hygiene = StreamHygiene::with_window(WINDOW);
        let mut fed = 0;
        while !hygiene.read.off {
            let offset = (lcg(&mut seed) as u64 % (1 << 16)) * OP;
            assert_eq!(hygiene.on_read(offset, OP as usize), None, "random read hinted");
            fed += 1;
            assert!(fed <= 3, "random reads still on after {fed} ops");
        }

        // A demuxer reading a head, then its index near the end, then back to the middle.
        let mut hygiene = StreamHygiene::with_window(WINDOW);
        for offset in [0, 1 << 30, 1 << 29] {
            assert_eq!(hygiene.on_read(offset, OP as usize), None);
        }
        assert!(hygiene.read.off, "a seeking reader kept read hygiene on");

        // Reads skipping every other op never form a run to drop, and stop within a window.
        let mut hygiene = StreamHygiene::with_window(WINDOW);
        let mut fed = 0;
        while !hygiene.read.off {
            assert_eq!(hygiene.on_read(fed * 2 * OP, OP as usize), None, "a skipping read hinted");
            fed += 1;
            assert!(fed * 2 * OP <= 2 * WINDOW, "skipping reads still on after {fed} ops");
        }
    }

    #[test]
    fn an_op_over_completed_bytes_turns_hygiene_off() {
        let mut hygiene = StreamHygiene::with_window(WINDOW);
        assert_eq!(hygiene.on_read(0, OP as usize), None);
        assert_eq!(hygiene.on_read(2 * OP, OP as usize), None);
        assert_eq!(hygiene.on_read(2 * OP + 1, OP as usize), None);
        assert!(hygiene.read.off, "a read over a parked range kept hygiene on");

        let mut hygiene = StreamHygiene::with_window(OP);
        assert!(hygiene.on_write(OP, OP as usize)[0].is_some());
        assert_eq!(hygiene.on_write(0, OP as usize), [None, None], "a write below synced bytes");
        assert!(hygiene.write.off);
    }

    #[test]
    fn a_partial_write_step_leaves_a_gap_the_rest_fills() {
        let mut hygiene = StreamHygiene::with_window(4 * OP);
        assert_eq!(hygiene.on_write(0, OP as usize / 2), [None, None]);
        assert_eq!(hygiene.on_write(OP, 3 * OP as usize), [None, None], "synced over a gap");
        let sync = Hint::Sync { at: 0, len: 4 * OP };
        assert_eq!(hygiene.on_write(OP / 2, OP as usize / 2), [Some(sync), None]);
        assert!(!hygiene.write.off);
    }
}
