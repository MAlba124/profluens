//! The samples a pulled `mp4demux` asked for, in file order. A sample and the small neighbours
//! behind it are one range read, served in any order and paired by tag. A source that reads in
//! order takes each range one turn through the reactor, so there the ranges are few and long.

use std::collections::VecDeque;

use profluens_core::memory::Memory;
use profluens_core::pull::RangeError;

use crate::mp4::reader::{Sample, SampleId};

/// The largest sample that shares a range. A larger one is read alone
/// and reframed where it lies.
pub(crate) const SMALL: u32 = 64 << 10;
/// The most a range of several samples reads.
pub(crate) const RUN: u32 = 256 << 10;
/// A source that reads in order is asked ranges of at most one part in this many of what was
/// asked since the restart, unless a remux puts its samples out as views. The reads behind a seek
/// stay the size of its samples, so the next seek waits for no more than it did, and a long read
/// comes to [`RUN`] within 16 MiB. With a part in 8 a USB disk read three times the bytes behind
/// a seek, and a seek 150 ms after it took 16 ms against 14.
const RAMP: u64 = 64;
/// The most bytes between two samples of a range a source reads in order, a track that is off
/// stored there. Reading them costs less than a read of its own.
pub(crate) const GAP: u32 = 64 << 10;
/// The most bytes asked of a source that reads at once. More of them, 8 MiB before, fell out of the
/// last level cache between their read and their walk, and cost up to twice the CPU time.
pub(crate) const AHEAD: u64 = 2 << 20;
/// A sample from this size leaves the range it shares as a view, a smaller one as a copy. A view
/// keeps its whole range until the consumer lets go of it, so the pool's bytes must cover what a
/// consumer holds in ranges and not in samples.
pub(crate) const VIEW_MIN: usize = 16 << 10;
/// The most samples planned at once. One of few or no bytes charges its range next to nothing,
/// so the bytes held do not bound their count.
pub(crate) const PLANNED: usize = 16 << 10;

pub(crate) enum State {
    Waiting,
    /// `true` when the buffer is the sample's own and may be reframed in place.
    Ready(Memory, bool),
    Empty,
    /// Past the end of the file or what an exact buffer holds, its track's next sample is marked
    /// a discontinuity.
    Dropped,
}

/// Whether the file holds the last octet of a sample past the pool's sized budget, which is read
/// ahead of a buffer that large. A table may state any size.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum End {
    /// To be asked by [`Plan::probe`].
    Unknown,
    Held,
    Past,
}

#[derive(Clone, Copy)]
struct Probe {
    end: u64,
    tag: u64,
    /// None while its read is out.
    held: Option<bool>,
}

pub(crate) struct Planned {
    pub(crate) index: SampleId,
    pub(crate) sample: Sample,
    pub(crate) tag: u64,
    pub(crate) at: u32,
    /// The pool charge of its range when it is the last sample of it, else zero.
    pub(crate) last_of: u32,
    pub(crate) state: State,
}

#[derive(Default)]
pub(crate) struct Plan {
    pub(crate) items: VecDeque<Planned>,
    pub(crate) next_tag: u64,
    pub(crate) held: u64,
    pub(crate) ranges: u32,
    pub(crate) asked_all: bool,
    pub(crate) warned: bool,
    /// The pool charge of the ranges asked since the last reset.
    asked: u64,
    /// The last end probed.
    probed: Option<Probe>,
}

