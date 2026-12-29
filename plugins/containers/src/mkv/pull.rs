//! The range-pulled walk of a Matroska stream. Blocks in a window are sliced out of it, an unlaced
//! block past it is joined from the windows of the chain after it and a read of any rest, and
//! unread elements are walked past.

use std::collections::VecDeque;

use profluens_core::memory::{Memory, SIZED_TOP};

use crate::mkv::ebml::{self, ReadError, id};
use crate::mkv::reader::{
    DEFAULT_TIMESTAMP_SCALE, MAX_HELD_ELEMENT, Stated, Track, block_addition, block_frames,
    block_group_parts, block_pts_ns, cluster_led, cluster_tick, find_subslice, lace_stamp,
    parse_block_header, parse_info, parsed_max,
};

/// The first window after a start or a seek, so the first frames wait on no more.
pub(crate) const WINDOW: u32 = 16 << 10;
/// Each window doubles the last up to here. A seek on a disk costs about the time it reads 1 to 2
/// MiB, so a read this size spends at least half the disk's time reading, and [`AHEAD`] of them
/// stay under the bytes a demuxer keeps asked.
const WINDOW_MAX: u32 = 2 << 20;
/// The stream time a window holds at most once the rate is known, never under [`PACED_MIN`].
pub(crate) const WINDOW_TIME: u64 = 1_000_000_000;
/// A slow stream still reads in pieces a disk shared with other readers does not seek for each.
const PACED_MIN: u32 = 256 << 10;
/// Windows asked past the one walked, so the disk reads on while the walk parses.
pub(crate) const AHEAD: usize = 2;
/// A jump past the asked bytes shorter than this is read through. Reading it costs a disk about
/// what the seek would, and the kernel's readahead stays on a sequential stream.
pub(crate) const SKIP_MIN: u64 = 1 << 20;

/// Octets read at a block's declared end past the pool's sized budget, its last one, the head
/// of an element after it and a SimpleBlock's track number.
pub(crate) const PROBE: u32 = 1 + 12 + 8;

/// What may follow a block inside its Cluster (RFC 9559 section 5.1.3), SimpleBlock, BlockGroup,
/// EncryptedBlock, Void, Position and PrevSize. CRC-32 is a first child and Timestamp should be,
/// SilentTracks is left out.
const IN_CLUSTER: [&[u8]; 6] =
    [id::SIMPLE_BLOCK, id::BLOCK_GROUP, &[0xAF], id::VOID, id::POSITION, id::PREV_SIZE];
/// Of those the uints, 8 octets at most.
const IN_CLUSTER_UINTS: [&[u8]; 2] = [id::POSITION, id::PREV_SIZE];
/// What may follow a Cluster in its Segment (RFC 9559 section 5.1), CRC-32 being a first child.
const AFTER_CLUSTER: [&[u8]; 9] = [
    id::CLUSTER,
    id::CUES,
    id::TAGS,
    id::CHAPTERS,
    id::ATTACHMENTS,
    id::SEEK_HEAD,
    id::INFO,
    id::TRACKS,
    id::VOID,
];
/// What follows the end of a Segment, a chained one.
const AFTER_SEGMENT: [&[u8]; 2] = [id::EBML, id::SEGMENT];

/// What the walk passes unread at Segment or Cluster level (RFC 9559 section 5.1), the raw ones
/// CRC-32, Position, PrevSize, SilentTracks and EncryptedBlock, and a chained Segment's EBML head.
pub(crate) const PASSED: [&[u8]; 13] = [
    id::SEEK_HEAD,
    id::TRACKS,
    id::CUES,
    id::ATTACHMENTS,
    id::CHAPTERS,
    id::TAGS,
    id::VOID,
    &[0xBF],
    &[0xA7],
    &[0xAB],
    &[0x58, 0x54],
    &[0xAF],
    id::EBML,
];

/// The most an element not known holds to be skipped where no sized Cluster bounds it. Damage
/// taken for one then costs little more than the scan for the next Cluster.
pub(crate) const UNKNOWN_MAX: u64 = 64 << 10;

/// Whether `after`, the octets past an element ending at `at`, are the end of the file or start an
/// element that may follow it and ends within `(cluster_end, segment_end)`, a SimpleBlock of one
/// of `tracks`. `eof` when the file ends within them.
fn followed(
    after: &[u8],
    eof: bool,
    at: u64,
    (cluster_end, segment_end): (Option<u64>, Option<u64>),
    tracks: &[Track],
) -> bool {
    // the block's last octet is there, a file cut in what follows ends with it
    let (id, id_len) = match ebml::read_id(after, 0) {
        Ok(read) => read,
        Err(ReadError::Incomplete) => return eof,
        Err(_) => return false,
    };
    let child = IN_CLUSTER.contains(&id);
    // in a sized Cluster only its children, in an unknown-size one what follows it too
    let chained = segment_end.is_none() && AFTER_SEGMENT.contains(&id);
    let sibling = cluster_end.is_none() && (AFTER_CLUSTER.contains(&id) || chained);
    if !child && !sibling {
        return false;
    }
    let (size, size_len) = match ebml::read_size(after, id_len) {
        Ok(read) => read,
        Err(ReadError::Incomplete) => return eof,
        Err(_) => return false,
    };
    let Some(size) = size else {
        return id == id::CLUSTER || id == id::SEGMENT;
    };
    if IN_CLUSTER_UINTS.contains(&id) && size > 8 {
        return false;
    }
    let ends = (at + (id_len + size_len) as u64).checked_add(size);
    let within =
        |bound: Option<u64>| bound.is_none_or(|bound| ends.is_some_and(|end| end <= bound));
    if !within(segment_end) || !within(cluster_end) {
        return false;
    }
    if id != id::SIMPLE_BLOCK {
        return true;
    }
    match ebml::read_vint(after, id_len + size_len) {
        Ok((track, track_len, _)) => {
            let known = tracks.is_empty() || tracks.iter().any(|kept| kept.track_number == track);
            known && size >= track_len as u64 + 3
        }
        Err(ReadError::Incomplete) => eof,
        Err(_) => false,
    }
}

/// What a Cluster past the end of its Segment tells.
pub(crate) const SHORT_SEGMENT: ReadError = ReadError::Malformed("a Cluster runs past its Segment");

/// Whether the Cluster at `at` shows the Segment's size too small, as a writer leaves it that did
/// not come back to it. FFmpeg's matroska_resync takes the Segment for one of no size then.
pub(crate) fn past_segment(at: u64, cluster_end: Option<u64>, segment_end: Option<u64>) -> bool {
    segment_end.is_some_and(|end| at >= end || cluster_end.is_some_and(|cluster| cluster > end))
}

/// Whether a Cluster led by its Timestamp lies in `body`, what an element not known holds of at
/// most [`UNKNOWN_MAX`]. Its ID is then a damaged one, as a rule that of the Cluster before.
pub(crate) fn holds_cluster(body: &[u8]) -> bool {
    let mut from = 0;
    while let Some(at) = find_subslice(&body[from..], id::CLUSTER).map(|at| from + at) {
        // the least a Timestamp takes
        let sized = ebml::read_size(body, at + id::CLUSTER.len());
        let sound = sized.is_ok_and(|(size, _)| size.is_none_or(|size| size >= 2));
        if sound && cluster_led(body, at) == Some(true) {
            return true;
        }
        from = at + 1;
    }
    false
}

/// [`followed`] for an element not known, which may also lie ahead of its Cluster's Timestamp.
pub(crate) fn known_after(
    after: &[u8],
    eof: bool,
    at: u64,
    bounds: (Option<u64>, Option<u64>),
    tracks: &[Track],
) -> bool {
    let Some(timestamp) = after.strip_prefix(id::TIMESTAMP) else {
        return followed(after, eof, at, bounds, tracks);
    };
    match ebml::read_size(timestamp, 0) {
        Ok((size, _)) => size.is_some_and(|size| size <= 8),
        Err(error) => eof && error == ReadError::Incomplete,
    }
}

/// A block past the pool's sized budget or an element not known, probed at its declared end.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Vetted {
    /// What may follow it, see [`followed`] and [`known_after`].
    unknown: bool,
    /// Where it starts.
    at: u64,
    /// Where it ends.
    end: u64,
    /// Whether its last octet is there with an end or an element that may follow after it,
    /// None while the probe is out.
    sound: Option<bool>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Step {
    Window {
        offset: u64,
        len: u32,
        whole: Option<u64>,
    },
    Skip {
        to: u64,
    },
    /// The [`PROBE`] octets from `offset`, the one before the declared end of a block past the
    /// pool's sized budget, read before the block is.
    Probe {
        offset: u64,
    },
    Block {
        from: u64,
        to: u64,
        next: u64,
        keyframe: Option<bool>,
        duration_ns: Option<u64>,
        additions: Option<(u64, u64)>,
        discard_ns: u64,
    },
    Frame {
        offset: u64,
        len: u32,
        track: u64,
        pts_ns: u64,
        early: bool,
        keyframe: bool,
        to: u64,
    },
    End,
}

pub(crate) struct Window {
    pub(crate) base: u64,
    pub(crate) mem: Memory,
    pub(crate) eof: bool,
}

