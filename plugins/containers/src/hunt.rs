//! How a pulled seek finds its keyframe where no index names it. It lands some way ahead of the
//! target and reads on, and where no keyframe comes at or before the target it lands further back.

use profluens_core::ctx::{SeekTarget, StreamKind};
use profluens_core::time::Timestamp;

/// The first landing before two keyframes were read.
pub(crate) const BACK_UNKNOWN: u64 = 5_000_000_000;
/// No landing further back follows one this far ahead of the target, so a file with no keyframe
/// there is not read through.
const BACK_LAST: u64 = 40_000_000_000;
/// The most read of one landing, for a file whose stamps bound nothing.
const LEN_MAX: u64 = 512 << 20;
/// Half a 90 kHz tick, a target is a stamp rounded to ns.
const HALF_TICK: u64 = 5_555;

/// How far behind the reader the last unit of a stream that plays on lies at most, one that
/// stopped earlier holds a restart no longer.
const REREAD_MAX: u64 = 8 << 20;

/// The last unit of a track taken in, units read again are dropped up to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Taken {
    pub byte: u64,
    /// The latest time taken in, in stream ns. A landing in a time base not known yet puts out
    /// units that lie far behind those of an earlier one, which are no repeat.
    pub ns: i64,
}

impl Taken {
    /// The unit at `byte` decoded at `ns` came behind `last`.
    pub(crate) fn on(last: Option<Taken>, byte: u64, ns: Option<i64>) -> Taken {
        let before = last.map_or(i64::MIN, |last| last.ns);
        Taken { byte, ns: ns.unwrap_or(i64::MIN).max(before) }
    }

    pub(crate) fn covers(&self, byte: u64, ns: Option<i64>) -> bool {
        byte <= self.byte && ns.is_none_or(|ns| ns <= self.ns)
    }

    /// Behind a restart where the reader was, every unit up to the byte is a repeat.
    pub(crate) fn whole(self) -> Taken {
        Taken { ns: i64::MAX, ..self }
    }
}

/// A restart for a track that joined, until the reader stands where it starts.
#[derive(Clone, Copy)]
pub(crate) struct Rejoin {
    /// What it starts for, in ns since the file's first stamp.
    pub target: u64,
    /// A video starts for it too, so a keyframe at or before the target has to be found.
    pub hunts: bool,
    /// The stream of that video, unknown behind a seek with none.
    pub video: Option<u32>,
    /// The byte it starts at the latest, the other tracks read on from there without a hole.
    pub most: u64,
}

impl Rejoin {
    /// For the restart at `to` of a track, the stream `video` if it is one. What was under way
    /// starts over with it, a restart `ahead` of it and the seek of `hunt` or the one to `sought`
    /// not begun yet, each with the video it looks for.
    pub(crate) fn new(
        to: SeekTarget,
        video: Option<u32>,
        ahead: Option<Rejoin>,
        hunt: Option<&Hunt>,
        sought: Option<(Timestamp, Option<u32>)>,
    ) -> Option<Rejoin> {
        let sought = hunt
            .map(|hunt| (hunt.target, hunt.video))
            .or(sought.and_then(|(at, of)| Some((at.nanos()?, of))));
        let target = sought.map(|sought| sought.0).or(to.at.nanos())?;
        Some(Rejoin {
            target: ahead.map_or(target, |rejoin| rejoin.target.min(target)),
            hunts: video.is_some() || sought.is_some() || ahead.is_some_and(|rejoin| rejoin.hunts),
            video: ahead
                .and_then(|rejoin| rejoin.video)
                .or(sought.and_then(|sought| sought.1))
                .or(video),
            most: to.to_byte,
        })
    }

    /// A track that plays on whose last unit read lay at `last`, the reader standing at `at`. One
    /// with long gaps has nothing more up to there.
    pub(crate) fn hold(&mut self, kind: StreamKind, last: u64, at: u64) {
        let needs = if kind.sparse() { at } else { last.max(at.saturating_sub(REREAD_MAX)) };
        self.most = self.most.min(needs);
    }
}