impl Plan {
    /// Forgets the plan, the samples it held given back in the order planned.
    pub(crate) fn reset(&mut self) -> impl Iterator<Item = SampleId> + '_ {
        (self.held, self.ranges, self.asked_all, self.asked) = (0, 0, false, 0);
        self.probed = self.probed.filter(|probed| probed.held.is_some());
        self.items.drain(..).map(|planned| planned.index)
    }

    /// Whether [`PLANNED`] samples are planned.
    pub(crate) fn full(&self) -> bool {
        self.items.len() >= PLANNED
    }

    /// The most a range read in order reads now, see [`RAMP`].
    pub(crate) fn run(&self) -> u32 {
        (self.asked / RAMP).min(u64::from(RUN)) as u32
    }

    /// Plans `first` and the samples behind it that share its range, each `small`, no more than
    /// `gap` past the one before and the range within `room`, while the plan is not [`full`].
    /// `next` gives each, told where the range ends, with whether the bytes up to it are clear
    /// to read, holding no sample read on its own. Gives the range's length and the sample taken
    /// from `next` that did not join, for the walk to go back to.
    ///
    /// [`full`]: Self::full
    pub(crate) fn join(
        &mut self,
        (index, first): (SampleId, Sample),
        (room, gap): (u32, u32),
        small: impl Fn(&Sample) -> bool,
        mut next: impl FnMut(u64) -> Option<((SampleId, Sample), bool)>,
    ) -> (u32, Option<SampleId>) {
        self.push(index, first, 0);
        let room = u64::from(room);
        let mut len = first.size();
        if !small(&first) {
            return (len, None);
        }
        while !self.full()
            && let Some(((i, s), clear)) = next(first.offset() + u64::from(len))
        {
            let past = s.offset().checked_sub(first.offset() + u64::from(len));
            let at = match past {
                Some(past) if past <= u64::from(gap) && small(&s) && clear => u64::from(len) + past,
                _ => return (len, Some(i)),
            };
            if at + u64::from(s.size()) > room {
                return (len, Some(i));
            }
            self.push(i, s, at as u32);
            len = at as u32 + s.size();
        }
        (len, None)
    }

    pub(crate) fn push(&mut self, index: SampleId, sample: Sample, at: u32) {
        let state = if sample.size() == 0 { State::Empty } else { State::Waiting };
        self.items.push_back(Planned { index, sample, tag: self.next_tag, at, last_of: 0, state });
    }

    pub(crate) fn asked(&mut self, charge: u32) {
        let last = self.items.back_mut().filter(|p| p.tag == self.next_tag && charge > 0);
        if let Some(last) = last {
            last.last_of = charge;
            (self.held, self.ranges) = (self.held + charge as u64, self.ranges + 1);
            self.asked += u64::from(charge);
        }
        self.next_tag += 1;
    }

    /// Forgets the range not asked, its samples given back in the order planned.
    pub(crate) fn unplan(&mut self) -> impl Iterator<Item = SampleId> + '_ {
        let from = self.items.partition_point(|planned| planned.tag < self.next_tag);
        self.items.drain(from..).map(|planned| planned.index)
    }

    /// What is known of the octet before `end`.
    pub(crate) fn end(&self, end: u64) -> End {
        match self.probed {
            Some(Probe { end: at, held: Some(true), .. }) if end <= at => End::Held,
            Some(Probe { end: at, held: Some(false), .. }) if end >= at => End::Past,
            _ => End::Unknown,
        }
    }

    /// Whether a probe is out.
    pub(crate) fn probing(&self) -> bool {
        self.probed.is_some_and(|probed| probed.held.is_none())
    }

    /// The octet before `end` is asked as the next tag.
    pub(crate) fn probe(&mut self, end: u64) {
        self.probed = Some(Probe { end, tag: self.next_tag, held: None });
        self.next_tag += 1;
    }

    /// The range not asked is refused, its samples dropped.
    pub(crate) fn drop_range(&mut self) {
        for p in self.items.iter_mut().rev().take_while(|p| p.tag == self.next_tag) {
            p.state = State::Dropped;
        }
        self.next_tag += 1;
    }

    pub(crate) fn served(&mut self, tag: u64, buf: Memory) -> Result<(), RangeError> {
        if let Some(probed) = self.probed.as_mut().filter(|probed| probed.tag == tag) {
            probed.held = Some(!buf.is_empty());
            return Ok(());
        }
        let from = self.items.partition_point(|p| p.tag < tag);
        let count = self.items.range(from..).take_while(|p| p.tag == tag).count();
        let Some(last) = count.checked_sub(1).map(|k| &self.items[from + k]) else {
            return Ok(());
        };
        let (want, got) = (last.at + last.sample.size(), buf.len() as u32);
        let offset = self.items[from].sample.offset();
        if count == 1 && got == want {
            self.items[from].state = State::Ready(buf, true);
            return Ok(());
        }
        for p in self.items.range_mut(from..from + count).filter(|p| p.sample.size() > 0) {
            let end = p.at as usize + p.sample.size() as usize;
            p.state = match buf.slice(p.at as usize, p.sample.size() as usize) {
                Some(view) if end <= got as usize => State::Ready(view, false),
                _ => State::Dropped,
            };
        }
        if got < want {
            return Err(RangeError::Short { offset, want, got });
        }
        Ok(())
    }

    /// Whether the first sample planned waits for no range.
    pub(crate) fn front_ready(&self) -> bool {
        self.items.front().is_some_and(|p| !matches!(p.state, State::Waiting))
    }

    pub(crate) fn pop_ready(&mut self) -> Option<Planned> {
        if !self.front_ready() {
            return None;
        }
        let p = self.items.pop_front()?;
        if p.last_of > 0 {
            (self.held, self.ranges) = (self.held - p.last_of as u64, self.ranges - 1);
        }
        Some(p)
    }
}

