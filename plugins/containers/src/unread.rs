//! The stretches a grown index jumped over, as `Index::unread` states them.

use profluens_core::pipeline::IndexEntry;

pub(crate) struct Unread {
    /// Ascending times of the entries the stretch before was not read.
    times: Vec<u64>,
    /// The byte the read came on from, `None` for the next keyframe's where it is unknown.
    from: Option<u64>,
    /// A stretch not read was read since the last publication.
    closed: bool,
}

impl Unread {
    // An empty Vec allocates nothing.
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn new() -> Self {
        Unread { times: Vec::new(), from: Some(0), closed: false }
    }

    /// Reading goes on at `to`, `None` for a byte not known or past a keyframe left out.
    pub(crate) fn jump(&mut self, to: Option<u64>) {
        self.from = to;
    }

    /// The entries went, what was read before is not known.
    pub(crate) fn clear(&mut self) {
        self.times.clear();
        (self.from, self.closed) = (None, false);
    }

    /// The entries from `time_ns` on went.
    #[cfg(feature = "ts_demux")]
    pub(crate) fn forget(&mut self, time_ns: u64) {
        self.times.truncate(self.times.partition_point(|&time| time < time_ns));
    }

    /// The keyframe at `time_ns` and `byte` is read as entry `at` of `entries` or goes in there.
    pub(crate) fn read(&mut self, entries: &[IndexEntry], at: usize, time_ns: u64, byte: u64) {
        let from = *self.from.get_or_insert(byte);
        let on = at.checked_sub(1).map_or(from == 0, |n| from <= entries[n].byte);
        let next = entries.get(at);
        match self.times.binary_search(&time_ns) {
            Ok(n) if on => {
                self.times.remove(n);
                self.closed = true;
            }
            // a stretch read whole holds the keyframes inside it
            Err(n) if !on && next.is_none_or(|e| self.before(e)) => self.times.insert(n, time_ns),
            _ => {}
        }
    }

    /// Whether the stretch before `entry` was not read.
    pub(crate) fn before(&self, entry: &IndexEntry) -> bool {
        self.times.binary_search(&entry.time_ns).is_ok()
    }

    /// Whether a stretch was closed since the last publication.
    pub(crate) fn closed(&self) -> bool {
        self.closed
    }

    /// The times for the index, counted as published.
    // Cold path, one copy per publication.
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn publish(&mut self) -> Vec<u64> {
        self.closed = false;
        self.times.clone()
    }
}

#[cfg(test)]
// Fixtures are built on the heap.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    struct Rig {
        entries: Vec<IndexEntry>,
        unread: Unread,
    }

    impl Rig {
        fn new() -> Rig {
            Rig { entries: Vec::new(), unread: Unread::new() }
        }

        /// A keyframe at every one of `times`, at a hundred times its time.
        fn keys(&mut self, times: &[u64]) -> &[u64] {
            for &time in times {
                let at = self.entries.partition_point(|e| e.time_ns < time);
                self.unread.read(&self.entries, at, time, time * 100);
                if self.entries.get(at).is_none_or(|e| e.time_ns != time) {
                    self.entries.insert(at, IndexEntry::key(time, time * 100));
                }
            }
            &self.unread.times
        }
    }

    #[test]
    fn a_jump_leaves_the_stretch_it_skipped_unread_until_it_is_read() {
        let mut rig = Rig::new();
        assert_eq!(rig.keys(&[1, 2]), []);
        rig.unread.jump(Some(850));
        assert_eq!(rig.keys(&[9, 10]), [9]);
        rig.unread.jump(Some(450));
        assert_eq!(rig.keys(&[5, 6]), [5, 9]);
        rig.unread.jump(Some(850));
        assert_eq!(rig.keys(&[9, 10]), [5, 9], "read again from ahead of it");
        assert!(!rig.unread.closed());
        rig.unread.jump(Some(600));
        assert_eq!(rig.keys(&[7, 8, 9]), [5]);
        assert!(rig.unread.closed());
        assert_eq!(rig.unread.publish(), [5]);
        assert!(!rig.unread.closed());
        rig.unread.jump(Some(200));
        assert_eq!(rig.keys(&[3, 4, 5]), []);
    }

    #[test]
    fn a_jump_to_a_byte_not_known_counts_from_the_keyframe_found() {
        let mut rig = Rig::new();
        rig.keys(&[1, 2]);
        rig.unread.jump(None);
        assert_eq!(rig.keys(&[4, 5]), [4]);
        rig.unread.jump(None);
        assert_eq!(rig.keys(&[2, 3, 4]), [], "on from one known");
    }

    #[test]
    fn a_first_keyframe_read_from_past_the_start_has_the_head_unread() {
        let mut rig = Rig::new();
        rig.unread.jump(Some(300));
        assert_eq!(rig.keys(&[4]), [4]);
        rig.unread.jump(Some(0));
        assert_eq!(rig.keys(&[1, 4]), []);
        rig.unread.clear();
        rig.entries.clear();
        assert_eq!(rig.keys(&[4]), [4], "nothing known of what was read ahead of a clear");
    }

    #[test]
    fn a_keyframe_inside_a_stretch_read_whole_leaves_none_unread() {
        let mut rig = Rig::new();
        rig.keys(&[1, 9]);
        rig.unread.jump(Some(450));
        assert_eq!(rig.keys(&[5]), []);
    }
}
