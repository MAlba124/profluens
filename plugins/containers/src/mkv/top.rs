//! The head of a Matroska file by the headers of its elements, the EBML header up to the first
//! Cluster. One rule for all who read it, what a size may skip and where the walk goes on past
//! damage, so none finds a head another does not.

use crate::mkv::ebml::{self, ReadError, id};
use crate::mkv::pull::UNKNOWN_MAX;
use crate::mkv::reader::{MAX_INFO, MAX_TRACKS_LEN, Scan, cluster_led, next_cluster};

/// The elements not known in a row a head is walked over by their sizes.
const MAX_HOPS: u32 = 16;

/// The octets a walk goes back over in all. Sizes that each lead to the same damage would have it
/// read the same ones again for each of them.
pub(crate) const BACK_MAX: u64 = 32 * UNKNOWN_MAX;

/// The children of an Info (RFC 9559 section 5.1.2), any may lead it.
const INFO_CHILDREN: [&[u8]; 14] = [
    id::TIMESTAMP_SCALE,
    id::DURATION,
    id::MUXING_APP,
    id::WRITING_APP,
    &[0x73, 0xA4],       // SegmentUUID
    &[0x73, 0x84],       // SegmentFilename
    &[0x3C, 0xB9, 0x23], // PrevUUID
    &[0x3C, 0x83, 0xAB], // PrevFilename
    &[0x3E, 0xB9, 0x23], // NextUUID
    &[0x3E, 0x83, 0xBB], // NextFilename
    &[0x44, 0x44],       // SegmentFamily
    &[0x69, 0x24],       // ChapterTranslate
    &[0x44, 0x61],       // DateUTC
    &[0x7B, 0xA9],       // Title
];

/// The most a master of the head holds, None for an ID that is none of one. Metadata that is not
/// read for the tracks is of any size.
fn most(element: &[u8]) -> Option<u64> {
    match element {
        name if name == id::INFO || name == id::SEEK_HEAD => Some(MAX_INFO),
        name if name == id::TRACKS => Some(MAX_TRACKS_LEN),
        name if name == id::EBML => Some(UNKNOWN_MAX),
        name if [id::CUES, id::TAGS, id::ATTACHMENTS, id::CHAPTERS].contains(&name) => {
            Some(u64::MAX)
        }
        _ => None,
    }
}

/// What stands at a place of the head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Top {
    Cluster,
    /// Entered, the next header is its first child's.
    Within,
    /// Read or passed by its size, the next header starts at `end`.
    Element {
        end: u64,
    },
    /// Nothing whose size can be taken, [`HeadWalk::scan`] finds the next element.
    Damage,
}

/// A walk of the head from its first octet. An element of the head is taken by its size, one not
/// known when it is small. Should that lead to no element, the size was damage and the next
/// element is looked for behind the start of the last known one, as `matroska_resync` of
/// FFmpeg's matroskadec.c does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeadWalk {
    /// Where the search past damage starts.
    from: u64,
    /// Where the last known element ends.
    known: u64,
    /// Elements passed since that are not known.
    hops: u32,
    /// One of them no Void, it may have been damage that led past the Info, the Tracks or the
    /// first Cluster. `from` stays until none of them can lie in it.
    doubt: bool,
    /// The Cluster they led to, 0 for none. One in them is the first when they were damage.
    led_to: u64,
    /// The octets gone back over, see [`BACK_MAX`].
    back: u64,
    segment_end: Option<u64>,
    /// The Segment was entered.
    entered: bool,
    /// Where they start, behind `from` as long as in doubt.
    info: Option<u64>,
    tracks: Option<u64>,
    /// In an Info whose size is none, its children are walked one by one.
    in_info: bool,
}

impl Default for HeadWalk {
    fn default() -> Self {
        HeadWalk::new()
    }
}

impl HeadWalk {
    pub const fn new() -> HeadWalk {
        HeadWalk {
            from: 0,
            known: 0,
            hops: 0,
            doubt: false,
            led_to: 0,
            back: 0,
            segment_end: None,
            entered: false,
            info: None,
            tracks: None,
            in_info: false,
        }
    }

    pub fn tracks(&self) -> bool {
        self.tracks.is_some()
    }

    /// The Info and the Tracks were passed, damage behind them costs no more than metadata.
    pub fn whole(&self) -> bool {
        let sure = |start: Option<u64>| start.is_some_and(|start| start < self.from);
        sure(self.info) && sure(self.tracks)
    }

