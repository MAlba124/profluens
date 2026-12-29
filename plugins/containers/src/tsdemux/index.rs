//! Seek index grown from keyframes read. Entries ascend in time and bytes, it is published at the
//! first, at growing steps up to [`GROWN_EVERY`], at a flush and the end. Past its last entry the
//! keyframe is unknown until it is `complete`, the end read with no stretch skipped since the
//! start.

use profluens_core::pipeline::{Index, IndexEntry};
use profluens_core::time::Timestamp;

use crate::hunt::BACK_UNKNOWN;
use crate::unread::Unread;

pub const GROWN_EVERY: usize = 64;

/// Some 72 hours at one a second.
pub const MAX_GROWN: usize = 1 << 18;

/// A quarter hour at one a second, the vector doubles past it.
pub const RESERVE: usize = 1024;

/// Chosen, not measured. A seek floors to the entry before and the decoder cuts the rest.
pub const AUDIO_SPACING: u64 = 1_000_000_000;

/// Neighbouring keyframes further apart are taken for a stretch not read, not for the spacing.
pub const SPACING_SEEN_MAX: u64 = 20_000_000_000;

/// How far ahead of its target a bisected seek lands first, the keyframe spacing read and a
/// second for the reorder of presentation behind decode, at most [`BACK_MAX`], [`BACK_UNKNOWN`]
/// before any.
pub const BACK_MAX: u64 = 11_000_000_000;
pub const REORDER: u64 = 1_000_000_000;

/// Whether the counted bytes are file bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Placed {
    File,
    /// Behind a flush with no target or a break in the input, until the next flush.
    Lost,
    Segments,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Key {
    pub pid: u16,
    pub stream: u32,
    pub video: bool,
}

pub(crate) struct Grown {
    pub key: Option<Key>,
    pub placed: Placed,
    pub entries: Vec<IndexEntry>,
    pub unread: Unread,
    pub published: usize,
    pub file_len: Option<u64>,
    /// What the opener of the file found it lasts, for the estimate past the last entry.
    pub duration: Option<u64>,
    /// Every keyframe from the start on is in `entries`, none skipped over or refused.
    pub gapless: bool,
    /// The furthest byte read while gapless.
    #[cfg(feature = "ts_demux")]
    pub reached: u64,
    pub complete: bool,
    /// The widest gap between neighbouring keyframes up to [`SPACING_SEEN_MAX`], 0 before two.
    pub spacing: u64,
    /// How far the key stream was read on behind the last entry, its decode time in ns, and
    /// whether the reader is on that stretch.
    #[cfg_attr(not(feature = "ts_demux"), allow(dead_code))]
    tail: u64,
    #[cfg_attr(not(feature = "ts_demux"), allow(dead_code))]
    on_tail: bool,
}

impl Grown {
    #[allow(clippy::disallowed_methods)] // once per element, the one reservation
    pub fn new() -> Self {
        Grown {
            key: None,
            placed: Placed::File,
            entries: Vec::with_capacity(RESERVE),
            unread: Unread::new(),
            published: 0,
            file_len: None,
            duration: None,
            gapless: true,
            #[cfg(feature = "ts_demux")]
            reached: 0,
            complete: false,
            spacing: 0,
            tail: 0,
            on_tail: false,
        }
    }

    /// A run reads the file from its start.
    #[cfg(feature = "ts_demux")]
    pub fn open(&mut self) {
        (self.gapless, self.reached) = (true, 0);
        self.unread.jump(Some(0));
    }

    /// Reading goes on at `to` from `at`, `to` being `None` for no file byte. Ahead of what was
    /// read it skips a stretch.
    #[cfg(feature = "ts_demux")]
    pub fn jump(&mut self, at: u64, to: Option<u64>) {
        self.reached = self.reached.max(at);
        self.gapless &= to.is_some_and(|to| to <= self.reached);
        self.unread.jump(to);
        self.on_tail = false;
    }

    /// A unit of the key stream decoded at `ns` was read, and stored behind its keyframe.
    #[cfg(feature = "ts_demux")]
    pub fn read_on(&mut self, ns: u64) {
        if self.on_tail {
            self.tail = self.tail.max(ns);
        }
    }