pub(crate) struct Hunt {
    /// In ns since the file's first stamp.
    target: u64,
    /// The stream of the video whose keyframe it looks for, without one it is over at the next
    /// read.
    video: Option<u32>,
    back: u64,
    landed: u64,
    /// The landing before this one, no keyframe at or before the target lies behind it.
    until: u64,
    missed: bool,
    /// A unit of the video came, and the file ended ahead of a keyframe.
    seen: bool,
    ended: bool,
}

impl Hunt {
    pub(crate) fn new(target: u64, back: u64, video: Option<u32>) -> Hunt {
        let (until, missed, seen, ended) = (u64::MAX, false, false, false);
        Hunt { target, video, back, landed: 0, until, missed, seen, ended }
    }

    pub(crate) fn video(&self) -> Option<u32> {
        self.video
    }

    /// The video `stream` went off, it goes on for `next` if that one waits for a keyframe too.
    pub(crate) fn leave(&mut self, stream: u32, next: Option<u32>) {
        if self.video == Some(stream) {
            self.video = next;
        }
    }

    #[cfg(feature = "ts_demux")]
    pub(crate) fn target(&self) -> u64 {
        self.target
    }

    /// Where it lands, at 0 the start of the file.
    pub(crate) fn aim(&self) -> u64 {
        self.target.saturating_sub(self.back)
    }

    /// The landing where it can not look for one.
    pub(crate) fn landing(&self) -> SeekTarget {
        SeekTarget { to_byte: self.landed, at: Timestamp(self.target) }
    }

    /// The landing before this one, the next lies ahead of it.
    pub(crate) fn until(&self) -> u64 {
        self.until
    }

    /// Reading goes on at `byte`, false from the start of the file, where nothing lies ahead.
    pub(crate) fn land(&mut self, byte: u64) -> bool {
        self.landed = byte;
        byte > 0 && self.aim() > 0
    }

    /// The unit at `byte`, its stamps in ns since the file's first. True once the hunt is over,
    /// a miss of the last landing ends it too and the read goes on for the next keyframe.
    pub(crate) fn see(&mut self, byte: u64, decode: i64, present: i64, key: bool) -> bool {
        let past = |ns: i64| ns > 0 && ns as u64 > self.target.saturating_add(HALF_TICK);
        if self.missed {
            return false;
        }
        if key && !past(present) || byte.saturating_sub(self.landed) > LEN_MAX {
            return true;
        }
        self.seen = true;
        let miss = key || past(decode) || byte >= self.until;
        self.missed = miss && self.back < BACK_LAST;
        miss && !self.missed
    }

    /// The file ended.
    pub(crate) fn end(&mut self) {
        (self.missed, self.ended) = (true, true);
    }

    /// No keyframe at or before the target lies from the landing on.
    pub(crate) fn missed(&self) -> bool {
        self.missed
    }

    /// Aims twice as far back, and as far as it does at once where no unit of the video came up
    /// to the end of the file. False when it looked there.
    pub(crate) fn further(&mut self) -> bool {
        if self.back >= BACK_LAST {
            return false;
        }
        let gone = self.ended && !self.seen;
        self.back = if gone { BACK_LAST } else { self.back * 2 };
        (self.until, self.missed) = (self.landed, false);
        true
    }
}

