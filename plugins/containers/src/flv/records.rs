//! The configuration records a track read and where, so a seek decodes with the one in force
//! at its target.

/// Records past either are not kept, a file of any use has a few.
const MARKS_MAX: usize = 1024;
const BYTES_MAX: usize = 1 << 20;

#[derive(Clone, Copy)]
struct Mark {
    pos: u64,
    from: usize,
    to: usize,
}

#[derive(Default)]
pub(super) struct Records {
    bytes: Vec<u8>,
    /// Ascending positions.
    marks: Vec<Mark>,
    /// All since a mark was read, so the same record again needs none.
    followed: bool,
}

impl Records {
    /// `record` was read at `pos`, `again` where it is the one in force.
    pub(super) fn read(&mut self, pos: u64, record: &[u8], again: bool) {
        if again && self.followed {
            return;
        }
        let at = self.marks.partition_point(|mark| mark.pos < pos);
        self.followed =
            self.marks.get(at).is_some_and(|mark| mark.pos == pos) || self.insert(at, pos, record);
    }

    fn insert(&mut self, at: usize, pos: u64, record: &[u8]) -> bool {
        if self.marks.len() == MARKS_MAX {
            return false;
        }
        let same = self.marks.iter().rev().find(|mark| &self.bytes[mark.from..mark.to] == record);
        let (from, to) = match same {
            Some(mark) => (mark.from, mark.to),
            None if self.bytes.len() + record.len() > BYTES_MAX => return false,
            None => {
                let from = self.bytes.len();
                self.bytes.extend_from_slice(record);
                (from, self.bytes.len())
            }
        };
        self.marks.insert(at, Mark { pos, from, to });
        true
    }

    /// Reading goes on at `pos`, under the last record before it or the first of the file.
    pub(super) fn jump(&mut self, pos: u64) -> Option<&[u8]> {
        self.followed = false;
        let after = self.marks.partition_point(|mark| mark.pos < pos);
        let mark = self.marks.get(after.saturating_sub(1))?;
        Some(&self.bytes[mark.from..mark.to])
    }

    /// Reading goes on somewhere unknown.
    pub(super) fn lose(&mut self) {
        self.followed = false;
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]

    use super::*;

    #[test]
    fn a_jump_takes_the_last_record_before_it() {
        let mut sut = Records::default();
        assert_eq!(sut.jump(5), None);
        for (pos, record, again) in
            [(10, b"a", false), (20, b"a", true), (50, b"b", false), (70, b"a", false)]
        {
            sut.read(pos, record, again);
        }
        assert_eq!((sut.marks.len(), sut.bytes.len()), (3, 2), "repeats take no room");
        for (pos, record) in [(0, b"a"), (50, b"a"), (51, b"b"), (70, b"b"), (71, b"a")] {
            assert_eq!(sut.jump(pos), Some(&record[..]), "{pos}");
        }
    }

    #[test]
    fn a_record_read_again_behind_a_jump_is_kept_for_a_change_found_before_it() {
        let mut sut = Records::default();
        sut.read(10, b"a", false);
        sut.jump(80);
        sut.read(90, b"a", true);
        sut.jump(20);
        sut.read(50, b"b", false);

        assert_eq!(sut.jump(60), Some(&b"b"[..]));
        assert_eq!(sut.jump(100), Some(&b"a"[..]));
    }

    #[test]
    fn a_file_of_nothing_but_new_records_takes_bounded_room() {
        let mut sut = Records::default();
        for pos in 0..5000u64 {
            sut.read(pos, &pos.to_be_bytes(), false);
        }
        assert_eq!(sut.marks.len(), MARKS_MAX);
        let mut sut = Records::default();
        for pos in 0..100u64 {
            sut.read(pos, &vec![pos as u8; 64 << 10], false);
        }
        assert_eq!(sut.bytes.len(), BYTES_MAX);
    }
}