    /// Where the last known element ends, all up to there is sound.
    pub fn sound(&self) -> u64 {
        self.known
    }

    /// Whether elements not known were passed that nothing yet proved sound.
    pub fn unsure(&self) -> bool {
        self.hops > 0 || self.doubt
    }

    /// Whether the first Cluster at `at` is another than the one elements not known led to, they
    /// were damage then.
    pub fn misled(&self, at: u64) -> bool {
        self.led_to != 0 && at != self.led_to
    }

    /// Whether what [`HeadWalk::take`] told of `at` as damage is a Cluster such elements led to.
    pub fn led_to(&self, at: u64) -> bool {
        self.led_to != 0 && at == self.led_to
    }

    /// Where a search past damage starts, nothing ahead of it is looked at again.
    pub fn from(&self) -> u64 {
        self.from
    }

    pub(crate) fn in_info(&self) -> bool {
        self.in_info
    }

    /// The end of a sized Segment, None once damage or an element past it shows it wrong.
    pub(crate) fn segment_end(&self) -> Option<u64> {
        self.segment_end
    }

    fn trust(&mut self, from: u64, end: u64) {
        (self.from, self.known, self.hops) = (from, end, 0);
    }

    /// The Info whose body starts at `data` has no size to read it by, its children have.
    fn enter_info(&mut self, at: u64, data: u64) {
        (self.info, self.in_info) = (Some(at), true);
        self.trust(data, data);
    }

    /// Takes the element `name` at `at`, its body of `size` from `data` on.
    pub fn take(&mut self, name: &[u8], size: Option<u64>, at: u64, data: u64) -> Top {
        if name == id::CLUSTER {
            if self.doubt {
                self.led_to = at;
                return Top::Damage;
            }
            self.segment_end = self.segment_end.filter(|&end| at < end);
            return Top::Cluster;
        }
        if name == id::SIMPLE_BLOCK || name == id::BLOCK_GROUP {
            // blocks in no Cluster, behind an Info and Tracks damage that looks like one
            return match self.hops == 0 && self.tracks.is_some() && self.info.is_none() {
                true => Top::Cluster,
                false => Top::Damage,
            };
        }
        let end = size.and_then(|size| data.checked_add(size));
        if name == id::SEGMENT {
            self.segment_end = self.segment_end.filter(|&end| at < end).or(end);
            (self.entered, self.in_info) = (true, false);
            self.trust(data, data);
            return Top::Within;
        }
        let past = |end: u64| self.segment_end.is_some_and(|bound| end > bound);
        let Some(most) = most(name) else { return self.hop(name, size, at, end) };
        self.in_info = false;
        let Some(end) = end.filter(|&end| end - data <= most) else {
            if name == id::INFO {
                self.enter_info(at, data);
                return Top::Within;
            }
            return Top::Damage;
        };
        if past(end) {
            if most == u64::MAX {
                return Top::Damage;
            }
            // the size of the Segment is the wrong one
            self.segment_end = None;
        }
        let whole = self.whole();
        if name == id::INFO {
            self.info = Some(at);
        }
        if name == id::TRACKS {
            self.tracks = Some(at);
        }
        let both = self.info.is_some() && self.tracks.is_some();
        let led = self.hops == 0 && both && !whole;
        self.doubt &= !led && end - self.from <= 2 * UNKNOWN_MAX;
        let from = match name != id::TRACKS && end - at <= UNKNOWN_MAX {
            _ if self.doubt => self.from,
            true => at + 1,
            false => end,
        };
        self.trust(from, end);
        Top::Element { end }
    }

    /// An element that is none of the head's masters.
    fn hop(&mut self, name: &[u8], size: Option<u64>, at: u64, end: Option<u64>) -> Top {
        let within = |end: &u64| self.segment_end.is_none_or(|bound| *end <= bound);
        let (Some(size), Some(end)) = (size, end.filter(within)) else { return Top::Damage };
        if self.in_info && size <= UNKNOWN_MAX && INFO_CHILDREN.contains(&name) {
            self.trust(at + 1, end);
            return Top::Element { end };
        }
        if size > UNKNOWN_MAX {
            // what an editor left of fonts it took out
            if name == id::VOID && self.whole() && !self.unsure() {
                self.trust(end, end);
                return Top::Element { end };
            }
            return Top::Damage;
        }
        self.hops += 1;
        let far = end.saturating_sub(self.from) > 2 * UNKNOWN_MAX;
        if self.hops > MAX_HOPS || far || (name == id::CRC_32 && size != 4) {
            return Top::Damage;
        }
        // damage that adds up to an element leaves the Segment longer than its size
        if name != id::VOID && name != id::CRC_32 {
            (self.segment_end, self.doubt) = (None, true);
        }
        Top::Element { end }
    }