pub(crate) struct Walk {
    pub(crate) pos: u64,
    pub(crate) resync: bool,
    pub(crate) cluster_base_tick: i64,
    pub(crate) scale: u64,
    scale_stated: Stated<u64>,
    pub(crate) duration_ns: Option<u64>,
    /// The next window's size, from [`WINDOW`] at a restart, kept across frames.
    pub(crate) window: u32,
    pub(crate) cap: u32,
    pub(crate) most: u32,
    pub(crate) cluster_at: Option<u64>,
    /// The Cluster the walk is in.
    pub(crate) cluster: u64,
    /// Where its children start.
    pub(crate) cluster_data: u64,
    cluster_end: Option<u64>,
    /// End of the sized Segment the walk is in, past which no element of it runs. None ahead of
    /// its header, a Void or an element not known may lie there and the Segment follow it.
    pub(crate) end: Option<u64>,
    /// The end of the first Segment as the head states it, known ahead of its header.
    pub(crate) head_end: Option<u64>,
    /// Where the head ends that was read ahead of the walk and is not walked again, 0 for none.
    pub(crate) head_len: u64,
    /// The last damage walked past since asked, the walk resynced after it.
    pub(crate) damage: Option<ReadError>,
    /// Where that damage was.
    pub(crate) damage_at: u64,
    /// The least the next ask reads, once. A seek's first read holds the keyframe with it.
    pub(crate) lead: u32,
    /// Bytes were passed unread scanning for a Cluster since asked.
    pub(crate) skipped: bool,
    vetted: Option<Vetted>,
    /// The element being walked past whose end is not read yet.
    claim: Option<(u64, u64)>,
    /// The start of one that claimed more than the file holds, scanned for a Cluster in it.
    doubt: Option<u64>,
    /// How many did since the restart.
    doubts: u8,
    /// The walk starts behind the Clusters of the first Segment and ends unless the head or
    /// Segment of another file comes before anything but what [`PASSED`] names.
    pub(crate) behind: bool,
}

/// The most elements claiming more than the file holds a walk goes back into. Each costs a read
/// at its end and one at its start, a file made of them would be read many times over.
const DOUBTS: u8 = 8;

impl Walk {
    pub(crate) fn new() -> Walk {
        let (pos, resync, cluster_base_tick, scale, duration_ns) = (0, false, 0, 1_000_000, None);
        let (window, most, cluster_at) = (WINDOW, WINDOW_MAX, None);
        Walk {
            pos,
            resync,
            cluster_base_tick,
            scale,
            scale_stated: Stated::new(),
            duration_ns,
            window,
            cap: most,
            most,
            cluster_at,
            cluster: 0,
            cluster_data: 0,
            cluster_end: None,
            end: None,
            head_end: None,
            head_len: 0,
            damage: None,
            damage_at: 0,
            lead: 0,
            skipped: false,
            vetted: None,
            claim: None,
            doubt: None,
            doubts: 0,
            behind: false,
        }
    }

    pub(crate) fn restart(&mut self, pos: u64, resync: bool) {
        (self.pos, self.resync, self.cluster_base_tick, self.window) = (pos, resync, 0, WINDOW);
        (self.cluster_at, self.cluster_end, self.vetted) = (None, None, None);
        // from the start of the file its header says, past it another Segment does
        self.end = self.head_end.filter(|&end| pos > 0 && pos < end);
        (self.claim, self.doubt, self.doubts, self.behind) = (None, None, 0, false);
        self.scale_stated.go(&mut self.scale, pos);
    }

    /// Starts over at `pos`, past the last Cluster of the Segment, for a file joined behind it.
    pub(crate) fn restart_behind(&mut self, pos: u64) {
        self.restart(pos, false);
        self.behind = true;
    }

    /// Damage at `pos` is noted and the walk scans on from the next octet for a Cluster.
    fn lost(&mut self, e: ReadError) -> Step {
        (self.damage, self.damage_at, self.skipped) = (Some(e), self.pos, true);
        (self.resync, self.cluster_end) = (true, None);
        Step::Skip { to: self.pos + 1 }
    }

    /// The file ends here. One cut in an element ends with it, unless a Cluster lies in what that
    /// claims, then it is damage and read past.
    fn ended(&mut self, win: &Window) -> Step {
        let Some((from, to)) = self.claim.filter(|_| self.doubts < DOUBTS) else {
            return Step::End;
        };
        // a window of nothing starts at the end or past it, the element's last octet tells
        let whole = match win.mem.len() {
            0 => self.vet(to, false),
            len => Some(to <= win.base + len as u64),
        };
        match whole {
            None => return Step::Probe { offset: to - 1 },
            Some(true) => return Step::End,
            Some(false) => {}
        }
        (self.claim, self.doubt, self.resync) = (None, Some(from), true);
        self.doubts += 1;
        (self.cluster_end, self.window) = (None, WINDOW);
        Step::Skip { to: from + 1 }
    }

    /// A body that does not parse costs its element alone.
    fn spoilt(&mut self, e: ReadError, to: u64) -> Step {
        (self.damage, self.damage_at) = (Some(e), self.pos);
        Step::Skip { to }
    }

    pub(crate) fn set_cap(&mut self, cap: u32) {
        (self.cap, self.most) = (cap, cap);
    }

    pub(crate) fn pace(&mut self, bits_per_second: u64) {
        let bytes = u128::from(bits_per_second) * u128::from(WINDOW_TIME) / 8_000_000_000;
        self.most = (bytes.min(u128::from(self.cap)) as u32).max(PACED_MIN.min(self.cap));
    }

    fn next_len(&self) -> u32 {
        self.window.min(self.most)
    }

    /// A frame past the window grows it to hold the next one like it.
    pub(crate) fn fit(&mut self, len: u32) {
        self.window = self.window.max(len.min(WINDOW_MAX));
    }

    fn grow(&mut self) {
        self.window = self.window.saturating_mul(2).min(WINDOW_MAX);
    }

    fn ask(&mut self, offset: u64, whole: Option<u64>, need: u64) -> Step {
        let lead = std::mem::take(&mut self.lead).min(self.cap) as u64;
        let len = need.max(self.window.min(self.most) as u64).max(lead).min(u32::MAX as u64) as u32;
        Step::Window { offset, len, whole }
    }