#[cfg(test)]
// Test fixtures allocate freely.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use profluens_core::memory::Pool;

    fn id(n: u32) -> SampleId {
        SampleId::new(0, 0, n)
    }

    fn sample(offset: u64, size: u32) -> Sample {
        Sample::new(0, offset, size, 0, 0, true).expect("a sample")
    }

    fn filled(pool: &Pool, bytes: &[u8]) -> Memory {
        let mut m = pool.acquire_exact(bytes.len().max(1)).expect("exact");
        m.as_mut_full()[..bytes.len()].copy_from_slice(bytes);
        m.set_len(bytes.len());
        m
    }

    fn data(p: &Planned) -> Vec<u8> {
        match &p.state {
            State::Ready(m, _) => m.data().to_vec(),
            _ => Vec::new(),
        }
    }

    #[test]
    fn a_run_of_small_samples_is_sliced_and_waits_for_the_ranges_before_it() {
        let pool = Pool::new(4096);
        let mut plan = Plan::default();
        plan.push(id(0), sample(100, 3), 0);
        plan.asked(3);
        plan.push(id(1), sample(103, 2), 0);
        plan.push(id(2), sample(105, 0), 2);
        plan.push(id(3), sample(105, 4), 2);
        plan.asked(6);
        assert_eq!((plan.held, plan.ranges), (9, 2));
        plan.served(1, filled(&pool, b"abcdef")).expect("whole");
        assert!(plan.pop_ready().is_none(), "the range before is not in");
        plan.served(0, filled(&pool, b"xyz")).expect("whole");
        let out: Vec<_> = std::iter::from_fn(|| plan.pop_ready()).collect();
        assert_eq!(
            out.iter().map(data).collect::<Vec<_>>(),
            [b"xyz".to_vec(), b"ab".to_vec(), Vec::new(), b"cdef".to_vec()]
        );
        assert!(
            matches!(out[0].state, State::Ready(_, true)),
            "a sample of its own range may be reframed in place"
        );
        assert!(matches!(out[1].state, State::Ready(_, false)));
        assert!(matches!(out[2].state, State::Empty));
        assert_eq!((plan.held, plan.ranges), (0, 0));
    }

    /// The range `plan` joins from the head of `walk`, its length and how much of the walk is left.
    fn joined(plan: &mut Plan, walk: &[(u64, u32)], small: u32, room: u32) -> (u32, usize) {
        let mut all =
            walk.iter().enumerate().map(|(n, &(at, size))| (id(n as u32), sample(at, size)));
        let (first, before) = (all.next().expect("a first sample"), plan.items.len());
        let mut next = |_| all.next().map(|taken| (taken, true));
        let (len, past) = plan.join(first, (room, GAP), |sample| sample.size() <= small, &mut next);
        let left = walk.len() - (plan.items.len() - before);
        assert_eq!(past.is_some(), left > 0 && walk[0].1 <= small, "one not joined is given back");
        (len, left)
    }

    #[test]
    fn samples_of_any_track_join_over_short_gaps_up_to_the_room() {
        let pool = Pool::new(1 << 16);
        let k = 1 << 10;
        let mut plan = Plan::default();
        // a gap behind the second, then one past the most read through
        let walk = [(100, 30 * k), (100 + 30 * u64::from(k), 500), (100 + 32 * u64::from(k), k)];
        let far =
            [walk.to_vec(), vec![(100 + 33 * u64::from(k) + u64::from(GAP) + 1, 10)]].concat();
        assert_eq!(joined(&mut plan, &far, SMALL, RUN), (33 * k, 1), "the far one starts its own");
        plan.asked(33 * k);
        let bytes: Vec<u8> = (0..33 * k).map(|n| (n % 251) as u8).collect();
        plan.served(0, filled(&pool, &bytes)).expect("whole");
        for (at, size) in [(0, 30 * k), (30 * k, 500), (32 * k, k)] {
            let p = plan.pop_ready().expect("ready");
            assert_eq!(data(&p), bytes[at as usize..(at + size) as usize], "the sample at {at}");
        }

        let mut plan = Plan::default();
        assert_eq!(
            joined(&mut plan, &walk, SMALL, 31 * k),
            (30 * k + 500, 1),
            "no room for the third"
        );
        let mut plan = Plan::default();
        let big = [(0, SMALL + 1), (u64::from(SMALL) + 1, 10)];
        assert_eq!(joined(&mut plan, &big, SMALL, RUN), (SMALL + 1, 1), "a large one reads alone");
        let mut plan = Plan::default();
        let behind = [(0, 10), (10, SMALL + 1)];
        assert_eq!(joined(&mut plan, &behind, SMALL, RUN), (10, 1), "and joins no range");
        let mut plan = Plan::default();
        let back = [(500, 10), (400, 10)];
        assert_eq!(joined(&mut plan, &back, SMALL, RUN), (10, 1), "nor one stored before");
        let mut plan = Plan::default();
        let (first, mut rest) = ((id(0), sample(0, 10)), [(id(1), sample(11, 10))].into_iter());
        let (len, past) =
            plan.join(first, (RUN, 0), |_| true, |_| rest.next().map(|taken| (taken, true)));
        assert_eq!((len, past), (10, Some(id(1))), "nor one past a gap where none is read");
        let mut plan = Plan::default();
        let ahead = [(id(1), sample(20, 10)), (id(2), sample(30, 10)), (id(3), sample(45, 10))];
        let (first, mut rest) = ((id(0), sample(0, 10)), ahead.into_iter());
        // the bytes from 40 to 45 hold a sample read on its own
        let mut next = |from: u64| rest.next().map(|taken| (taken, from != 40));
        let (len, past) = plan.join(first, (RUN, GAP), |_| true, &mut next);
        assert_eq!((len, past), (40, Some(id(3))), "nor one past a gap that is not clear");
    }

    #[test]
    fn a_range_reads_a_share_of_what_its_restart_asked_before_it() {
        const FRAME: u32 = 4096;
        let frames: Vec<(u64, u32)> = (0..20_000).map(|n| (n * u64::from(FRAME), FRAME)).collect();
        let mut plan = Plan::default();
        for round in 0..2 {
            let (mut left, mut asked, mut lens) = (&frames[..], 0u64, Vec::new());
            while asked < 2 * RAMP * u64::from(RUN) {
                let run = plan.run();
                let (len, rest) = joined(&mut plan, left, SMALL, run);
                assert!(u64::from(len) <= (asked / RAMP).max(u64::from(FRAME)), "{len} at {asked}");
                plan.asked(len);
                asked += u64::from(len);
                lens.push(len);
                left = &left[left.len() - rest..];
            }
            let alone = lens.iter().take_while(|len| **len == FRAME).count();
            assert_eq!(alone as u64, 2 * RAMP, "round {round}, each alone until two fit the share");
            assert!(lens.windows(2).all(|w| w[0] <= w[1]), "round {round}");
            assert_eq!(lens.last(), Some(&RUN), "round {round}");
            plan.reset().for_each(drop);
        }
    }

    #[test]
    fn a_short_range_drops_what_it_cut_and_says_where() {
        let pool = Pool::new(4096);
        let mut plan = Plan::default();
        plan.push(id(0), sample(10, 4), 0);
        plan.push(id(1), sample(14, 4), 4);
        plan.asked(8);
        let err = plan.served(0, filled(&pool, b"abcdef")).unwrap_err();
        assert_eq!(err, RangeError::Short { offset: 10, want: 8, got: 6 });
        let out: Vec<_> = std::iter::from_fn(|| plan.pop_ready()).collect();
        assert_eq!(data(&out[0]), b"abcd");
        assert!(matches!(out[1].state, State::Dropped));
    }

    #[test]
    fn a_sample_of_no_bytes_holds_no_range() {
        let mut plan = Plan::default();
        for i in 0..8 {
            plan.push(id(i), sample(10, 0), 0);
            plan.asked(0);
        }
        assert_eq!((plan.held, plan.ranges), (0, 0), "a range never asked is never let go");
        assert_eq!(std::iter::from_fn(|| plan.pop_ready()).count(), 8);
        assert_eq!((plan.held, plan.ranges), (0, 0));
    }

    #[test]
    fn a_full_plan_joins_no_more_and_takes_nothing_more_from_the_walk() {
        // a walk of its own length, so a plan without a bound takes some 6 MiB and stops
        const WALK: u32 = 1 << 16;
        assert!(PLANNED < WALK as usize);
        for size in [0, 1] {
            let mut plan = Plan::default();
            let at = |n: u32| 10 + u64::from(n * size);
            let (mut taken, mut walk) = (0, (1..WALK).map(|n| (id(n), sample(at(n), size))));
            let first = (id(0), sample(10, size));
            let (len, past) = plan.join(
                first,
                (RUN, GAP),
                |_| true,
                |_| {
                    taken += 1;
                    walk.next().map(|next| (next, true))
                },
            );
            assert_eq!((len, past), (PLANNED as u32 * size, None), "size {size}");
            assert_eq!((plan.items.len(), taken), (PLANNED, PLANNED - 1), "size {size}");
            plan.asked(len);
            assert!(plan.full(), "size {size}");
        }
    }

    #[test]
    fn a_probe_tells_of_every_end_before_or_past_it() {
        let pool = Pool::new(4096);
        let mut plan = Plan::default();
        assert_eq!(plan.end(100), End::Unknown);
        plan.probe(100);
        assert!(plan.probing());
        plan.served(0, filled(&pool, b"x")).expect("no range");
        assert!(!plan.probing());
        assert_eq!([99, 100, 101].map(|end| plan.end(end)), [End::Held, End::Held, End::Unknown]);
        plan.reset().for_each(drop);
        assert_eq!(plan.end(100), End::Held, "the file is no other after a restart");
        plan.probe(200);
        plan.served(1, filled(&pool, b"")).expect("no range");
        assert_eq!([199, 200, 201].map(|end| plan.end(end)), [End::Unknown, End::Past, End::Past]);
        plan.probe(150);
        plan.reset().for_each(drop);
        assert!(!plan.probing(), "a restart drops the read of a probe");
        plan.served(2, filled(&pool, b"x")).expect("a late probe is no error");
        assert_eq!(plan.end(150), End::Unknown);
    }

    #[test]
    fn a_reset_forgets_the_plan_and_a_late_range_is_dropped() {
        let pool = Pool::new(4096);
        let mut plan = Plan::default();
        plan.push(id(7), sample(10, 4), 0);
        plan.asked(4);
        plan.push(id(8), sample(14, 4), 0);
        assert!(plan.unplan().eq([id(8)]), "a range not asked walks back");
        assert!(plan.reset().eq([id(7)]));
        plan.served(0, filled(&pool, b"abcd")).expect("a late range is no error");
        assert!(plan.pop_ready().is_none() && plan.items.is_empty());
    }
}