    /// The walk met damage at `at`, which is not looked at again.
    pub fn damaged(&mut self, at: u64) {
        // the bodies up to the last end were read too
        self.back = self.back.saturating_add(at.max(self.known).saturating_sub(self.from));
        if self.from == at {
            self.from = at + 1;
        } else if self.back > BACK_MAX {
            self.from = self.from.max(at);
        }
        let from = self.from;
        self.info = self.info.filter(|&start| start < from);
        self.tracks = self.tracks.filter(|&start| start < from);
    }

    /// The next element past damage in `data`, the next Cluster once the head is whole. `data`
    /// starts at `base` in the file and ends with it when `ended`. An offset into `data`.
    pub fn scan(&self, data: &[u8], base: u64, ended: bool) -> Scan {
        let mut from = usize::try_from(self.from.saturating_sub(base)).unwrap_or(usize::MAX);
        if self.whole() {
            return next_cluster(data, from, ended);
        }
        let master = |four: &[u8]| {
            most(four).is_some() || four == id::CLUSTER || (!self.entered && four == id::SEGMENT)
        };
        // each such ID begins with one of 0x10 to 0x1F
        let may = |four: &[u8]| four[0] & 0xF0 == 0x10 && master(four);
        while let Some(rel) = data.get(from..).and_then(|hay| hay.windows(4).position(may)) {
            let at = from + rel;
            match self.led(data, base, at) {
                Some(true) => return Scan::Found(at),
                None if !ended => return Scan::Wait(at),
                _ => from = at + 1,
            }
        }
        // the last three octets may begin an ID
        Scan::Wait(from.max(data.len().saturating_sub(3)))
    }

    /// The scan ended at `at`, with an element there when `found`.
    pub fn scanned(&mut self, at: u64, found: bool) {
        self.from = at;
        if found {
            // none of the sizes up to here can be relied on
            (self.segment_end, self.known, self.hops) = (None, at, 0);
            (self.doubt, self.in_info) = (false, false);
        }
    }

    /// Whether the header at `at` leads with a child such an element has, a SeekHead holds the IDs
    /// of others. None while the octets run out.
    fn led(&self, data: &[u8], base: u64, at: usize) -> Option<bool> {
        if data[at..].starts_with(id::CLUSTER) {
            return cluster_led(data, at);
        }
        let read = |at| match ebml::read_element_header(data, at) {
            Ok(header) => Some(Some(header)),
            Err(ReadError::Incomplete) => None,
            Err(_) => Some(None),
        };
        let Some(master) = read(at)? else { return Some(false) };
        let end = master.size.and_then(|size| size.checked_add(master.data_start as u64));
        let sound = match (most(master.id), end) {
            (Some(u64::MAX), Some(end)) => {
                self.segment_end.is_none_or(|bound| base.saturating_add(end) <= bound)
            }
            (Some(_), _) if master.id == id::INFO => true,
            (Some(most), Some(end)) => end - master.data_start as u64 <= most,
            (None, _) => true,
            (Some(_), None) => false,
        };
        if !sound {
            return Some(false);
        }
        let mut child = master.data_start;
        // a CRC-32 and a Void may be ahead of any
        for _ in 0..3 {
            let Some(header) = read(child)? else { return Some(false) };
            let next = header.size.and_then(|size| size.checked_add(header.data_start as u64));
            let Some(next) = next.filter(|next| end.is_none_or(|end| *next <= end)) else {
                return Some(false);
            };
            let filler = header.id == id::VOID || header.id == id::CRC_32;
            if !filler || next - child as u64 > 64 {
                return Some(leads(master.id, header.id));
            }
            child = usize::try_from(next).ok()?;
        }
        Some(false)
    }
}

/// Whether `child` is one of `master`'s.
fn leads(master: &[u8], child: &[u8]) -> bool {
    match master {
        name if name == id::INFO => INFO_CHILDREN.contains(&child),
        name if name == id::TRACKS => child == id::TRACK_ENTRY,
        name if name == id::SEEK_HEAD => child == id::SEEK,
        name if name == id::TAGS => child == id::TAG,
        name if name == id::ATTACHMENTS => child == id::ATTACHED_FILE,
        name if name == id::CHAPTERS => child == id::EDITION_ENTRY,
        name if name == id::CUES => child == id::CUE_POINT,
        name if name == id::SEGMENT => most(child).is_some() || child == id::CLUSTER,
        _ => false,
    }
}