    /// The keyframe at or before `target_ns`, its byte and time, where all up to the next one or
    /// to the target was read. The index out may lag behind it.
    #[cfg(feature = "ts_demux")]
    pub fn read_key(&self, target_ns: u64) -> Option<(u64, u64)> {
        let at = self.entries.partition_point(|e| e.time_ns <= target_ns);
        let floor = self.entries.get(at.checked_sub(1)?)?;
        let read = match self.entries.get(at) {
            Some(next) => !self.unread.before(next),
            None => self.complete || target_ns < self.tail,
        };
        read.then_some((floor.byte, floor.time_ns))
    }

    /// At the end of the input, true when the index is due again.
    #[cfg(feature = "ts_demux")]
    pub fn end(&mut self) -> bool {
        let whole = self.gapless && self.placed == Placed::File && self.key.is_some();
        let due = self.unpublished() || (whole && !self.complete);
        self.complete |= whole;
        due
    }

    pub fn keys(&self, pid: u16) -> bool {
        self.placed == Placed::File && self.key.is_some_and(|key| key.pid == pid)
    }

    /// The key stream if it is a video.
    pub fn video(&self) -> Option<u32> {
        self.key.filter(|key| key.video).map(|key| key.stream)
    }

    /// What was grown belongs to the old key and goes, the new one's keyframes read so far are
    /// not in it.
    pub fn rekey(&mut self, key: Option<Key>) {
        if self.key != key {
            (self.key, self.published) = (key, 0);
            (self.gapless, self.complete, self.spacing) = (false, false, 0);
            self.entries.clear();
            self.unread.clear();
            (self.tail, self.on_tail) = (0, false);
        }
    }

    /// True when the index is due, at its first entry, at twice those published and every
    /// [`GROWN_EVERY`].
    pub fn keyframe(&mut self, time_ns: u64, byte: u64) -> bool {
        let spacing = match self.key {
            Some(Key { video: false, .. }) => AUDIO_SPACING,
            _ => 0,
        };
        let at = self.entries.partition_point(|e| e.time_ns < time_ns);
        let next = self.entries.get(at);
        if next.is_some_and(|e| (e.time_ns, e.byte) == (time_ns, byte)) {
            self.unread.read(&self.entries, at, time_ns, byte);
            self.on_tail = at + 1 == self.entries.len();
            return false;
        }
        let prev = at.checked_sub(1).map(|n| &self.entries[n]);
        // Out of order with the bytes, a keyframe left out.
        if next.is_some_and(|e| e.byte <= byte) || prev.is_some_and(|e| e.byte >= byte) {
            self.unread.jump(None);
            self.on_tail = false;
            return false;
        }
        let near = next.is_some_and(|e| e.time_ns - time_ns < spacing.max(1))
            || prev.is_some_and(|e| time_ns - e.time_ns < spacing);
        if near {
            return false;
        }
        if self.entries.len() >= MAX_GROWN {
            self.gapless = false;
            self.unread.jump(None);
            self.on_tail = false;
            return false;
        }
        self.unread.read(&self.entries, at, time_ns, byte);
        self.entries.insert(at, IndexEntry::key(time_ns, byte));
        self.on_tail = at + 1 == self.entries.len();
        self.tail = if self.on_tail { time_ns } else { self.tail };
        let near = |gap: u64| (gap <= SPACING_SEEN_MAX).then_some(gap);
        let before = at.checked_sub(1).and_then(|n| near(time_ns - self.entries[n].time_ns));
        let after = self.entries.get(at + 1).and_then(|e| near(e.time_ns - time_ns));
        self.spacing = self.spacing.max(before.unwrap_or(0)).max(after.unwrap_or(0));
        // the first at once, a file of unknown length seeks by the entries alone
        self.entries.len() >= self.published + self.published.clamp(1, GROWN_EVERY)
    }

    /// How far ahead of its target a bisected seek lands first.
    pub fn back(&self) -> u64 {
        match self.spacing {
            0 => BACK_UNKNOWN,
            s => (s + REORDER).min(BACK_MAX),
        }
    }

    /// Whether a seek to `target_ns` planned from the entry at `byte` and `time_ns` starts at a
    /// keyframe read no further back than the spacing or read on from to the target, so it needs
    /// no bisection.
    pub fn near_key(&self, byte: u64, time_ns: u64, target_ns: u64) -> bool {
        let at = self.entries.partition_point(|e| e.time_ns < time_ns);
        let read_on = match self.entries.get(at + 1) {
            Some(next) => target_ns < next.time_ns && !self.unread.before(next),
            None => self.complete,
        };
        self.entries.get(at).is_some_and(|e| (e.time_ns, e.byte) == (time_ns, byte))
            && time_ns <= target_ns
            && (read_on || target_ns.saturating_sub(time_ns) <= self.back())
    }

