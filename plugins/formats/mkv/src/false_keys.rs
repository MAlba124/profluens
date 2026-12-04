//! The cues of the key track judged false keyframes, a bit per cue. The Cues stay as read and
//! shared, the index leaves the marked ones out when it is published.

use std::ops::Range;

/// One track's marked cues and how many marks the index was told of.
#[derive(Default, Debug)]
pub(crate) struct FalseCues {
    track: u64,
    bits: Vec<u64>,
    /// Ranges marked, each a judged false key.
    marked: u32,
    /// `marked` at the last publish.
    told: u32,
    /// Words [`FalseCues::prior`] read, its whole cost.
    pub(crate) visited: u64,
}

/// The cues of `times` within `tick` of `pts`, a muxer rounds cue and block times apart.
pub(crate) fn near(times: &[u64], pts: u64, tick: u64) -> Range<usize> {
    let lo = times.partition_point(|&t| t.saturating_add(tick) < pts);
    let hi = times.partition_point(|&t| t <= pts.saturating_add(tick));
    lo..hi.max(lo)
}

impl FalseCues {
    /// Forgets every mark, for new Cues.
    pub(crate) fn clear(&mut self) {
        *self = FalseCues::default();
    }

    pub(crate) fn is_marked(&self, track: u64, at: usize) -> bool {
        track == self.track && self.bits.get(at / 64).is_some_and(|w| (w >> (at % 64)) & 1 == 1)
    }

    /// Marks `cues` of `track`, which has `len` cues. False when they were marked already.
    // Cold path, once per false keyframe, the bits allocated at the first.
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn mark(&mut self, track: u64, len: usize, cues: Range<usize>) -> bool {
        let cues = cues.start.min(len)..cues.end.min(len);
        if cues.is_empty() {
            return false;
        }
        if track != self.track || self.bits.is_empty() {
            *self = FalseCues { track, bits: vec![0; len.div_ceil(64)], ..FalseCues::default() };
        }
        if self.is_marked(track, cues.start) && self.is_marked(track, cues.end - 1) {
            return false;
        }
        for at in cues {
            self.bits[at / 64] |= 1 << (at % 64);
        }
        self.marked = self.marked.saturating_add(1);
        true
    }

    /// The last cue of `track` before `before` not marked.
    pub(crate) fn prior(&mut self, track: u64, before: usize) -> Option<usize> {
        if track != self.track || self.bits.is_empty() {
            return before.checked_sub(1);
        }
        let mut at = before.checked_sub(1)?;
        loop {
            self.visited = self.visited.saturating_add(1);
            let word = self.bits.get(at / 64).copied().unwrap_or(0);
            // the bits at or below `at` that are clear
            let open = !word & (u64::MAX >> (63 - at % 64));
            if open != 0 {
                return Some(at - at % 64 + (63 - open.leading_zeros() as usize));
            }
            at = (at - at % 64).checked_sub(1)?;
        }
    }

    /// Marks the index was not told of, published once they reach the count it was, so a run
    /// of false keys publishes a logarithmic number of times.
    pub(crate) fn due(&self) -> bool {
        self.marked > self.told && self.marked >= self.told.saturating_mul(2)
    }

    pub(crate) fn untold(&self) -> bool {
        self.marked > self.told
    }

    /// Whether any cue of `track` is marked.
    pub(crate) fn any(&self, track: u64) -> bool {
        self.marked > 0 && track == self.track
    }

    pub(crate) fn told(&mut self) {
        self.told = self.marked;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn near_takes_the_cues_a_tick_either_side() {
        let times = [0, 10, 20, 20, 30];
        assert_eq!(near(&times, 20, 1), 2..4);
        assert_eq!(near(&times, 21, 1), 2..4);
        assert_eq!(near(&times, 15, 1), 2..2, "none");
        assert_eq!(near(&times, 0, 0), 0..1);
    }

    #[test]
    fn prior_skips_marked_cues_across_words() {
        let mut marks = FalseCues::default();
        assert_eq!(marks.prior(1, 5), Some(4), "nothing marked");
        assert!(marks.mark(1, 200, 60..130));
        assert!(!marks.mark(1, 200, 60..130), "marked already");
        assert_eq!(marks.prior(1, 130), Some(59));
        assert_eq!(marks.prior(1, 140), Some(139));
        assert_eq!(marks.prior(1, 60), Some(59));
        assert!(marks.mark(1, 200, 0..60));
        assert_eq!(marks.prior(1, 100), None, "every cue before marked");
        assert_eq!(marks.prior(2, 100), Some(99), "another track");
        assert!(marks.is_marked(1, 129) && !marks.is_marked(1, 130) && !marks.is_marked(2, 0));
    }

    #[test]
    fn a_run_of_marks_is_due_a_logarithmic_number_of_times() {
        let mut marks = FalseCues::default();
        let mut published = 0;
        for at in 0..1000 {
            marks.mark(1, 1000, at..at + 1);
            if marks.due() {
                marks.told();
                published += 1;
            }
        }
        assert_eq!(published, 10, "1, 2, 4 and on to 512");
        assert!(marks.untold(), "the rest at the end");
    }
}
