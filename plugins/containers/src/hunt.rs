//! How a pulled seek finds its keyframe where no index names it. It lands some way ahead of the
//! target and reads on, and where no keyframe comes at or before the target it lands further back.

use profluens_core::ctx::SeekTarget;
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

pub(crate) struct Hunt {
    /// In ns since the file's first stamp.
    target: u64,
    back: u64,
    landed: u64,
    /// The landing before this one, no keyframe at or before the target lies behind it.
    until: u64,
    missed: bool,
}

impl Hunt {
    pub(crate) fn new(target: u64, back: u64) -> Hunt {
        Hunt { target, back, landed: 0, until: u64::MAX, missed: false }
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

    /// Reading goes on at `byte`, false from the start of the file, where nothing lies ahead.
    pub(crate) fn land(&mut self, byte: u64) -> bool {
        self.landed = byte;
        self.aim() > 0
    }

    /// The unit at `byte`, its stamps in ns since the file's first. True once the hunt is over.
    pub(crate) fn see(&mut self, byte: u64, decode: i64, present: i64, key: bool) -> bool {
        let past = |ns: i64| ns > 0 && ns as u64 > self.target.saturating_add(HALF_TICK);
        if self.missed {
            return false;
        }
        if key && !past(present) || byte.saturating_sub(self.landed) > LEN_MAX {
            return true;
        }
        self.missed = key || past(decode) || byte >= self.until;
        false
    }

    pub(crate) fn end(&mut self) {
        self.missed = true;
    }

    /// No keyframe at or before the target lies from the landing on.
    pub(crate) fn missed(&self) -> bool {
        self.missed
    }

    /// Aims twice as far back, false when it looked as far back as it does.
    pub(crate) fn further(&mut self) -> bool {
        if self.back >= BACK_LAST {
            return false;
        }
        (self.back, self.until, self.missed) = (self.back * 2, self.landed, false);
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
        let mut hunt = Hunt::new(to, BACK_UNKNOWN);
        assert_eq!(hunt.aim(), 2 * S as u64);
        assert!(hunt.land(1000));
        assert!(!hunt.see(1000, 2 * S, 2 * S, false) && !hunt.missed());
        assert!(!hunt.see(2000, 7 * S, 8 * S, false) && !hunt.missed(), "decoded at the target");
        assert!(Hunt::new(to, BACK_UNKNOWN).see(2000, 6 * S, 7 * S + 1, true), "a rounded stamp");
        assert!(!hunt.see(2000, 6 * S, 8 * S, true) && hunt.missed(), "shown past the target");
        assert!(!hunt.see(2100, 6 * S, 6 * S, true) && hunt.missed(), "read again further back");
        let mut hunt = Hunt::new(to, BACK_UNKNOWN);
        assert!(!hunt.see(3000, 8 * S, 9 * S, false) && hunt.missed(), "nothing behind helps");
    }

    #[test]
    fn a_miss_lands_twice_as_far_back_up_to_the_landing_before_until_it_gives_up() {
        let mut hunt = Hunt::new(100 * S as u64, BACK_UNKNOWN);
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
                    assert!(!hunt.see(before - 1, 90 * S, 90 * S, false) && !hunt.missed());
                    assert!(!hunt.see(before, 90 * S, 90 * S, false) && hunt.missed());
                }
            }
            if !hunt.further() {
                break;
            }
        }
        assert_eq!(aims, [95, 90, 80, 60]);
    }

    #[test]
    fn a_hunt_ends_at_the_start_of_the_file_and_past_512_mib_of_no_keyframe() {
        assert!(!Hunt::new(5 * S as u64, BACK_UNKNOWN).land(0));
        let mut hunt = Hunt::new(6 * S as u64, BACK_UNKNOWN);
        assert!(hunt.land(1000));
        assert!(!hunt.see(1000 + (512 << 20), S, S, false));
        assert!(hunt.see(1001 + (512 << 20), S, S, false) && !hunt.missed());
    }
}