    /// The bytes a landing `aim_ns` ahead of `target_ns` lies between by the entries, the last a
    /// reorder ahead of the aim and the first a reorder past the target, else `0` and `len`.
    #[cfg(feature = "ts_demux")]
    pub fn bracket(&self, aim_ns: u64, target_ns: u64, len: u64) -> (u64, u64) {
        let lo = self.entries.partition_point(|e| e.time_ns.saturating_add(REORDER) <= aim_ns);
        let hi = self.entries.partition_point(|e| e.time_ns <= target_ns.saturating_add(REORDER));
        let lo = lo.checked_sub(1).map_or(0, |n| self.entries[n].byte);
        let hi = self.entries.get(hi).map_or(len, |e| e.byte);
        (lo, hi.max(lo))
    }

    /// The keyframes from `byte` on were read on a time base that is not theirs. True when some go.
    #[cfg(feature = "ts_demux")]
    pub fn forget(&mut self, byte: u64) -> bool {
        // entries ascend in bytes too
        let keep = self.entries.partition_point(|entry| entry.byte < byte);
        let Some(first) = self.entries.get(keep).map(|entry| entry.time_ns) else { return false };
        self.entries.truncate(keep);
        self.unread.forget(first);
        (self.complete, self.tail, self.on_tail) = (false, 0, false);
        true
    }

    /// The keyframe at `time_ns` and `byte` was read on from the start. One further on in the file
    /// that is no later was a guess and goes with those behind it, true when some do.
    #[cfg(feature = "ts_demux")]
    pub fn settle(&mut self, time_ns: u64, byte: u64) -> bool {
        let next = self.entries.partition_point(|entry| entry.byte <= byte);
        let wrong = self.entries.get(next).filter(|entry| entry.time_ns <= time_ns);
        let from = wrong.map(|entry| entry.byte);
        from.is_some_and(|from| self.forget(from))
    }

    pub fn unpublished(&self) -> bool {
        let grew = self.entries.len() != self.published || self.unread.closed();
        self.placed != Placed::Segments && grew
    }

    /// Counts as published.
    #[allow(clippy::disallowed_methods)] // one copy per publication
    pub fn index(&mut self) -> Index {
        self.published = self.entries.len();
        Index {
            entries: self.entries.clone(),
            file_len: self.file_len,
            duration: self.duration.map_or(Timestamp::NONE, Timestamp),
            complete: self.complete,
            stream: self.key.map(|key| key.stream),
            grouped: self.key.is_some_and(|key| key.video),
            unread: self.unread.publish(),
            ..Index::default()
        }
    }
}

impl Default for Grown {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(all(test, feature = "ts_demux"))]
mod tests {
    use super::*;

    const S: u64 = 1_000_000_000;

    fn video() -> Grown {
        let mut g = Grown::new();
        g.rekey(Some(Key { pid: 256, stream: 0, video: true }));
        g
    }

    fn times(g: &Grown) -> Vec<u64> {
        g.entries.iter().map(|e| e.time_ns).collect()
    }

    #[test]
    fn a_keyframe_read_again_or_out_of_order_adds_nothing() {
        let mut g = video();
        assert!(g.keys(256) && !g.keys(257));
        g.keyframe(0, 0);
        g.keyframe(2 * S, 9_400);
        g.keyframe(0, 0);
        g.keyframe(2 * S, 9_400);
        assert_eq!(times(&g), [0, 2 * S]);
        g.keyframe(8 * S, 40_000);
        g.keyframe(4 * S, 20_000);
        assert_eq!(times(&g), [0, 2 * S, 4 * S, 8 * S]);
        g.keyframe(5 * S, 19_000);
        g.keyframe(3 * S, 30_000);
        g.keyframe(3 * S, 9_400);
        assert_eq!(times(&g), [0, 2 * S, 4 * S, 8 * S]);
        assert!(g.entries.windows(2).all(|w| w[0].byte < w[1].byte));
        assert_eq!(
            g.entries[1],
            IndexEntry { time_ns: 2 * S, byte: 9_400, restart: 9_400, restart_ns: 2 * S }
        );
    }