    pub(crate) fn next(&mut self, win: Option<&Window>, tracks: &[Track]) -> Step {
        let Some(win) = win else {
            return self.ask(self.pos, None, 0);
        };
        let data = win.mem.data();
        let end = win.base + data.len() as u64;
        if self.pos < win.base || self.pos >= end {
            if win.eof && self.pos >= end {
                return self.ended(win);
            }
            return self.ask(self.pos, None, 0);
        }
        let at = (self.pos - win.base) as usize;
        if self.resync {
            return self.resync_in(win, at);
        }
        if self.cluster_end.is_some_and(|c| self.pos >= c) {
            self.cluster_end = None;
        }
        let header = match ebml::read_element_header(data, at) {
            Ok(h) => h,
            Err(ReadError::Incomplete) if win.eof => return Step::End,
            Err(ReadError::Incomplete) => return self.ask(self.pos, None, 0),
            Err(_) if self.behind => return Step::End,
            Err(e) => return self.lost(e),
        };
        self.claim = None;
        if self.pos < self.head_len {
            self.end = self.head_end;
            return Step::Skip { to: self.head_len };
        }
        let id = header.id;
        if self.behind {
            // a Segment may follow without a head of its own
            self.behind = id != id::EBML && id != id::SEGMENT;
            if self.behind && !PASSED.contains(&id) {
                return Step::End;
            }
        }
        let data_start = win.base + header.data_start as u64;
        // the head of another file behind this one, whatever the sizes before it still claim
        if id == id::EBML {
            (self.cluster_end, self.end) = (None, None);
        }
        if id == id::SEGMENT {
            // one inside a sized Segment ends with it, as a pushed read takes it
            let sized = || header.size.map(|size| data_start.saturating_add(size));
            self.end = self.end.filter(|&end| self.pos < end).or_else(sized);
            self.cluster_end = None;
            return Step::Skip { to: data_start };
        }
        if id == id::CLUSTER {
            (self.cluster_base_tick, self.cluster_at) = (0, Some(self.pos));
            (self.cluster, self.cluster_data) = (self.pos, data_start);
            self.cluster_end = header.size.map(|size| data_start.saturating_add(size));
            if past_segment(self.pos, self.cluster_end, self.end) {
                self.end = None;
                (self.damage, self.damage_at) = (Some(SHORT_SEGMENT), self.pos);
            }
            return Step::Skip { to: data_start };
        }
        let Some(size) = header.size else {
            return self.lost(ReadError::Malformed("unexpected unknown-size element"));
        };
        let Some(elem_end) = data_start.checked_add(size) else {
            return self.lost(ReadError::Malformed("element size overflows the address space"));
        };
        if self.cluster_end.is_some_and(|c| elem_end > c) {
            return self.lost(ReadError::Malformed("element runs past its Cluster"));
        }
        if self.end.is_some_and(|e| elem_end > e) {
            return self.lost(ReadError::Malformed("element runs past its Segment"));
        }
        let block = id == id::SIMPLE_BLOCK || id == id::BLOCK_GROUP;
        // one flipped size bit would read up to the most a block holds, so a large one is read
        // once an element follows where it ends
        if block && size > SIZED_TOP as u64 && size <= MAX_HELD_ELEMENT {
            match self.vet(elem_end, false) {
                Some(true) => {}
                Some(false) => {
                    return self.lost(ReadError::Malformed("no element where a large block ends"));
                }
                None => return Step::Probe { offset: elem_end - 1 },
            }
        }
        if id != id::TRACKS && parsed_max(id).is_some_and(|max| size > max) {
            return self.lost(ReadError::Malformed("element larger than its kind holds"));
        }
        let parsed = block || id == id::INFO || id == id::TIMESTAMP;
        // Damage read as an element, its size would take the walk anywhere up to the end. An
        // element not known is skipped in a sized Cluster, it ends within (RFC 9559 section 7),
        // and elsewhere when it is small and a known one follows it.
        if !parsed && self.cluster_end.is_none() && !PASSED.contains(&id) {
            let after = data.get((elem_end - win.base) as usize..);
            let sound = match after.filter(|after| win.eof || after.len() >= PROBE as usize) {
                _ if size > UNKNOWN_MAX => Some(false),
                // anything may follow the last element of a sized Segment
                Some(_) if self.end == Some(elem_end) => Some(true),
                Some(after) => {
                    Some(known_after(after, win.eof, elem_end, (None, self.end), tracks))
                }
                None => self.vet(elem_end, true),
            };
            match sound {
                Some(true) => {}
                Some(false) => {
                    return self.lost(ReadError::Malformed("no Matroska element at this level"));
                }
                None => return Step::Probe { offset: elem_end - 1 },
            }
            let body = &data[header.data_start..data.len().min((elem_end - win.base) as usize)];
            if holds_cluster(body) {
                return self.lost(ReadError::Malformed("a Cluster in an element not known"));
            }
        }
        if !parsed {
            self.claim = (elem_end > end).then_some((self.pos, elem_end));
            return Step::Skip { to: elem_end };
        }
        if elem_end > end {
            if size > MAX_HELD_ELEMENT {
                return self
                    .lost(ReadError::Malformed("element larger than the reader will buffer"));
            }
            self.claim = Some((self.pos, elem_end));
            if win.eof {
                return self.ended(win);
            }
            return self.past_window(win, id == id::SIMPLE_BLOCK, header.data_start, elem_end);
        }
        let (ds, de) = (header.data_start, (elem_end - win.base) as usize);
        let body = &data[ds..de];
        if id == id::INFO {
            let (scale, ticks) = match parse_info(body) {
                Ok(info) => info,
                Err(e) => return self.spoilt(e, elem_end),
            };
            // absent it is the default, not what the Info of a Segment before says
            let scale = scale.unwrap_or(DEFAULT_TIMESTAMP_SCALE);
            self.scale_stated.read(&mut self.scale, self.pos, scale, |_| size_of::<u64>());
            self.duration_ns = ticks.map(|t| (t * self.scale as f64).round() as u64);
        } else if id == id::TIMESTAMP {
            self.cluster_base_tick = cluster_tick(body);
        } else if id == id::SIMPLE_BLOCK {
            return Step::Block {
                from: data_start,
                to: elem_end,
                next: elem_end,
                keyframe: None,
                duration_ns: None,
                additions: None,
                discard_ns: 0,
            };
        } else {
            let parts = match block_group_parts(body, self.scale) {
                Ok(parts) => parts,
                Err(e) => return self.spoilt(e, elem_end),
            };
            let Some((s, e)) = parts.block else {
                return Step::Skip { to: elem_end };
            };
            let (from, to) = (data_start + s as u64, data_start + e as u64);
            let (keyframe, duration_ns) = (Some(parts.keyframe), parts.duration_ns);
            let additions =
                parts.additions.map(|(a, b)| (data_start + a as u64, data_start + b as u64));
            let discard_ns = parts.discard_ns;
            return Step::Block {
                from,
                to,
                next: elem_end,
                keyframe,
                duration_ns,
                additions,
                discard_ns,
            };
        }
        Step::Skip { to: elem_end }
    }

    /// Whether an element, a block past the pool's sized budget or an `unknown` one, ending at
    /// `elem_end` is sound, None until its [`Step::Probe`] is served.
    fn vet(&mut self, elem_end: u64, unknown: bool) -> Option<bool> {
        let (at, end) = (self.pos, elem_end);
        match self.vetted.filter(|vetted| (vetted.at, vetted.end) == (at, end)) {
            Some(vetted) => vetted.sound,
            None => {
                self.vetted = Some(Vetted { unknown, at, end, sound: None });
                None
            }
        }
    }

    /// The octets a [`Step::Probe`] read, fewer than asked where the file ends. A declared size
    /// ending the Cluster or the Segment is no proof, so the last octet is read there too and
    /// waives only what follows.
    pub(crate) fn probed(&mut self, data: &[u8], tracks: &[Track]) {
        let Some(vetted) = self.vetted.filter(|vetted| vetted.at == self.pos) else {
            return;
        };
        let bounds = (self.cluster_end, self.end);
        let closes = bounds.0 == Some(vetted.end) || bounds.1 == Some(vetted.end);
        let eof = data.len() < PROBE as usize;
        // none, the file ends before the block's last octet
        let follows = if vetted.unknown { known_after } else { followed };
        let sound = data
            .split_first()
            .is_some_and(|(_, after)| closes || follows(after, eof, vetted.end, bounds, tracks));
        self.vetted = Some(Vetted { sound: Some(sound), ..vetted });
    }

    /// An unlaced SimpleBlock frame is joined from what the chain holds of it, or passed unread
    /// when no pad takes it. Anything else is read again whole from its start.
    fn past_window(&mut self, win: &Window, simple: bool, ds: usize, elem_end: u64) -> Step {
        let header = if simple { parse_block_header(&win.mem.data()[ds..]).ok() } else { None };
        if let Some((track, rel_ts, flags, frames_start)) =
            header.filter(|h| (h.2 >> 1) & 0x03 == 0)
        {
            let offset = win.base + (ds + frames_start) as u64;
            let len = elem_end.saturating_sub(offset).min(u32::MAX as u64) as u32;
            let (pts_ns, before) = block_pts_ns(self.cluster_base_tick, rel_ts, self.scale);
            let (keyframe, early) = (flags & 0x80 != 0, before > 0);
            return Step::Frame { offset, len, track, pts_ns, early, keyframe, to: elem_end };
        }
        self.ask(self.pos, Some(elem_end), elem_end - self.pos)
    }

    fn resync_in(&mut self, win: &Window, at: usize) -> Step {
        const CID: &[u8] = id::CLUSTER;
        let data = win.mem.data();
        let mut from = at;
        while let Some(rel) = find_subslice(&data[from..], CID) {
            let cand = from + rel;
            match ebml::read_element_header(data, cand).map(|_| cluster_led(data, cand)) {
                Ok(Some(true)) => {
                    (self.resync, self.cluster_base_tick) = (false, 0);
                    // past the Segment's end its size is wrong or another's Segment was read past
                    let at = win.base + cand as u64;
                    self.end = self.end.filter(|&end| at < end);
                    self.scale_stated.go(&mut self.scale, at);
                    if let Some(from) = self.doubt.take() {
                        let past = ReadError::Malformed("element runs past the end of the stream");
                        (self.damage, self.damage_at, self.skipped) = (Some(past), from, true);
                    }
                    return Step::Skip { to: at };
                }
                Ok(Some(false)) => from = cand + 1,
                Ok(None) | Err(ReadError::Incomplete) if win.eof => from = cand + 1,
                Ok(None) | Err(ReadError::Incomplete) => {
                    self.pos = win.base + cand as u64;
                    return self.ask(self.pos, None, 0);
                }
                Err(_) => from = cand + 1,
            }
        }
        if win.eof {
            return Step::End;
        }
        // The last three octets may begin a Cluster ID the next window completes.
        let keep = (data.len() - at).min(CID.len() - 1);
        self.pos = win.base + (data.len() - keep) as u64;
        self.ask(self.pos, None, 0)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn frames(
        &self,
        win: &Window,
        (from, to): (u64, u64),
        keyframe: Option<bool>,
        (duration_ns, discard_ns): (Option<u64>, u64),
        additions: Option<(u64, u64)>,
        tracks: &[Track],
        lace: &mut Vec<usize>,
        frame: &mut dyn FnMut(Planned),
    ) -> Result<(), ReadError> {
        let (lo, hi) = ((from - win.base) as usize, (to - win.base) as usize);
        let body =
            win.mem.slice(lo, hi - lo).ok_or(ReadError::Malformed("block outside its window"))?;
        let flags = parse_block_header(body.data())?.2;
        let keyframe = keyframe.unwrap_or(flags & 0x80 != 0);
        let adds =
            additions.and_then(|(a, b)| win.mem.slice((a - win.base) as usize, (b - a) as usize));
        let mut slice = |track, at, k, n, r: std::ops::Range<usize>| {
            let t = tracks.iter().find(|t| t.track_number == track);
            let (pts_ns, early, duration_ns) =
                lace_stamp(at, k, n, duration_ns, t.and_then(|t| t.default_duration_ns));
            let view = body.slice(r.start, r.end - r.start);
            let state = view.map_or(State::Dropped, |v| State::Ready(v, false));
            let t35 = match (k, t, &adds) {
                (0, Some(t), Some(a)) => {
                    block_addition(a.data(), t.t35_add_id).and_then(|r| a.slice(r.start, r.len()))
                }
                _ => None,
            };
            let discard_ns = if k + 1 == n { discard_ns } else { 0 };
            let (tag, last_of) = (0, 0);
            frame(Planned {
                track,
                pts_ns,
                early,
                duration_ns,
                keyframe,
                tag,
                last_of,
                state,
                t35,
                discard_ns,
                cluster: self.cluster,
            });
        };
        block_frames(body.data(), self.cluster_base_tick, self.scale, lace, &mut slice)
    }
}

pub(crate) enum State {
    /// The read of `want` bytes at `offset`, joined to `head` when the chain held the frame's
    /// start.
    Waiting {
        offset: u64,
        want: u32,
        head: Option<Memory>,
    },
    Ready(Memory, bool),
    Dropped,
    /// Past what an exact buffer holds, its track's next frame is marked a discontinuity.
    Refused,
}

pub(crate) struct Planned {
    pub(crate) track: u64,
    pub(crate) pts_ns: u64,
    pub(crate) early: bool,
    pub(crate) duration_ns: Option<u64>,
    pub(crate) keyframe: bool,
    pub(crate) tag: u64,
    pub(crate) last_of: u32,
    pub(crate) state: State,
    pub(crate) t35: Option<Memory>,
    pub(crate) discard_ns: u64,
    /// The Cluster it lies in.
    pub(crate) cluster: u64,
}

/// A window of the chain, asked in file order ahead of the walk.
struct Link {
    tag: u64,
    offset: u64,
    len: u32,
    mem: Option<Memory>,
}

/// Where the bytes the walk asks for come from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Need {
    /// The chain's front window, walked once served.
    Front,
    /// A range read on its own and walked, the chain kept for the walk after it.
    Alone { offset: u64, len: u32 },
    /// The chain's next window, a new chain unless `offset` is where the last one ended.
    Link { offset: u64, len: u32 },
}

