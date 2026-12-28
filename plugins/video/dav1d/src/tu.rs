//! The last shown picture of each temporal unit, picked out of what dav1d puts out. How many a unit
//! shows is [`profluens_bitstream::av1::parse::shown`].
//!
//! A temporal unit shows one frame per spatial layer and the decoder outputs the last of them,
//! the operating point's highest layer (AV1 7.18). dav1d's own pick, `all_layers` 0, keys on
//! spatial ids and the temporal delimiter's flag, so it drops pictures of streams whose operating
//! point names layers its frames do not carry, or whose unit starts with a hidden frame. dav1d
//! runs with `all_layers` 1 and [`Last`] keeps the last picture of every unit that shows more
//! than one.

/// Units in flight that show more than one frame, a ring of the newest.
const MULTI: usize = 16;

/// The last picture of each unit, pictures tagged with their unit's serial. A unit that shows one
/// frame passes its picture at once. One that shows more holds each back until the next of the
/// same unit, its count reached or a later unit's picture coming, then lets the last go.
pub struct Last<T> {
    /// Serial and shown frames of the units that show more than one, oldest first.
    multi: [(i64, u32); MULTI],
    len: usize,
    /// The newest picture of a unit in `multi`, its serial and the pictures still to come.
    pending: Option<(i64, u32, T)>,
}

impl<T> Default for Last<T> {
    fn default() -> Self {
        Last { multi: [(0, 0); MULTI], len: 0, pending: None }
    }
}

impl<T> Last<T> {
    /// Unit `serial` was sent and shows `frames`.
    pub fn note(&mut self, serial: i64, frames: u32) {
        if frames < 2 {
            return;
        }
        if self.len == MULTI {
            self.multi.copy_within(1.., 0);
            self.len -= 1;
        }
        self.multi[self.len] = (serial, frames);
        self.len += 1;
    }

    /// The frames unit `serial` shows when it shows more than one. Older units drop out.
    fn take_multi(&mut self, serial: i64) -> Option<u32> {
        let older = self.multi[..self.len].iter().take_while(|(s, _)| *s < serial).count();
        self.multi.copy_within(older..self.len, 0);
        self.len -= older;
        match self.multi[..self.len].first() {
            Some(&(s, frames)) if s == serial => {
                self.multi.copy_within(1..self.len, 0);
                self.len -= 1;
                Some(frames)
            }
            _ => None,
        }
    }

    /// Takes picture `pic` of unit `serial`, `emit` gets what goes out now, in order.
    pub fn take(&mut self, serial: i64, pic: T, mut emit: impl FnMut(T)) {
        let left = match self.pending.take() {
            Some((s, left, _)) if s == serial => left.saturating_sub(1),
            Some((_, _, old)) => {
                emit(old);
                self.fresh(serial)
            }
            None => self.fresh(serial),
        };
        match left {
            0 => emit(pic),
            _ => self.pending = Some((serial, left, pic)),
        }
    }

    /// Pictures still to come of unit `serial` behind its first, 0 for a unit showing one.
    fn fresh(&mut self, serial: i64) -> u32 {
        self.take_multi(serial).map_or(0, |frames| frames - 1)
    }

    /// The end of the stream, the held picture goes.
    pub fn flush(&mut self, emit: impl FnOnce(T)) {
        self.len = 0;
        if let Some((_, _, pic)) = self.pending.take() {
            emit(pic);
        }
    }

    /// A flush of the decoder, everything held drops.
    pub fn clear(&mut self) {
        self.len = 0;
        self.pending = None;
    }
}

#[cfg(test)]
mod tests {
    // Test code.
    #![allow(clippy::disallowed_methods)]

    use super::*;

    fn run(last: &mut Last<u32>, pics: &[(i64, u32)]) -> Vec<u32> {
        let mut out = Vec::new();
        for &(serial, pic) in pics {
            last.take(serial, pic, |p| out.push(p));
        }
        out
    }

    #[test]
    fn only_the_last_picture_of_a_unit_goes_and_none_waits_for_a_unit_of_one() {
        let mut last = Last::default();
        last.note(0, 1);
        last.note(1, 3);
        last.note(2, 0);
        last.note(3, 2);
        let out = run(&mut last, &[(0, 10), (1, 11), (1, 12)]);
        assert_eq!(out, [10], "unit 1 holds its pictures until its third");
        let out = run(&mut last, &[(1, 13)]);
        assert_eq!(out, [13]);
        // unit 3 lost a picture, the next unit's lets the one held go
        let out = run(&mut last, &[(3, 30), (4, 40)]);
        assert_eq!(out, [30, 40]);
        last.note(5, 2);
        assert_eq!(run(&mut last, &[(5, 50)]), Vec::<u32>::new());
        let mut out = Vec::new();
        last.flush(|p| out.push(p));
        assert_eq!(out, [50], "the end lets the held one go");
        last.note(6, 2);
        run(&mut last, &[(6, 60)]);
        last.clear();
        assert_eq!(run(&mut last, &[(6, 61)]), [61], "a flush forgets every unit");
    }

    #[test]
    fn the_ring_keeps_the_newest_units() {
        let mut last = Last::default();
        for s in 0..MULTI as i64 + 4 {
            last.note(s, 2);
        }
        assert_eq!(run(&mut last, &[(0, 1)]), [1], "the oldest fell out and passes at once");
        assert_eq!(run(&mut last, &[(4, 2)]), Vec::<u32>::new());
    }
}