/// An element of a head held in memory.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Head<'a> {
    pub(crate) id: &'a [u8],
    pub(crate) at: usize,
    pub(crate) data_start: usize,
    /// None for one entered and for one the octets end in.
    pub(crate) body: Option<&'a [u8]>,
}

/// The elements of the head at the start of `data`, up to the first Cluster or the damage behind
/// the Tracks.
pub(crate) struct Heads<'a> {
    data: &'a [u8],
    at: usize,
    walk: HeadWalk,
    cluster: Option<usize>,
}

impl<'a> Heads<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Heads<'a> {
        Heads { data, at: 0, walk: HeadWalk::new(), cluster: None }
    }

    pub(crate) fn walk(&self) -> &HeadWalk {
        &self.walk
    }

    /// The first Cluster once the elements ran out.
    pub(crate) fn cluster(&self) -> Option<usize> {
        self.cluster
    }

    /// Goes on behind damage, false when nothing more is there.
    fn resumed(&mut self) -> bool {
        self.walk.damaged(self.at as u64);
        let whole = self.walk.whole();
        let (at, found) = match self.walk.scan(self.data, 0, true) {
            Scan::Found(at) => (at, true),
            Scan::Wait(at) => (at, false),
        };
        if whole {
            self.walk.segment_end = None;
            self.cluster = found.then_some(at);
            return false;
        }
        self.walk.scanned(at as u64, found);
        self.at = at;
        found
    }
}

impl<'a> Iterator for Heads<'a> {
    type Item = Head<'a>;

    fn next(&mut self) -> Option<Head<'a>> {
        loop {
            let header = match ebml::read_element_header(self.data, self.at) {
                Ok(header) => header,
                // the head ends here
                Err(ReadError::Incomplete) if self.walk.whole() && !self.walk.unsure() => {
                    return None;
                }
                Err(_) if self.resumed() => continue,
                Err(_) => return None,
            };
            let (at, data_start) = (self.at, header.data_start);
            let end = match self.walk.take(header.id, header.size, at as u64, data_start as u64) {
                Top::Cluster => {
                    self.cluster = Some(at);
                    return None;
                }
                Top::Within => None,
                Top::Element { end } => Some(usize::try_from(end).unwrap_or(usize::MAX)),
                Top::Damage if self.resumed() => continue,
                Top::Damage => return None,
            };
            self.at = end.unwrap_or(data_start);
            let body = end.and_then(|end| self.data.get(data_start..end));
            return Some(Head { id: header.id, at, data_start, body });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tiny Tags whose sizes all lead to one place. From there a run of elements not known leads to
    /// damage, or the body of each spans the rest. Each had all of it read again.
    #[test]
    fn sizes_that_lead_to_one_damage_do_not_have_it_read_for_each() {
        const MASTERS: usize = 3000;
        let sized = |name: &[u8], size: usize| {
            let size = (size as u32 | 0x1000_0000).to_be_bytes();
            [name, &size].concat()
        };
        for (what, spans) in [("elements", false), ("bodies", true)] {
            let mut film = sized(id::EBML, 0);
            film.extend([id::SEGMENT, &[0xFF]].concat());
            for _ in 0..4 {
                let (behind, run) = (film.len() + MASTERS * 11, 56_000 - MASTERS * 11);
                let end = behind + if spans { run } else { 0 };
                for _ in 0..MASTERS {
                    film.extend(sized(id::TAGS, end - film.len() - 8));
                    film.extend([id::TAG, &[0x80]].concat());
                }
                film.extend([0x81, 0x80].repeat(run / 2));
                film.push(0);
            }
            film.extend(sized(id::INFO, 0));
            film.extend([&sized(id::TRACKS, 3)[..], id::TRACK_ENTRY, &[0x80]].concat());
            let (mut read, mut names) = (0, Vec::new());
            for head in Heads::new(&film) {
                read += head.body.map_or(0, <[u8]>::len) + 2;
                names.push(head.id);
            }
            assert!(names.contains(&id::TRACKS), "{what}, the Tracks are found");
            let most = BACK_MAX as usize + 3 * film.len();
            assert!(read < most, "{what}, {read} octets read of {}", film.len());
        }
    }
}
