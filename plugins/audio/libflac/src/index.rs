//! The seek index `flacdec` publishes for a file read from its first byte. The SEEKTABLE when there
//! is one, else grown from the frames decoded.

use profluens_core::pipeline::IndexEntry;

use profluens_tags::flacmeta::SeekPoint;

/// A second. A seek floors to the entry before its target and the decoder cuts the rest.
pub const GROWN_SPACING: u64 = 1_000_000_000;

pub const GROWN_EVERY: usize = 16;

pub const MAX_GROWN: usize = 1 << 18;

pub fn samples_ns(samples: u64, rate: u32) -> Option<u64> {
    let ns = u128::from(samples) * 1_000_000_000 / u128::from(rate).max(1);
    (rate > 0).then_some(ns.min(u128::from(u64::MAX)) as u64)
}

/// A point that does not move the map on is left out, so a corrupt table gives a shorter index.
// Cold, once per stream.
#[allow(clippy::disallowed_methods)]
pub fn table_entries(
    points: &[SeekPoint],
    start: u64,
    rate: u32,
    len: Option<u64>,
) -> Vec<IndexEntry> {
    let mut entries: Vec<IndexEntry> = Vec::with_capacity(points.len());
    for p in points {
        let (Some(time), Some(byte)) =
            (samples_ns(p.sample, rate), start.checked_add(p.byte_offset))
        else {
            continue;
        };
        if len.is_some_and(|len| byte >= len) {
            continue;
        }
        match entries.last() {
            Some(e) if time <= e.time_ns || byte < e.byte => {}
            _ => entries.push(IndexEntry::key(time, byte)),
        }
    }
    entries
}

#[derive(Default)]
pub struct Grown {
    pub entries: Vec<IndexEntry>,
    pub published: usize,
    /// Ascending times of the entries the stretch before was not read.
    unread: Vec<u64>,
    /// The byte the read came on from.
    from: u64,
    /// A stretch not read was read since the last publication.
    closed: bool,
}

impl Grown {
    /// Reading goes on at `to`.
    pub fn jump(&mut self, to: u64) {
        self.from = to;
    }

    /// True when the index grew [`GROWN_EVERY`] entries past the last publication.
    pub fn frame(&mut self, time_ns: u64, byte: u64) -> bool {
        let at = self.entries.partition_point(|e| e.time_ns < time_ns);
        // Near one known, read again behind a seek, or out of order with the bytes.
        let next = self.entries.get(at);
        let prev = at.checked_sub(1).map(|n| &self.entries[n]);
        // Whether the stretch from the entry before was read.
        let on = prev.map_or(self.from == 0, |e| self.from <= e.byte);
        let slot = self.unread.binary_search(&time_ns);
        if let (true, Ok(slot)) = (on && next.is_some_and(|e| e.byte == byte), slot) {
            self.unread.remove(slot);
            self.closed = true;
        }
        let whole = next.is_some_and(|e| self.unread.binary_search(&e.time_ns).is_err());
        let next = next.is_some_and(|e| e.time_ns - time_ns < GROWN_SPACING || e.byte <= byte);
        let prev = prev.is_some_and(|e| time_ns - e.time_ns < GROWN_SPACING || e.byte >= byte);
        if next || prev || self.entries.len() >= MAX_GROWN {
            return false;
        }
        if let (false, Err(slot)) = (on || whole, slot) {
            self.unread.insert(slot, time_ns);
        }
        self.entries.insert(at, IndexEntry::key(time_ns, byte));
        self.entries.len() >= self.published + GROWN_EVERY
    }

    /// The entries and the times of those with a stretch before not read, counted as published.
    // Cold path, one copy per publication.
    #[allow(clippy::disallowed_methods)]
    pub fn publish(&mut self) -> (Vec<IndexEntry>, Vec<u64>) {
        (self.published, self.closed) = (self.entries.len(), false);
        (self.entries.clone(), self.unread.clone())
    }

    pub fn unpublished(&self) -> bool {
        self.entries.len() != self.published || self.closed
    }
}