    #[test]
    fn a_stretch_skipped_or_over_a_keyframe_left_out_is_unread() {
        let mut g = video();
        g.open();
        g.keyframe(0, 0);
        g.keyframe(2 * S, 10_000);
        g.jump(12_000, Some(39_000));
        g.keyframe(8 * S, 40_000);
        assert_eq!(g.index().unread, [8 * S]);
        let within = Timestamp(5 * S);
        assert_eq!(g.index().keyframe(within), None);
        g.published = g.entries.len();
        g.jump(42_000, Some(9_500));
        g.keyframe(2 * S, 10_000);
        g.keyframe(8 * S, 40_000);
        assert!(g.unpublished());
        assert_eq!(g.index().unread, []);
        assert!(!g.unpublished());
        assert_eq!(g.index().keyframe(within).map(|e| e.time_ns), Some(2 * S));
        g.keyframe(10 * S, 39_000);
        g.keyframe(12 * S, 60_000);
        assert_eq!(g.index().unread, [12 * S]);
        g.rekey(Some(Key { pid: 257, stream: 1, video: true }));
        g.keyframe(14 * S, 70_000);
        assert_eq!(g.index().unread, [14 * S], "of the new key alone");
    }

    #[test]
    fn audio_takes_one_unit_a_second() {
        let mut g = Grown::new();
        g.rekey(Some(Key { pid: 257, stream: 1, video: false }));
        for n in 0..300u64 {
            g.keyframe(n * 64 * S / 3_000, n * 376);
        }
        let t = times(&g);
        assert_eq!(t.len(), 7, "{t:?}");
        assert!(t.windows(2).all(|w| w[1] - w[0] >= AUDIO_SPACING));
        let index = g.index();
        assert_eq!((index.stream, index.grouped, index.complete), (Some(1), false, false));
    }

    #[test]
    fn the_index_is_due_at_growing_steps_up_to_64() {
        let mut g = video();
        let due = |n: &u64| g.keyframe(n * S, n * 188) && !g.index().entries.is_empty();
        let due: Vec<u64> = (0..260u64).filter(due).map(|n| n + 1).collect();
        assert_eq!(due, [1, 2, 4, 8, 16, 32, 64, 128, 192, 256]);
        assert!(g.unpublished());
        let index = g.index();
        assert_eq!((index.entries.len(), index.stream, index.grouped), (260, Some(0), true));
        assert!(!g.unpublished());
    }

    #[test]
    fn the_end_read_with_nothing_skipped_since_the_start_is_complete() {
        let read = |jumps: &[(u64, Option<u64>)]| {
            let mut g = video();
            g.open();
            g.keyframe(0, 0);
            jumps.iter().for_each(|&(at, to)| g.jump(at, to));
            g.keyframe(S, 9_400);
            let due = g.end();
            (due, g.index().complete)
        };
        assert_eq!(read(&[]), (true, true));
        assert_eq!(read(&[(9_000, Some(400)), (2_000, Some(8_000))]), (true, true), "back");
        assert_eq!(read(&[(9_000, Some(9_001))]), (true, false), "ahead of the read");
        assert_eq!(read(&[(9_000, None)]), (true, false), "no file byte");
        let mut g = video();
        g.open();
        g.keyframe(0, 0);
        assert!(g.end() && g.index().complete);
        assert!(!g.end(), "published whole already");
        g.rekey(Some(Key { pid: 257, stream: 1, video: false }));
        assert!(!g.end() && !g.index().complete, "the new key's keyframes read are not in it");
        let mut g = video();
        g.open();
        g.placed = Placed::Lost;
        assert!(!g.end() && !g.index().complete);
    }

    #[test]
    fn the_spacing_is_the_widest_gap_between_keyframes_read_side_by_side() {
        let mut g = video();
        assert_eq!((g.spacing, g.back()), (0, BACK_UNKNOWN), "nothing read");
        for n in 0..5u64 {
            g.keyframe(n * 2 * S, n * 1000);
        }
        g.keyframe(13 * S, 9_000);
        assert_eq!((g.spacing, g.back()), (5 * S, 6 * S), "8 s to 13 s");
        // a seek far ahead read on there, the stretch between is no gap
        g.keyframe(600 * S, 900_000);
        g.keyframe(601 * S, 901_000);
        assert_eq!(g.spacing, 5 * S);
        g.keyframe(613 * S, 905_000);
        assert_eq!((g.spacing, g.back()), (12 * S, BACK_MAX), "past the cap");
        g.rekey(Some(Key { pid: 257, stream: 1, video: false }));
        assert_eq!(g.spacing, 0, "the new key's own");
    }