/// Where the bytes of a frame past the walked window's end lie.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Span {
    /// A window of the chain holding some of them is still in flight.
    Wait,
    /// The walked window and the chain's served windows hold all of them.
    Held,
    /// They hold the frame up to `offset`, the rest is read on its own.
    Rest { offset: u64, len: u32 },
}

/// What the walk does about a range it needs, see [`Plan::room`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Room {
    /// The range fits, under the caps or in the pool's share.
    Ask,
    /// The frames put out free what the range needs.
    Wait,
    /// Only windows the range needs are held and it does not fit beside them in the pool.
    Over,
}

#[derive(Default)]
pub(crate) struct Plan {
    pub(crate) items: VecDeque<Planned>,
    pub(crate) next_tag: u64,
    pub(crate) held: u64,
    pub(crate) ranges: u32,
    pub(crate) window: Option<(u64, u32, u64)>,
    pub(crate) walking: Option<(u64, u32)>,
    pub(crate) asked_all: bool,
    pub(crate) warned: bool,
    /// The tag of a [`Step::Probe`] in flight.
    pub(crate) probe: Option<u64>,
    links: VecDeque<Link>,
    /// Where the chain's next window starts, None before the first.
    chain_end: Option<u64>,
}

impl Plan {
    pub(crate) fn reset(&mut self) {
        self.items.clear();
        self.links.clear();
        (self.held, self.ranges, self.window, self.walking, self.asked_all) =
            (0, 0, None, None, false);
        (self.chain_end, self.probe) = (None, None);
    }

    /// What serves the walk's ask of `len` bytes at `offset`, `whole` the end of an element read
    /// again whole. Windows of the chain wholly behind `offset` were read through and go unwalked.
    pub(crate) fn need(&mut self, walk: &Walk, offset: u64, len: u32, whole: Option<u64>) -> Need {
        self.drop_behind(offset);
        if let Some(front) = self.links.front() {
            return match whole {
                Some(to) => Need::Alone { offset, len: (to - offset).min(u32::MAX as u64) as u32 },
                None if front.offset <= offset => Need::Front,
                // an element header across the end of the window before the front
                None => Need::Alone { offset, len: WINDOW.min(walk.most) },
            };
        }
        let gap = self.chain_end.filter(|_| whole.is_none()).and_then(|e| offset.checked_sub(e));
        let through = gap.map(|g| g + u64::from(walk.next_len()));
        match (gap, through) {
            (Some(gap), Some(n)) if gap < SKIP_MIN && n <= u64::from(walk.cap) => {
                Need::Link { offset: offset - gap, len: n as u32 }
            }
            _ => Need::Link { offset, len },
        }
    }

    fn drop_behind(&mut self, offset: u64) {
        while let Some(l) = self.links.front().filter(|l| l.offset + u64::from(l.len) <= offset) {
            (self.held, self.ranges) = (self.held - u64::from(l.len), self.ranges - 1);
            self.links.pop_front();
        }
    }

    /// Where the bytes of the frame up to `to` past `win`, the window walked, lie. Only windows
    /// that follow on with no gap count.
    pub(crate) fn span(&self, win: &Window, to: u64) -> Span {
        let mut at = win.base + win.mem.len() as u64;
        for l in &self.links {
            if at >= to || l.offset > at {
                break;
            }
            if l.offset + u64::from(l.len) <= at {
                continue;
            }
            let Some(mem) = &l.mem else {
                return Span::Wait;
            };
            at = at.max(l.offset + mem.len() as u64);
        }
        match to.checked_sub(at).filter(|n| *n > 0) {
            Some(n) => Span::Rest { offset: at, len: n.min(u32::MAX as u64) as u32 },
            None => Span::Held,
        }
    }

    /// Copies the bytes from `from` that `win` and the chain hold into `out`, returning how many.
    pub(crate) fn gather(&self, win: &Window, from: u64, out: &mut [u8]) -> usize {
        let served = self.links.iter().filter_map(|l| Some((l.offset, l.mem.as_ref()?.data())));
        let mut n = 0;
        for (base, data) in std::iter::once((win.base, win.mem.data())).chain(served) {
            let at = from + n as u64;
            if n == out.len() || base > at {
                break;
            }
            let Some(src) = data.get((at - base) as usize..) else {
                continue;
            };
            let k = src.len().min(out.len() - n);
            out[n..n + k].copy_from_slice(&src[..k]);
            n += k;
        }
        n
    }

    /// The walk is past a frame joined up to `to`. A rest read on its own carries the chain on
    /// from there, so the next window starts where it ends.
    pub(crate) fn joined(&mut self, to: u64) {
        self.drop_behind(to);
        if self.links.is_empty() {
            self.chain_end = self.chain_end.max(Some(to));
        }
    }

    /// The chain's next window asked under the next tag.
    pub(crate) fn linked(&mut self, walk: &mut Walk, offset: u64, len: u32) {
        let tag = self.asked(len);
        self.links.push_back(Link { tag, offset, len, mem: None });
        self.chain_end = Some(offset + u64::from(len));
        walk.grow();
    }

    /// The chain's next window to ask ahead of the walk, none with [`AHEAD`] out, before the
    /// first or at the Segment's end.
    pub(crate) fn ahead(&self, walk: &Walk) -> Option<(u64, u32)> {
        let end = self.chain_end.filter(|_| self.links.len() < AHEAD && !self.asked_all)?;
        let room = walk.end.or(walk.head_end).map_or(u64::MAX, |e| e.saturating_sub(end));
        let len = u64::from(walk.next_len()).min(room) as u32;
        (len > 0).then_some((end, len))
    }

    /// Keeps a served window of the chain, handing back a buffer no window of it asked.
    pub(crate) fn link_in(&mut self, tag: u64, mem: Memory) -> Option<Memory> {
        match self.links.iter_mut().find(|l| l.tag == tag) {
            Some(l) => {
                l.mem = Some(mem);
                None
            }
            None => Some(mem),
        }
    }

    /// The chain's front window once served, now the one walked. It takes a tag of its own so
    /// the items stay in walk order behind frames asked after it was.
    pub(crate) fn enter_front(&mut self) -> Option<Window> {
        let mem = self.links.front_mut()?.mem.take()?;
        let l = self.links.pop_front()?;
        self.leave_window();
        let tag = self.next_tag;
        self.next_tag += 1;
        self.walking = Some((tag, l.len));
        Some(Window { base: l.offset, eof: mem.len() < l.len as usize, mem })
    }

    /// Room under `caps` for a range the walk needs, the rest of the pool left for the copies
    /// of its frames, which alone give back the windows those frames hold. With nothing held
    /// but the chain's windows and the one walked the walk goes past the caps, waiting on that
    /// range never reaches them to free theirs. It stays in `most`, the pool's share the frames
    /// put out do not need, by giving back the chain's windows from `from` on, and is
    /// [`Room::Over`] when those do not make room.
    pub(crate) fn room(&mut self, len: u32, caps: (u64, u32), most: (u64, u32), from: u64) -> Room {
        loop {
            let (framed, capped) = self.fits(len, caps);
            if capped {
                return Room::Ask;
            }
            if framed {
                return Room::Wait;
            }
            if self.fits(len, most).1 {
                return Room::Ask;
            }
            if !self.give_back(from) {
                return Room::Over;
            }
        }
    }

