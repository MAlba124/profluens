//! The picture that stands at the presentation point when the one behind it is far off.
//!
//! A decoder drops what lies before the point. Between two sparse pictures that is the one to be
//! seen there, so the last one is kept until the first at or past the point is known.

#![deny(unsafe_code)]
#![warn(dead_code)]

use profluens_core::time::Timestamp;

/// A first picture up to this far past the point is shown at the point by itself.
pub const HOLE: Timestamp = Timestamp::from_millis(50);

/// The rule for one point after the other, a decoder's pictures are its `P`.
pub struct Standing<P> {
    point: Option<Timestamp>,
    /// The latest stamp before the point among the units seen.
    latest: Timestamp,
    /// No picture before the point is wanted, one at it is known or was put out.
    settled: bool,
    kept: Option<(Timestamp, P)>,
}

/// What becomes of the kept picture when the first one at or past the point comes.
#[derive(Debug, PartialEq, Eq)]
pub enum Reached<P> {
    Nothing,
    /// Not needed.
    Drop(P),
    /// To be shown at the point `at` for `duration`.
    Show {
        picture: P,
        at: Timestamp,
        duration: Timestamp,
    },
}

impl<P> Default for Standing<P> {
    fn default() -> Self {
        Standing { point: None, latest: Timestamp::NONE, settled: true, kept: None }
    }
}

impl<P> Standing<P> {
    /// Start over at `point`. The kept picture stays when it is before that one too, else it is
    /// given back.
    pub fn aim(&mut self, point: Option<Timestamp>) -> Option<P> {
        self.point = point;
        self.latest = Timestamp::NONE;
        self.settled = point.is_none();
        self.kept.take_if(|(pts, _)| point.is_none_or(|at| *pts >= at)).map(|(_, picture)| picture)
    }

    /// Take the kept picture away, at a flush.
    pub fn clear(&mut self) -> Option<P> {
        self.kept.take().map(|(_, picture)| picture)
    }

    pub fn point(&self) -> Option<Timestamp> {
        self.point
    }

    pub fn kept(&self) -> Option<&P> {
        self.kept.as_ref().map(|(_, picture)| picture)
    }

    /// A unit stamped `pts` whose picture will be shown is on its way.
    pub fn note(&mut self, pts: Timestamp) {
        let Some(at) = self.point.filter(|_| !self.settled && pts.is_some()) else {
            return;
        };
        if pts >= at {
            self.settled = pts <= at.saturating_add(HOLE);
        } else if self.latest.is_none() || pts > self.latest {
            self.latest = pts;
        }
    }

    /// Whether a picture stamped `pts`, before the point, may be the one that stands there.
    pub fn wants(&self, pts: Timestamp) -> bool {
        !self.settled && pts.is_some() && (self.latest.is_none() || pts >= self.latest)
    }

    /// Keep `picture` and give back the one it takes the place of.
    pub fn keep(&mut self, pts: Timestamp, picture: P) -> Option<P> {
        if self.kept.as_ref().is_some_and(|(kept, _)| *kept > pts) {
            return Some(picture);
        }
        self.kept.replace((pts, picture)).map(|(_, picture)| picture)
    }

    /// A picture stamped `pts`, at or past the point, is about to be put out.
    pub fn reach(&mut self, pts: Timestamp) -> Reached<P> {
        let Some(at) = self.point.filter(|_| pts.is_some()) else {
            return Reached::Nothing;
        };
        self.settled = true;
        match self.kept.take() {
            None => Reached::Nothing,
            Some((_, picture)) if pts <= at.saturating_add(HOLE) => Reached::Drop(picture),
            Some((_, picture)) => Reached::Show { picture, at, duration: pts.saturating_sub(at) },
        }
    }

    /// The pictures ended. The kept one stands at the point given with it.
    pub fn end(&mut self) -> Option<(P, Timestamp)> {
        self.settled = true;
        let at = self.point?;
        self.kept.take().map(|(_, picture)| (picture, at))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: fn(u64) -> Timestamp = Timestamp::from_millis;

    fn at(point: u64) -> Standing<char> {
        let mut standing = Standing::default();
        assert_eq!(standing.aim(Some(MS(point))), None);
        standing
    }

    #[test]
    fn the_last_picture_before_a_hole_stands_at_the_point() {
        let mut standing = at(14_000);
        for (pts, picture) in [(2_000, 'a'), (8_000, 'b')] {
            standing.note(MS(pts));
            assert!(standing.wants(MS(pts)));
            standing.keep(MS(pts), picture);
        }
        standing.note(MS(20_000));
        assert!(standing.wants(MS(8_000)), "20 s is too far off to stand at 14 s");
        let shown = Reached::Show { picture: 'b', at: MS(14_000), duration: MS(6_000) };
        assert_eq!(standing.reach(MS(20_000)), shown);
        assert_eq!(standing.reach(MS(26_000)), Reached::Nothing, "once for a point");
        assert!(!standing.wants(MS(13_000)));
    }

    #[test]
    fn a_picture_with_a_later_one_known_is_not_wanted() {
        let mut standing = at(14_000);
        standing.note(MS(9_000));
        standing.note(MS(8_000));
        standing.note(Timestamp::NONE);
        assert!(!standing.wants(MS(8_000)) && standing.wants(MS(9_000)));
        assert!(!standing.wants(Timestamp::NONE));
        standing.note(MS(14_051));
        assert!(standing.wants(MS(9_000)));
        standing.note(MS(14_050));
        assert!(!standing.wants(MS(9_000)), "a picture close behind the point stands there");
    }

    #[test]
    fn a_kept_picture_gives_way_to_a_picture_close_to_the_point() {
        let mut standing = at(100);
        standing.keep(MS(60), 'a');
        assert_eq!(standing.keep(MS(20), 'b'), Some('b'), "the later one stays");
        assert_eq!(standing.reach(MS(150)), Reached::Drop('a'));
    }

    #[test]
    fn the_last_picture_stands_at_a_point_past_the_end() {
        let mut standing = at(100);
        standing.keep(MS(60), 'a');
        assert_eq!(standing.end(), Some(('a', MS(100))));
        assert_eq!(standing.end(), None);
    }

    #[test]
    fn a_new_point_keeps_a_picture_from_before_it() {
        let mut standing = at(100);
        standing.keep(MS(60), 'a');
        assert_eq!(standing.aim(Some(MS(200))), None);
        assert_eq!(standing.kept(), Some(&'a'));
        assert_eq!(standing.aim(Some(MS(60))), Some('a'), "one at the point is no candidate");
        standing.keep(MS(30), 'b');
        assert_eq!(standing.aim(None), Some('b'));
        assert!(!standing.wants(MS(10)), "nothing is before no point");
    }
}