    #[test]
    fn a_keyframe_far_behind_the_target_or_unknown_is_no_near_key() {
        let mut g = video();
        for n in 0..10u64 {
            g.keyframe(n * S, n * 1000);
        }
        g.jump(10_000, Some(899_000));
        g.keyframe(700 * S, 900_000);
        assert!(g.near_key(5000, 5 * S, 6 * S), "a second on");
        assert!(!g.near_key(5000, 5 * S, 9 * S), "past the spacing and a second");
        assert!(!g.near_key(4000, 5 * S, 5 * S), "not the entry's byte, an estimate");
        // the last entry before a stretch not read, the plan for 300 s floors to it
        assert!(!g.near_key(9000, 9 * S, 300 * S));
        g.keyframe(740 * S, 990_000);
        assert!(g.near_key(900_000, 700 * S, 739 * S), "read on to the next");
        assert!(!g.near_key(990_000, 740 * S, 800 * S), "the next one is not known");
    }

    #[test]
    fn the_bracket_is_the_entries_around_the_aim_and_the_target() {
        let mut g = video();
        for n in 0..10u64 {
            g.keyframe(n * S, n * 1000);
        }
        g.keyframe(700 * S, 900_000);
        assert_eq!(g.bracket(5 * S, 6 * S, 1 << 30), (4000, 8000));
        assert_eq!(
            g.bracket(300 * S, 302 * S, 1 << 30),
            (9000, 900_000),
            "in the stretch not read"
        );
        assert_eq!(g.bracket(800 * S, 802 * S, 1 << 30), (900_000, 1 << 30), "past the last");
        assert_eq!(g.bracket(0, S / 2, 1 << 30), (0, 2000), "ahead of the first");
        assert_eq!(Grown::new().bracket(5 * S, 6 * S, 77), (0, 77), "no entry");
    }

    #[test]
    fn bytes_that_are_no_file_bytes_grow_and_publish_nothing() {
        let mut g = video();
        g.placed = Placed::Lost;
        assert!(!g.keys(256));
        g.keyframe(0, 0);
        g.placed = Placed::Segments;
        assert!(!g.keys(256) && !g.unpublished());
        let mut g = video();
        g.keyframe(0, 0);
        g.rekey(Some(Key { pid: 257, stream: 1, video: false }));
        assert!(g.entries.is_empty() && !g.unpublished());
    }

    #[test]
    fn a_keyframe_read_from_the_start_outdoes_a_guess_ahead_that_is_no_later() {
        let mut grown = video();
        grown.open();
        (0..3).for_each(|second| _ = grown.keyframe(second * S, second * 100));
        grown.jump(250, Some(900));
        grown.keyframe(3 * S, 900);
        grown.keyframe(4 * S, 1000);
        grown.jump(1050, Some(200));
        assert!(!grown.settle(2 * S, 200), "all ahead of it are later");
        assert!(grown.settle(3 * S, 300));
        assert!(!grown.settle(3 * S, 300));
        grown.keyframe(3 * S, 300);
        let bytes: Vec<u64> = grown.entries.iter().map(|entry| entry.byte).collect();
        assert_eq!(bytes, [0, 100, 200, 300]);
        assert!(!grown.unread.before(&grown.entries[3]), "read on to it");
    }

    #[test]
    fn a_keyframe_read_is_known_up_to_the_next_one_or_as_far_as_was_read_on() {
        let mut g = video();
        g.open();
        assert_eq!(g.read_key(0), None);
        for second in 0..4 {
            g.keyframe(second * S, second * 100);
            g.read_on(second * S + S / 2);
        }
        assert_eq!(g.read_key(2 * S + 1), Some((200, 2 * S)));
        assert_eq!(g.read_key(3 * S + S / 2 - 1), Some((300, 3 * S)));
        assert_eq!(g.read_key(3 * S + S / 2), None, "one may come at the unit after");
        g.jump(350, Some(900));
        g.read_on(9 * S);
        assert_eq!(g.read_key(4 * S), None, "read somewhere else");
        g.keyframe(9 * S, 900);
        g.read_on(9 * S + S / 2);
        assert_eq!((g.read_key(9 * S + 1), g.read_key(4 * S)), (Some((900, 9 * S)), None));
        g.jump(950, Some(100));
        g.keyframe(S, 100);
        g.read_on(11 * S);
        assert_eq!((g.read_key(10 * S), g.read_key(S)), (None, Some((100, S))));
        assert_eq!(g.read_key(9 * S + 1), Some((900, 9 * S)), "read before");
        g.rekey(Some(Key { pid: 257, stream: 1, video: true }));
        assert_eq!(g.read_key(S), None);
    }
}