#[cfg(test)]
// Fixtures are built on the heap.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    const S: u64 = 1_000_000_000;

    fn point(sample: u64, byte_offset: u64) -> SeekPoint {
        SeekPoint { sample, byte_offset, frame_samples: 4096 }
    }

    #[test]
    fn a_table_is_made_file_absolute_and_kept_ascending() {
        let points = [
            point(0, 0),
            point(44_100, 20_000),
            point(44_100, 30_000),
            point(88_200, 10_000),
            point(132_300, 60_500),
        ];
        let entries = table_entries(&points, 8_000, 44_100, Some(70_000));
        let got: Vec<(u64, u64)> = entries.iter().map(|e| (e.time_ns, e.byte)).collect();
        assert_eq!(got, [(0, 8_000), (S, 28_000), (3 * S, 68_500)]);
        assert!(
            table_entries(&points, 8_000, 44_100, Some(60_000)).iter().all(|e| e.byte < 60_000)
        );
        assert!(table_entries(&points, 0, 0, None).is_empty(), "no rate, no time");
    }

    #[test]
    fn frames_grow_an_entry_a_second_and_a_reread_adds_nothing() {
        let mut grown = Grown::default();
        let mut due = 0;
        for n in 0..400u64 {
            due += usize::from(grown.frame(n * S / 10, 4_000 + n * 1_000));
            if grown.entries.len() >= grown.published + GROWN_EVERY {
                grown.published = grown.entries.len();
            }
        }
        assert_eq!(grown.entries.len(), 40);
        assert_eq!(due, 2, "published at 16 and 32");
        assert!(
            grown
                .entries
                .iter()
                .enumerate()
                .all(|(i, e)| (e.time_ns, e.byte) == (i as u64 * S, 4_000 + i as u64 * 10_000))
        );
        let before = grown.entries.clone();
        for n in 100..200u64 {
            grown.frame(n * S / 10, 4_000 + n * 1_000);
        }
        assert_eq!(grown.entries, before);
        let mut sparse = Grown::default();
        sparse.frame(0, 100);
        sparse.frame(10 * S, 10_100);
        sparse.frame(5 * S, 20_000);
        assert_eq!(sparse.entries.len(), 2, "bytes out of order with the next");
        sparse.frame(5 * S, 5_100);
        assert_eq!(
            sparse.entries.iter().map(|e| e.time_ns).collect::<Vec<_>>(),
            [0, 5 * S, 10 * S]
        );
    }

    #[test]
    fn a_jump_leaves_the_stretch_it_skipped_unread_until_it_is_read() {
        let mut grown = Grown::default();
        let read = |grown: &mut Grown, seconds: std::ops::Range<u64>| {
            grown.jump(seconds.start * 1_000);
            for n in seconds {
                grown.frame(n * S, n * 1_000);
            }
        };
        read(&mut grown, 0..3);
        assert_eq!(grown.unread, []);
        read(&mut grown, 9..12);
        assert_eq!(grown.unread, [9 * S]);
        read(&mut grown, 5..7);
        assert_eq!(grown.unread, [5 * S, 9 * S]);
        assert_eq!(grown.publish().1, [5 * S, 9 * S]);
        read(&mut grown, 9..11);
        assert_eq!((&grown.unread[..], grown.unpublished()), (&[5 * S, 9 * S][..], false));
        read(&mut grown, 6..10);
        assert_eq!(grown.unread, [5 * S]);
        read(&mut grown, 2..6);
        assert_eq!((&grown.unread[..], grown.entries.len()), (&[][..], 12));
        let mut late = Grown::default();
        read(&mut late, 4..6);
        assert_eq!(late.unread, [4 * S], "back to the start");
    }

    #[test]
    fn a_frame_inside_a_stretch_read_whole_leaves_none_unread() {
        let mut grown = Grown::default();
        for (at, byte) in [(0, 100), (10, 10_100)] {
            grown.frame(at * S, byte);
        }
        grown.jump(5_000);
        grown.frame(5 * S, 5_100);
        assert_eq!((&grown.unread[..], grown.entries.len()), (&[][..], 3));
        grown.jump(20_000);
        grown.frame(20 * S, 20_100);
        assert_eq!(grown.publish().1, [20 * S]);
        grown.jump(10_000);
        grown.frame(20 * S, 20_100);
        assert!(grown.unpublished(), "closed with no entry added");
        assert_eq!(grown.publish().1, []);
        assert!(!grown.unpublished());
    }
}