#[cfg(test)]
// Fixtures are built on the heap.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    const S: i64 = 1_000_000_000;

    #[test]
    fn a_keyframe_at_the_target_ends_the_hunt_and_one_past_it_is_a_miss() {
        let to = 7 * S as u64;
        let mut hunt = Hunt::new(to, BACK_UNKNOWN, Some(0));
        assert_eq!(hunt.aim(), 2 * S as u64);
        assert!(hunt.land(1000));
        assert!(!hunt.see(1000, 2 * S, 2 * S, false) && !hunt.missed());
        assert!(!hunt.see(2000, 7 * S, 8 * S, false) && !hunt.missed(), "decoded at the target");
        assert!(
            Hunt::new(to, BACK_UNKNOWN, Some(0)).see(2000, 6 * S, 7 * S + 1, true),
            "a rounded stamp"
        );
        assert!(!hunt.see(2000, 6 * S, 8 * S, true) && hunt.missed(), "shown past the target");
        assert!(!hunt.see(2100, 6 * S, 6 * S, true) && hunt.missed(), "read again further back");
        let mut hunt = Hunt::new(to, BACK_UNKNOWN, Some(0));
        assert!(!hunt.see(3000, 8 * S, 9 * S, false) && hunt.missed(), "nothing behind helps");
    }

    #[test]
    fn a_miss_lands_twice_as_far_back_up_to_the_landing_before_until_it_gives_up() {
        let mut hunt = Hunt::new(100 * S as u64, BACK_UNKNOWN, Some(0));
        let mut aims = Vec::new();
        loop {
            aims.push(hunt.aim() / S as u64);
            let landed = 1_000 * aims[aims.len() - 1];
            assert!(hunt.land(landed));
            assert!(!hunt.see(landed, 90 * S, 90 * S, false) && !hunt.missed());
            match aims.len() {
                1 => assert!(!hunt.see(99_000, 101 * S, 101 * S, false) && hunt.missed()),
                n => {
                    let before = 1_000 * aims[n - 2];
                    assert_eq!(hunt.until(), before);
                    assert!(!hunt.see(before - 1, 90 * S, 90 * S, false) && !hunt.missed());
                    let over = hunt.see(before, 90 * S, 90 * S, false);
                    assert_eq!((over, hunt.missed()), (n == 4, n < 4), "landing {n}");
                }
            }
            if !hunt.further() {
                break;
            }
        }
        assert_eq!(aims, [95, 90, 80, 60]);
    }

    #[test]
    fn a_video_with_no_unit_up_to_the_end_is_looked_for_once_more_and_as_far_as_it_goes() {
        let mut hunt = Hunt::new(100 * S as u64, BACK_UNKNOWN, Some(0));
        assert!(hunt.land(95_000));
        hunt.end();
        assert!(hunt.missed() && hunt.further());
        assert_eq!(hunt.aim(), 60 * S as u64);
        assert!(!hunt.missed() && hunt.land(60_000));
        hunt.end();
        assert!(hunt.missed() && !hunt.further());
    }

    #[test]
    fn a_unit_read_again_is_one_ahead_of_the_byte_and_the_time_taken_in() {
        let taken = Taken::on(Some(Taken::on(None, 900, Some(10 * S))), 1_000, Some(9 * S));
        assert_eq!(taken, Taken { byte: 1_000, ns: 10 * S }, "the latest time");
        assert!(taken.covers(1_000, Some(10 * S)) && taken.covers(500, None));
        assert!(!taken.covers(1_001, Some(9 * S)), "read for the first time");
        assert!(!taken.covers(500, Some(11 * S)), "of a stretch on another time base");
        assert!(taken.whole().covers(500, Some(11 * S)));
        assert_eq!(Taken::on(Some(taken), 1_100, None).ns, 10 * S);
    }

    #[test]
    fn a_hunt_goes_on_for_the_next_video_when_its_own_leaves() {
        let mut hunt = Hunt::new(100 * S as u64, BACK_UNKNOWN, Some(1));
        hunt.leave(2, None);
        assert_eq!(hunt.video(), Some(1));
        hunt.leave(1, Some(2));
        assert_eq!(hunt.video(), Some(2));
        hunt.leave(2, None);
        assert_eq!(hunt.video(), None);
    }

    #[test]
    fn a_hunt_ends_at_the_start_of_the_file_and_past_512_mib_of_no_keyframe() {
        assert!(!Hunt::new(5 * S as u64, BACK_UNKNOWN, Some(0)).land(1000), "aimed at the start");
        assert!(!Hunt::new(6 * S as u64, BACK_UNKNOWN, Some(0)).land(0), "nothing lies ahead");
        let mut hunt = Hunt::new(6 * S as u64, BACK_UNKNOWN, Some(0));
        assert!(hunt.land(1000));
        assert!(!hunt.see(1000 + (512 << 20), S, S, false));
        assert!(hunt.see(1001 + (512 << 20), S, S, false) && !hunt.missed());
    }
}