    /// Whether anything but the chain's windows and the one walked is held, and whether `len`
    /// more stays under `caps`.
    fn fits(&self, len: u32, (bytes, ranges): (u64, u32)) -> (bool, bool) {
        let ahead: u64 = self.links.iter().map(|l| u64::from(l.len)).sum();
        let walked = self.walking.map_or(0, |w| u64::from(w.1));
        let others = self.links.len() as u32 + u32::from(self.walking.is_some());
        let framed = self.held - ahead - walked > 0 || self.ranges > others;
        (framed, self.ranges < ranges && self.held + u64::from(len) <= bytes)
    }

    /// Gives back the chain's last window when it starts at `from` or past it, asked again once
    /// the walk reaches it. A served one goes at once, one in flight when the source serves it.
    pub(crate) fn give_back(&mut self, from: u64) -> bool {
        let Some(l) = self.links.pop_back_if(|l| l.offset >= from) else {
            return false;
        };
        (self.held, self.ranges) = (self.held - u64::from(l.len), self.ranges - 1);
        self.chain_end = Some(l.offset);
        true
    }

    pub(crate) fn asked(&mut self, len: u32) -> u64 {
        let tag = self.next_tag;
        self.next_tag += 1;
        (self.held, self.ranges) = (self.held + len as u64, self.ranges + 1);
        tag
    }

    pub(crate) fn leave_window(&mut self) {
        let Some((tag, len)) = self.walking.take() else {
            return;
        };
        match self.items.iter_mut().rev().take_while(|p| p.tag >= tag).find(|p| p.tag == tag) {
            Some(last) => last.last_of += len,
            None => (self.held, self.ranges) = (self.held - len as u64, self.ranges - 1),
        }
    }

    pub(crate) fn window_in(&mut self, tag: u64) -> Option<(u32, u64)> {
        let (t, len, offset) = self.window.filter(|w| w.0 == tag)?;
        self.leave_window();
        (self.window, self.walking) = (None, Some((t, len)));
        Some((len, offset))
    }

    pub(crate) fn served(&mut self, tag: u64, buf: Memory) -> Result<(), (u64, u32, u32)> {
        let at = self.items.partition_point(|p| p.tag < tag);
        let Some(p) = self.items.get_mut(at).filter(|p| p.tag == tag) else {
            return Ok(());
        };
        let (offset, want, head) = match std::mem::replace(&mut p.state, State::Dropped) {
            State::Waiting { offset, want, head } => (offset, want, head),
            other => {
                p.state = other;
                return Ok(());
            }
        };
        let got = buf.len() as u32;
        if got != want {
            return if got < want { Err((offset, want, got)) } else { Ok(()) };
        }
        p.state = match head {
            None => State::Ready(buf, true),
            Some(mut frame) => {
                let n = frame.len();
                frame.as_mut_full()[n..n + buf.len()].copy_from_slice(buf.data());
                frame.set_len(n + buf.len());
                State::Ready(frame, true)
            }
        };
        Ok(())
    }

    /// Whether the front frame waits on no read.
    pub(crate) fn ready(&self) -> bool {
        self.items.front().is_some_and(|p| !matches!(p.state, State::Waiting { .. }))
    }

    pub(crate) fn pop_ready(&mut self) -> Option<Planned> {
        if !self.ready() {
            return None;
        }
        let p = self.items.pop_front()?;
        if p.last_of > 0 {
            (self.held, self.ranges) = (self.held - p.last_of as u64, self.ranges - 1);
        }
        Some(p)
    }
}

#[cfg(test)]
// Test fixtures allocate freely.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use profluens_core::memory::Pool;

    const VIDEO: u64 = 2;

    fn window(pool: &Pool, file: &[u8], base: u64, len: usize) -> Window {
        let from = (base as usize).min(file.len());
        let bytes = &file[from..(from + len).min(file.len())];
        let mut mem = pool.acquire_exact(len.max(1)).expect("exact");
        mem.as_mut_full()[..bytes.len()].copy_from_slice(bytes);
        mem.set_len(bytes.len());
        Window { base, mem, eof: bytes.len() < len }
    }

    fn element(out: &mut Vec<u8>, id: &[u8], body: &[u8]) {
        ebml::write_id(out, id);
        ebml::write_size(out, body.len() as u64);
        out.extend_from_slice(body);
    }

    fn block(out: &mut Vec<u8>, track: u8, len: usize) {
        let mut body = vec![0x80 | track, 0, 0, 0x80];
        body.extend(std::iter::repeat_n(track, len));
        element(out, id::SIMPLE_BLOCK, &body);
    }

    fn cluster(out: &mut Vec<u8>, at: u64, sizes: &[usize]) {
        ebml::write_id(out, id::CLUSTER);
        ebml::write_unknown_size(out);
        ebml::write_uint(out, id::TIMESTAMP, at);
        for (k, &n) in sizes.iter().enumerate() {
            let mut body = vec![0x81, 0, k as u8, 0x80];
            body.extend(std::iter::repeat_n(k as u8, n));
            element(out, id::SIMPLE_BLOCK, &body);
        }
    }

    /// Audio blocks of track 1 with a video frame of `video` bytes on track 2 after every
    /// `every`, as a muxer interleaves them, and where each video frame ends.
    fn interleaved(blocks: usize, every: usize, video: usize) -> (Vec<u8>, Vec<u64>) {
        let (mut file, mut ends) = (Vec::new(), Vec::new());
        ebml::write_id(&mut file, id::CLUSTER);
        ebml::write_unknown_size(&mut file);
        ebml::write_uint(&mut file, id::TIMESTAMP, 0);
        for k in 0..blocks {
            block(&mut file, 1, 400);
            if k % every == every - 1 {
                block(&mut file, VIDEO as u8, video);
                ends.push(file.len() as u64);
            }
        }
        (file, ends)
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Read {
        Link,
        Alone,
        Frame,
        Probe,
    }

    struct Run {
        steps: Vec<Step>,
        reads: Vec<(Read, u64, u32)>,
        /// The chain's windows out each time the walk entered one.
        out: Vec<usize>,
        /// Frames past a window joined from the chain with no read, their offset and length.
        joined: Vec<(u64, u32)>,
        /// Times the walk waited on a window of the chain in flight to join a frame.
        waits: usize,
    }

    impl Run {
        fn lens(&self, kind: Read) -> Vec<u32> {
            self.reads.iter().filter(|r| r.0 == kind).map(|r| r.2).collect()
        }

        /// The bytes served, none past the end of `file`.
        fn bytes(&self, file: &[u8]) -> u64 {
            let len = file.len() as u64;
            self.reads.iter().map(|r| (r.1 + u64::from(r.2)).min(len).saturating_sub(r.1)).sum()
        }

        /// The bytes served more than once.
        fn again(&self, file: &[u8]) -> u64 {
            let len = file.len() as u64;
            let mut spans: Vec<_> = self
                .reads
                .iter()
                .map(|r| (r.1.min(len), (r.1 + u64::from(r.2)).min(len)))
                .collect();
            spans.sort_unstable();
            let (mut end, mut again) = (0, 0);
            for (from, to) in spans {
                again += to.min(end).saturating_sub(from);
                end = end.max(to);
            }
            again
        }

        fn blocks(&self) -> usize {
            self.steps.iter().filter(|s| matches!(s, Step::Block { .. })).count()
        }
    }

    struct Drive<'a> {
        file: &'a [u8],
        pool: Pool,
        w: Walk,
        plan: Plan,
        /// Track numbers no pad takes, their frames passed unread.
        unlinked: &'a [u64],
        /// Windows of the chain stay in flight until the walk needs them.
        lazy: bool,
    }

    impl<'a> Drive<'a> {
        fn new(file: &'a [u8], bits: Option<u64>) -> Self {
            let mut w = Walk::new();
            w.set_cap(64 << 20);
            if let Some(b) = bits {
                w.pace(b);
            }
            let (pool, plan) = (Pool::new(4096), Plan::default());
            Drive { file, pool, w, plan, unlinked: &[], lazy: false }
        }

        fn serve(&mut self, run: &mut Run, offset: u64, len: u32) {
            self.plan.linked(&mut self.w, offset, len);
            run.reads.push((Read::Link, offset, len));
            if !self.lazy {
                self.land(self.plan.next_tag - 1, offset, len);
            }
        }

        fn land(&mut self, tag: u64, offset: u64, len: u32) {
            let mem = window(&self.pool, self.file, offset, len as usize).mem;
            assert!(self.plan.link_in(tag, mem).is_none());
        }

        /// Serves the first window of the chain in flight, false with none.
        fn land_one(&mut self) -> bool {
            let Some(l) = self.plan.links.iter().find(|l| l.mem.is_none()) else {
                return false;
            };
            let (tag, offset, len) = (l.tag, l.offset, l.len);
            self.land(tag, offset, len);
            true
        }

        /// Joins the frame at `offset` up to `to` as the element does, checking its bytes.
        fn join(&mut self, run: &mut Run, win: &Window, (offset, len, to): (u64, u32, u64)) {
            let span = loop {
                match self.plan.span(win, to) {
                    Span::Wait => {
                        assert!(self.land_one(), "a wait on no window in flight");
                        run.waits += 1;
                    }
                    span => break span,
                }
            };
            let mut frame = vec![0; len as usize];
            let n = self.plan.gather(win, offset, &mut frame);
            match span {
                Span::Rest { offset: at, len: rest } => {
                    assert_eq!(at, offset + n as u64, "the rest read from where the chain ends");
                    run.reads.push((Read::Frame, at, rest));
                    frame[n..].copy_from_slice(&self.file[at as usize..to as usize]);
                }
                _ => {
                    assert_eq!(n, len as usize);
                    run.joined.push((offset, len));
                }
            }
            assert!(frame == self.file[offset as usize..to as usize], "the frame at {offset}");
            self.plan.joined(to);
            self.w.fit(len);
        }

        fn ahead(&mut self, run: &mut Run) {
            while let Some((offset, len)) = self.plan.ahead(&self.w) {
                self.serve(run, offset, len);
            }
        }

        /// Walks from `from` as the element does, every range served at once.
        fn walk(&mut self, from: u64, resync: bool) -> Run {
            self.plan.reset();
            self.w.restart(from, resync);
            let mut run = Run {
                steps: Vec::new(),
                reads: Vec::new(),
                out: Vec::new(),
                joined: Vec::new(),
                waits: 0,
            };
            let mut win: Option<Window> = None;
            for _ in 0..1_000_000 {
                let step = self.w.next(win.as_ref(), &[]);
                run.steps.push(step);
                match step {
                    Step::Skip { to } | Step::Block { next: to, .. } => self.w.pos = to,
                    Step::End => return run,
                    Step::Probe { offset } => {
                        run.reads.push((Read::Probe, offset, PROBE));
                        let from = (offset as usize).min(self.file.len());
                        let to = (from + PROBE as usize).min(self.file.len());
                        self.w.probed(&self.file[from..to], &[]);
                    }
                    Step::Frame { track, offset, len, to, .. } => {
                        if !self.unlinked.contains(&track) {
                            let at = win.as_ref().expect("a frame starts in the window walked");
                            self.join(&mut run, at, (offset, len, to));
                        }
                        (win, self.w.pos) = (None, to);
                        self.plan.leave_window();
                    }
                    Step::Window { offset, len, whole } => {
                        match self.plan.need(&self.w, offset, len, whole) {
                            Need::Front => {
                                if self.lazy
                                    && self.plan.links.front().is_some_and(|l| l.mem.is_none())
                                {
                                    self.land_one();
                                }
                                win = Some(self.plan.enter_front().expect("served"));
                                self.ahead(&mut run);
                                run.out.push(self.plan.links.len());
                            }
                            Need::Alone { offset, len } => {
                                self.plan.leave_window();
                                let tag = self.plan.asked(len);
                                self.plan.window = Some((tag, len, offset));
                                self.plan.window_in(tag);
                                run.reads.push((Read::Alone, offset, len));
                                win = Some(window(&self.pool, self.file, offset, len as usize));
                                self.ahead(&mut run);
                            }
                            Need::Link { offset, len } => {
                                self.plan.leave_window();
                                win = None;
                                self.serve(&mut run, offset, len);
                                self.ahead(&mut run);
                            }
                        }
                    }
                }
            }
            panic!("the walk did not end");
        }
    }

    fn walk(file: &[u8], from: u64, resync: bool) -> Run {
        Drive::new(file, None).walk(from, resync)
    }

    #[test]
    fn a_frame_past_the_window_is_joined_from_the_chain_with_no_read() {
        let mut file = Vec::new();
        cluster(&mut file, 0, &[100, 40_000, 200, 70_000, 300]);
        let run = walk(&file, 0, false);
        assert!(run.lens(Read::Frame).is_empty(), "{:?}", run.reads);
        let lens: Vec<_> = run.joined.iter().map(|j| j.1).collect();
        assert_eq!(lens, [40_000, 70_000], "the second across two windows");
        assert_eq!(run.blocks(), 3, "the small ones sliced out of windows");
        assert_eq!(run.again(&file), 0);
    }

    #[test]
    fn a_frame_past_the_window_waits_on_the_window_in_flight() {
        let mut file = Vec::new();
        cluster(&mut file, 0, &[100, 40_000, 200, 70_000, 300]);
        let mut d = Drive::new(&file, None);
        d.lazy = true;
        let run = d.walk(0, false);
        assert!(run.waits >= 2, "{} waits", run.waits);
        assert!(run.lens(Read::Frame).is_empty(), "{:?}", run.reads);
        assert_eq!(run.joined.len(), 2);
        assert_eq!(run.again(&file), 0);
    }

    #[test]
    fn a_frame_past_the_chain_reads_its_rest_from_the_chain_end_once() {
        let mut file = Vec::new();
        cluster(&mut file, 0, &[3_000; 3_000]);
        let big = 10 << 20;
        block(&mut file, VIDEO as u8, big);
        let to = file.len() as u64;
        cluster(&mut file, 9, &[3_000; 1_000]);
        let run = walk(&file, 0, false);
        let rest: Vec<_> = run.reads.iter().filter(|r| r.0 == Read::Frame).collect();
        assert_eq!(rest.len(), 1, "{rest:?}");
        let (_, at, len) = *rest[0];
        assert_eq!(at + u64::from(len), to);
        assert!(len < big as u32 - (2 << 20), "the chain's windows not read again, {len}");
        assert!(run.reads.iter().any(|r| r.0 == Read::Link && r.1 == to), "the chain on from it");
        assert_eq!(run.again(&file), 0);
        assert_eq!(run.blocks() + run.joined.len(), 4_000, "the walk goes on past it");
    }

    #[test]
    fn room_leaves_out_the_window_walked_and_the_chain_only_when_nothing_else_is_held() {
        let (pool, file) = (Pool::new(4096), vec![0; 64]);
        let (mut p, mut w) = (Plan::default(), Walk::new());
        let (caps, most) = ((8 << 20, 5), (48 << 20, 48));
        p.linked(&mut w, 0, 2 << 20);
        p.link_in(p.next_tag - 1, window(&pool, &file, 0, 64).mem);
        p.enter_front().expect("served");
        p.linked(&mut w, 2 << 20, 2 << 20);
        p.linked(&mut w, 4 << 20, 2 << 20);
        assert_eq!(p.room(8 << 20, caps, most, 0), Room::Ask, "nothing else held");
        assert_eq!(p.links.len(), 2, "and the pool has room past the caps");
        p.asked(1 << 20);
        assert_eq!(p.room(1 << 20, caps, most, 0), Room::Ask);
        let wait = p.room(1 << 20 | 1, caps, most, 0);
        assert_eq!(wait, Room::Wait, "the chain counts once a frame holds room");
        p.asked(1);
        assert_eq!(p.room(1, caps, most, 0), Room::Wait, "and so do its ranges");
    }

    #[test]
    fn room_past_the_pool_share_gives_back_the_chain_the_range_does_not_need() {
        let (pool, file) = (Pool::new(4096), vec![0; 64]);
        let (mut p, mut w) = (Plan::default(), Walk::new());
        let caps = (48 << 10, 3);
        p.linked(&mut w, 0, 16 << 10);
        p.link_in(p.next_tag - 1, window(&pool, &file, 0, 64).mem);
        p.enter_front().expect("served");
        p.linked(&mut w, 16 << 10, 16 << 10);
        p.linked(&mut w, 32 << 10, 16 << 10);
        // a frame up to 20 KiB needs the window after the one walked, not the last
        assert_eq!(p.room(4 << 10, caps, caps, 20 << 10), Room::Ask);
        assert_eq!((p.links.len(), p.ranges, p.held), (1, 2, 32 << 10));
        assert_eq!(p.ahead(&w).map(|a| a.0), Some(32 << 10), "asked again from where it went");
        let over = p.room(24 << 10, caps, caps, 40 << 10);
        assert_eq!(over, Room::Over, "one that needs it too does not fit beside it");
        assert_eq!(p.links.len(), 1, "and it stays");
    }

    #[test]
    fn each_window_doubles_the_last_up_to_the_most() {
        let mut file = Vec::new();
        cluster(&mut file, 0, &[3_000; 3_000]);
        let lens = walk(&file, 0, false).lens(Read::Link);
        assert_eq!(&lens[..4], [WINDOW, 2 * WINDOW, 4 * WINDOW, 8 * WINDOW]);
        assert!(lens.contains(&WINDOW_MAX), "{lens:?}");
        assert!(lens.iter().all(|l| *l <= WINDOW_MAX));
    }

    #[test]
    fn the_window_keeps_its_size_past_a_large_frame() {
        let mut file = Vec::new();
        cluster(&mut file, 0, &[300; 40]);
        block(&mut file, 1, 600_000);
        let after = file.len() as u64;
        cluster(&mut file, 9, &[300; 4_000]);
        let run = walk(&file, 0, false);
        let rest: Vec<_> = run.reads.iter().filter(|r| r.0 == Read::Frame).collect();
        assert_eq!(rest.len(), 1, "{rest:?}");
        assert_eq!(rest[0].1 + u64::from(rest[0].2), after, "the rest of the frame alone");
        let past = run.reads.iter().filter(|r| r.0 == Read::Link && r.1 >= after);
        assert!(past.clone().all(|r| r.2 >= 600_000), "{:?}", past.collect::<Vec<_>>());
    }

    #[test]
    fn the_chain_keeps_its_windows_ahead_end_to_end() {
        let (file, _) = interleaved(20_000, 2, 20_000);
        let run = walk(&file, 0, false);
        assert!(run.out.iter().all(|n| *n <= AHEAD));
        let most = run.out.iter().filter(|n| **n == AHEAD).count();
        assert!(most * 10 >= run.out.len() * 9, "{:?}", run.out);
        let links: Vec<_> = run.reads.iter().filter(|r| r.0 == Read::Link).collect();
        let joined = links.windows(2).all(|p| p[0].1 + u64::from(p[0].2) == p[1].1);
        assert!(joined, "the windows of the chain follow each other");
        assert!(links.last().is_some_and(|l| l.1 + u64::from(l.2) >= file.len() as u64));
    }

    #[test]
    fn told_the_rate_a_window_holds_a_second_of_it() {
        let mut file = Vec::new();
        cluster(&mut file, 0, &[3_000; 3_000]);
        let most = |bits| {
            let d = Drive::new(&file, Some(bits));
            d.w.most
        };
        assert_eq!(most(4_000_000), 500_000);
        assert_eq!(most(168_000), PACED_MIN, "a slow stream reads no smaller");
        assert_eq!(most(64_000_000), 8_000_000, "the rate's bound, a window stays under its own");
        let lens = Drive::new(&file, Some(4_000_000)).walk(0, false).lens(Read::Link);
        assert_eq!(lens[0], WINDOW, "the first window too");
        assert_eq!(lens.iter().max(), Some(&500_000), "{lens:?}");
    }

    #[test]
    fn behind_a_seek_the_walk_scans_across_windows_to_the_next_cluster() {
        let mut file = vec![0xA5; 50_000];
        let at = file.len() as u64;
        cluster(&mut file, 7, &[100, 100]);
        let run = walk(&file, 10, true);
        let to =
            run.steps.iter().find_map(|s| if let Step::Skip { to } = s { Some(*to) } else { None });
        assert_eq!(to, Some(at), "the first place walked to is the Cluster");
        assert_eq!(run.steps.iter().filter(|s| matches!(s, Step::Block { .. })).count(), 2);
    }

    /// Clusters of 100 blocks of 3000 octets, `count` of them from stamp `from`.
    fn clusters(file: &mut Vec<u8>, from: u64, count: u64) {
        for c in from..from + count {
            cluster(file, c, &[3_000; 100]);
        }
    }

    #[test]
    fn behind_a_seek_damage_read_as_an_element_no_level_holds_is_resynced_past() {
        let mut file = Vec::new();
        clusters(&mut file, 0, 2);
        let reach = 20 * 101 * 3_010;
        // ChapterTrack, an element of Chapters, its size reaching most of the file after it
        file.push(0x8F);
        ebml::write_size(&mut file, reach as u64);
        clusters(&mut file, 2, 30);
        let run = walk(&file, 10, true);
        assert_eq!(run.blocks() + run.joined.len(), 31 * 100, "every Cluster after the first");
    }

    #[test]
    fn a_large_block_with_no_element_where_it_ends_is_damage_not_a_read() {
        let mut file = Vec::new();
        cluster(&mut file, 0, &[100]);
        // an unlaced block whose size bit flipped to 17 MiB, its end inside a block's frame
        ebml::write_id(&mut file, id::SIMPLE_BLOCK);
        ebml::write_size_fixed(&mut file, 17 << 20, 4);
        file.extend_from_slice(&[0x89, 0, 0, 0x80]);
        let end = file.len() as u64 + (17 << 20) - 4;
        clusters(&mut file, 1, 60);
        let run = walk(&file, 0, false);
        assert_eq!(run.blocks() + run.joined.len(), 1 + 60 * 100, "every Cluster after it");
        let probes: Vec<_> = run.reads.iter().filter(|read| read.0 == Read::Probe).collect();
        assert_eq!(probes, [&(Read::Probe, end - 1, PROBE)], "the octets at its end alone");
        let most = run.reads.iter().all(|read| read.2 <= WINDOW_MAX);
        assert!(most, "{:?}", run.lens(Read::Frame));
    }

    #[test]
    fn a_large_block_an_element_follows_is_read_whole_in_an_unknown_size_cluster() {
        let large = (SIZED_TOP + 1000) as u32;
        let mut file = Vec::new();
        cluster(&mut file, 0, &[100]);
        block(&mut file, VIDEO as u8, large as usize);
        let end = file.len() as u64;
        cluster(&mut file, 1, &[100; 20]);
        let run = walk(&file, 0, false);
        let probes: Vec<_> = run.reads.iter().filter(|read| read.0 == Read::Probe).collect();
        assert_eq!(probes, [&(Read::Probe, end - 1, PROBE)]);
        let frames = run.reads.iter().filter(|read| read.0 == Read::Frame);
        let ends: Vec<_> = frames.map(|read| read.1 + u64::from(read.2)).collect();
        assert_eq!(ends, [end], "the frame's rest up to its end");
        assert!(run.joined.is_empty());
        assert_eq!(run.blocks(), 21, "and the blocks after it");
    }

    #[test]
    fn a_large_group_an_element_follows_is_read_whole_once_probed() {
        let mut file = Vec::new();
        cluster(&mut file, 0, &[100]);
        let group_at = file.len() as u64;
        let mut group = Vec::new();
        let mut body = vec![0x81, 0, 1, 0];
        body.extend(std::iter::repeat_n(3, SIZED_TOP + 1000));
        element(&mut group, id::BLOCK, &body);
        ebml::write_uint(&mut group, id::BLOCK_DURATION, 5);
        element(&mut file, id::BLOCK_GROUP, &group);
        let end = file.len() as u64;
        cluster(&mut file, 1, &[100; 3]);
        let run = walk(&file, 0, false);
        let kinds: Vec<_> = run.reads.iter().filter(|read| read.0 != Read::Link).collect();
        let whole = (Read::Alone, group_at, (end - group_at) as u32);
        assert_eq!(kinds, [&(Read::Probe, end - 1, PROBE), &whole], "probed once, read once");
        let grouped =
            run.steps.iter().any(|step| matches!(step, Step::Block { duration_ns: Some(_), .. }));
        assert!(grouped && run.blocks() == 5, "{} blocks", run.blocks());
    }

    /// A restart in a file joined behind the first Segment is past no end of its own.
    #[test]
    fn a_restart_behind_the_first_segment_knows_no_end() {
        let pool = Pool::new(1 << 16);
        let mut file = vec![0; 100];
        element(&mut file, id::CLUSTER, &[0xE7, 0x81, 0]);
        let mut walk = Walk { head_end: Some(90), ..Walk::new() };
        walk.restart(100, false);
        let win = window(&pool, &file, 100, 64);
        assert!(matches!(walk.next(Some(&win), &[]), Step::Skip { to: 105 }));
        assert_eq!(walk.damage, None);
    }

    /// Tracks of `numbers`.
    fn tracks_of(numbers: &[u64]) -> Vec<Track> {
        let mut body = Vec::new();
        for &number in numbers {
            let mut entry = Vec::new();
            ebml::write_uint(&mut entry, id::TRACK_NUMBER, number);
            element(&mut body, id::TRACK_ENTRY, &entry);
        }
        crate::mkv::reader::parse_tracks(&body, &mut 0).expect("tracks").0
    }

    /// The Cluster's and the Segment's ends when known.
    type Bounds = (Option<u64>, Option<u64>);

    /// What a probe of `data` finds for a block at 7 ending at 100 within `bounds`, in a file of
    /// tracks 1 and 2.
    fn vetted(data: &[u8], bounds: Bounds) -> Option<bool> {
        let mut walker = Walk::new();
        (walker.pos, walker.cluster_end, walker.end) = (7, bounds.0, bounds.1);
        assert_eq!(walker.vet(100, false), None, "a probe out");
        walker.probed(data, &tracks_of(&[1, 2]));
        walker.vet(100, false)
    }

    /// A scan that starts in one file and meets the first Cluster of the next goes by the Info it
    /// passed, read before the seek.
    #[test]
    fn a_scan_into_the_next_file_takes_up_its_scale() {
        let mut file = vec![0x55; 100];
        file.extend_from_slice(id::CLUSTER);
        file.extend_from_slice(&[0xFF, 0xE7, 0x81, 0]);
        file.resize(200, 0);
        let pool = Pool::new(1 << 16);
        let win = window(&pool, &file, 0, 4096);
        let mut walk = Walk::new();
        walk.scale_stated.read(&mut walk.scale, 60, 7, |_| 8);
        walk.restart(20, true);
        assert_eq!(walk.scale, 1_000_000, "the first file's");
        assert!(matches!(walk.next(Some(&win), &[]), Step::Skip { to: 100 }));
        assert_eq!(walk.scale, 7);
    }

    /// A probe mid-file, the block's last octet, `next` and more.
    fn mid(next: &[u8]) -> Vec<u8> {
        let mut data = vec![9];
        data.extend_from_slice(next);
        data.resize(PROBE as usize, 0x55);
        data
    }

    #[test]
    fn a_probe_takes_the_last_octet_and_what_may_follow_a_block_there() {
        const SIZED: Bounds = (Some(1000), Some(5000));
        const OPEN: Bounds = (None, Some(5000));
        const CHAINED: Bounds = (None, None);
        let unknown = [0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];
        let with = |id: &[u8], size: &[u8]| [id, size].concat();
        let cases: [(&str, Vec<u8>, Bounds, bool); 27] = [
            ("the file ends before the block", vec![], SIZED, false),
            ("its declared Cluster end, the last octet there", vec![9], (Some(100), None), true),
            ("its declared Cluster end, the file cut short", vec![], (Some(100), None), false),
            ("its declared Segment end, the file cut short", vec![], (None, Some(100)), false),
            ("the file ends with it", vec![9], OPEN, true),
            ("a SimpleBlock of track 1", mid(&[0xA3, 0x84, 0x81]), SIZED, true),
            ("a SimpleBlock of no track", mid(&[0xA3, 0x84, 0x83]), SIZED, false),
            ("a SimpleBlock too short for its head", mid(&[0xA3, 0x82, 0x81]), SIZED, false),
            ("a SimpleBlock past the Cluster", mid(&[0xA3, 0x50, 0x00, 0x81]), SIZED, false),
            ("a BlockGroup", mid(&[0xA0, 0x88]), SIZED, true),
            ("an EncryptedBlock", mid(&[0xAF, 0x88]), SIZED, true),
            ("a Void", mid(&[0xEC, 0x88]), SIZED, true),
            ("a Timestamp", mid(&[0xE7, 0x81]), OPEN, false),
            ("a CRC-32", mid(&[0xBF, 0x84]), OPEN, false),
            ("a Position", mid(&[0xA7, 0x88]), SIZED, true),
            ("a PrevSize", mid(&[0xAB, 0x81]), OPEN, true),
            ("a Position past a uint", mid(&[0xA7, 0x89]), SIZED, false),
            ("a PrevSize past a uint", mid(&[0xAB, 0x89]), OPEN, false),
            ("a SilentTracks", mid(&[0x58, 0x54, 0x81]), OPEN, false),
            ("a Cluster inside a sized one", mid(&with(id::CLUSTER, &unknown)), SIZED, false),
            ("a Cluster after an unknown-size one", mid(&with(id::CLUSTER, &unknown)), OPEN, true),
            ("Cues after an unknown-size Cluster", mid(&with(id::CUES, &[0x84])), OPEN, true),
            ("Cues past the Segment", mid(&with(id::CUES, &[0x21, 0, 0])), OPEN, false),
            ("an EBML head inside a sized Segment", mid(&with(id::EBML, &[0x84])), OPEN, false),
            ("an EBML head past an unknown-size one", mid(&with(id::EBML, &[0x84])), CHAINED, true),
            ("an EBMLVersion", mid(&[0x42, 0x86, 0x81]), CHAINED, false),
            ("the file cut in a Cluster's id", [&[9], &id::CLUSTER[..2]].concat(), OPEN, true),
        ];
        for (what, data, bounds, sound) in cases {
            assert_eq!(vetted(&data, bounds), Some(sound), "{what}");
        }
        assert_eq!(vetted(&mid(&[0x00]), CHAINED), Some(false), "no element");
        assert_eq!(vetted(&mid(&[0xA3, 0x00]), SIZED), Some(false), "a block with no size");
        assert_eq!(vetted(&[9, 0xA3, 0x84], SIZED), Some(true), "a block the file ends in");
        let cut = &id::CLUSTER[..2];
        assert!(!followed(cut, false, 100, OPEN, &[]), "a Cluster's id cut short not at the end");
    }

    #[test]
    fn a_timestamp_past_eight_octets_is_damage_not_a_read_of_its_size() {
        let mut file = Vec::new();
        cluster(&mut file, 0, &[100]);
        // a Timestamp, a 1-octet ID, whose size says 200 MiB
        ebml::write_id(&mut file, id::TIMESTAMP);
        ebml::write_size_fixed(&mut file, 200 << 20, 4);
        clusters(&mut file, 1, 60);
        let run = walk(&file, 0, false);
        assert_eq!(run.blocks() + run.joined.len(), 1 + 60 * 100, "every Cluster after it");
        assert!(run.reads.iter().all(|r| r.2 < 64 << 20), "{:?}", run.lens(Read::Link));
    }

    #[test]
    fn a_cluster_timestamp_past_the_signed_range_clamps_as_cluster_timestamp_does() {
        let mut file = Vec::new();
        cluster(&mut file, 1 << 63, &[100]);
        let mut d = Drive::new(&file, None);
        assert_eq!(d.walk(0, false).blocks(), 1);
        assert_eq!(d.w.cluster_base_tick, i64::MAX);
        assert_eq!(crate::mkv::reader::cluster_timestamp(&file[5..]), Some(i64::MAX));
    }

    #[test]
    fn the_first_window_after_a_seek_is_small_again() {
        let (file, _) = interleaved(20_000, 2, 20_000);
        let mut d = Drive::new(&file, None);
        assert!(d.walk(0, false).lens(Read::Link).contains(&WINDOW_MAX));
        let run = d.walk(file.len() as u64 / 2, true);
        assert_eq!(run.reads[0], (Read::Link, file.len() as u64 / 2, WINDOW));
        d.w.lead = 1 << 20;
        let run = d.walk(file.len() as u64 / 2, true);
        assert_eq!(run.reads[0].2, 1 << 20, "a seek's lead read holds its keyframe");
        assert_eq!(run.reads[1].2, 2 * WINDOW, "and the chain still grows from the start");
    }

    #[test]
    fn a_laced_block_or_a_group_past_the_window_is_read_whole() {
        let mut file = Vec::new();
        cluster(&mut file, 0, &[100]);
        let start = file.len() as u64;
        let mut laced = vec![0x81, 0, 0, 0x84, 1];
        laced.extend(std::iter::repeat_n(9, 30_000));
        element(&mut file, id::SIMPLE_BLOCK, &laced);
        let laced_end = file.len() as u64;
        let group_at = file.len() as u64;
        let mut group = Vec::new();
        let mut block = vec![0x81, 0, 1, 0];
        block.extend(std::iter::repeat_n(3, 100_000));
        element(&mut group, id::BLOCK, &block);
        ebml::write_uint(&mut group, id::BLOCK_DURATION, 5);
        element(&mut file, id::BLOCK_GROUP, &group);
        let run = walk(&file, 0, false);
        let alone: Vec<_> = run.reads.iter().filter(|r| r.0 == Read::Alone).collect();
        assert_eq!(alone[0], &(Read::Alone, start, (laced_end - start) as u32), "{alone:?}");
        assert_eq!(alone[1], &(Read::Alone, group_at, (file.len() as u64 - group_at) as u32));
        let grouped = run.steps.iter().any(|s| {
            matches!(s, Step::Block { keyframe: Some(true), duration_ns: Some(5_000_000), .. })
        });
        assert!(grouped, "the group's block, a keyframe with no reference, with its duration");
        assert!(run.lens(Read::Frame).is_empty());
    }

    #[test]
    fn an_element_nobody_reads_past_the_gap_is_walked_past_unread() {
        let mut file = Vec::new();
        cluster(&mut file, 0, &[100]);
        element(&mut file, id::CUES, &vec![0; 4 << 20]);
        let next = file.len() as u64;
        cluster(&mut file, 9, &[100]);
        let run = walk(&file, 0, false);
        let read = run.bytes(&file);
        assert!(read < 1 << 18, "{read} bytes read for a file of {}", file.len());
        assert!(run.reads.iter().any(|r| r.1 == next), "a new chain where the walk went on");
    }

    #[test]
    fn an_element_nobody_reads_under_the_gap_is_read_through() {
        let mut file = Vec::new();
        cluster(&mut file, 0, &[100]);
        element(&mut file, id::CUES, &vec![0; 600 << 10]);
        cluster(&mut file, 9, &[100]);
        let run = walk(&file, 0, false);
        let links: Vec<_> = run.reads.iter().filter(|r| r.0 == Read::Link).collect();
        assert!(links.windows(2).all(|p| p[0].1 + u64::from(p[0].2) == p[1].1), "{links:?}");
        assert_eq!(run.bytes(&file), file.len() as u64);
    }

    #[test]
    fn audio_alone_reads_through_small_video_frames_and_jumps_large_ones() {
        let (small, _) = interleaved(4_000, 2, 300_000);
        let mut d = Drive::new(&small, None);
        d.unlinked = &[VIDEO];
        let run = d.walk(0, false);
        assert!(run.lens(Read::Frame).iter().all(|l| *l <= 400), "audio across a window alone");
        let links: Vec<_> = run.reads.iter().filter(|r| r.0 == Read::Link).collect();
        assert!(links.windows(2).all(|p| p[0].1 + u64::from(p[0].2) == p[1].1));
        let (large, ends) = interleaved(400, 100, 6 << 20);
        let mut d = Drive::new(&large, None);
        d.unlinked = &[VIDEO];
        let run = d.walk(0, false);
        assert!(run.lens(Read::Frame).iter().all(|l| *l <= 400));
        let starts = |at: &u64| run.reads.iter().any(|r| r.0 == Read::Link && r.1 == *at);
        assert!(ends[..2].iter().all(starts), "a new chain past a frame the chain fell short of");
        let read = run.bytes(&large);
        assert!(read <= (large.len() - (6 << 20)) as u64, "{read} of {}", large.len());
        let frames = run.lens(Read::Frame).len() + run.joined.len();
        assert_eq!(run.blocks() + frames, 400, "every audio block");
    }
}
