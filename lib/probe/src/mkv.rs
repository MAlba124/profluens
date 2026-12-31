// App-side setup, the Cues and the track list once per open.
#![allow(clippy::disallowed_methods)]

use profluens_containers::mkv::codec;
use profluens_containers::mkv::ebml::{id, read_element_header, read_vint};
use profluens_containers::mkv::encoding::Step;
use profluens_containers::mkv::reader::block_addition;
use profluens_containers::mkv::top::{HeadWalk, Top};
use profluens_containers::mkv::{
    DemuxError, Parsed, Track, is_audio_family, is_video_family, parse_seek_head, track_family,
};
use profluens_containers::mp4::es::vp9_head;

use crate::at::BEGIN_READ;
use crate::{
    Chroma, Desc, Hdr10Plus, OpenError, SkipWhy, TrackDesc, TrackKind, id_of, plus, ratio,
};

/// Top level elements walked for the first Cluster, as `crate::sniff::head::MkvHeadAt` walks them.
const MAX_TOP: usize = 4096;
/// An element head at most, a 4 octet id and an 8 octet size.
const EL_HEAD: usize = 12;

/// Where the head walk passed the Tags, the Attachments and the Chapters, for a head cut before
/// them whose SeekHead names none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Passed {
    pub(crate) tags: Option<u64>,
    pub(crate) attachments: Option<u64>,
    pub(crate) chapters: Option<u64>,
    /// Damage ended the head ahead of its first Cluster.
    pub(crate) damaged: bool,
}

/// The head [`crate::sniff::head::MkvHeadAt`] reads when `window` holds every element before the
/// first Cluster, no more than `max` long. Its length, the first Cluster and what the walk passed,
/// the head ending before the Attachments once Tracks is read. None for one without Info or
/// Tracks and for one that names a second SeekHead, the machine reads them behind the Clusters.
pub(crate) fn head_in(window: &[u8], max: u64) -> Option<(usize, u64, Passed)> {
    let (mut walk, mut at) = (HeadWalk::new(), 0);
    let (mut cut, mut passed, mut info) = (None, Passed::default(), false);
    for _ in 0..MAX_TOP {
        let h = read_element_header(window, at).ok()?;
        if at == 0 && h.id != id::EBML {
            return None;
        }
        let tracks = walk.tracks();
        // past damage the machine goes on
        let end = match walk.take(h.id, h.size, at as u64, h.data_start as u64) {
            Top::Damage => return None,
            Top::Cluster => {
                let len = cut.unwrap_or(at);
                let hops = parse_seek_head(&window[..len]).is_some_and(|sh| sh.next_head.is_some());
                let whole = info && tracks && !hops && len as u64 <= max;
                return whole.then_some((len, at as u64, passed));
            }
            Top::Within => h.data_start,
            Top::Element { end } => usize::try_from(end).ok()?,
        };
        if h.id == id::ATTACHMENTS {
            passed.attachments = passed.attachments.or(Some(at as u64));
            cut = cut.or(tracks.then_some(at));
        }
        if h.id == id::TAGS {
            passed.tags = passed.tags.or(Some(at as u64));
        }
        if h.id == id::CHAPTERS {
            passed.chapters = passed.chapters.or(Some(at as u64));
        }
        info |= h.id == id::INFO && cut.is_none();
        if end > window.len() {
            return None;
        }
        at = end;
    }
    None
}

/// The DocType of the EBML header leading `head`, None where it states none or is cut.
pub(crate) fn doc_type(head: &[u8]) -> Option<&[u8]> {
    let ebml = read_element_header(head, 0).ok()?;
    if ebml.id != id::EBML {
        return None;
    }
    let end = ebml.data_end().ok()??.min(head.len());
    let mut at = ebml.data_start;
    while at < end {
        let h = read_element_header(head, at).ok()?;
        let next = h.data_end().ok()??;
        if h.id == id::DOC_TYPE {
            return head.get(h.data_start..next).map(profluens_containers::mkv::ebml::read_string);
        }
        at = next;
    }
    None
}

/// Where the Cues lie and the metadata the open reads, absolute, by the SeekHeads and the head's
/// own elements.
pub(crate) fn places(p: &Parsed) -> (Option<u64>, Passed) {
    let ix = p.index;
    let passed = Passed {
        tags: ix.and_then(|ix| ix.tags),
        attachments: ix.and_then(|ix| ix.attachments),
        chapters: ix.and_then(|ix| ix.chapters),
        damaged: false,
    };
    (p.cues_pos(), passed)
}

/// The Cues at the start of `b`, the held bytes from where the SeekHead puts them, as
/// `profluens_containers::mkv::CuesAt` reads them. None when `b` holds less than that read and is
/// not the end of the file.
pub(crate) fn cues_in(
    b: &[u8],
    eof: bool,
    max: u64,
    p: &Parsed,
) -> Option<profluens_containers::mkv::Cues> {
    let hd = &b[..b.len().min(EL_HEAD)];
    if hd.len() < EL_HEAD && !eof {
        return None;
    }
    let Ok(h) = read_element_header(hd, 0) else {
        return Some(profluens_containers::mkv::Cues::default());
    };
    let len = h.size.and_then(|s| (h.data_start as u64).checked_add(s));
    let Some(len) = len.filter(|&len| h.id == id::CUES && len <= max) else {
        return Some(profluens_containers::mkv::Cues::default());
    };
    let len = usize::try_from(len).ok()?;
    if b.len() < len && !eof {
        return None;
    }
    let sh = p.seek_head?;
    let body = &b[..len.min(b.len())];
    Some(profluens_containers::mkv::Cues::parse(body, sh.segment_data_start, sh.timestamp_scale))
}

fn kind_of(family: &str) -> TrackKind {
    match family {
        f if is_video_family(f) => TrackKind::Video,
        f if is_audio_family(f) => TrackKind::Audio,
        f if f.starts_with("subtitle/") => TrackKind::Text,
        _ => TrackKind::Other,
    }
}

fn track(t: &Track, d: &mut Desc) {
    let family = track_family(t);
    let Some(id) = id_of(t.track_number) else {
        return d.skip(t.track_number, family, SkipWhy::TooLarge);
    };
    let kind = kind_of(family);
    let mut out = TrackDesc::new(id, kind, family);
    match family {
        "h264/annexb" | "h265/annexb" => {
            let hevc = family == "h265/annexb";
            (out.head, out.nal_length) =
                match profluens_codec_parsers::record::nal_head_from_config(&t.codec_private, hevc)
                {
                    Ok((head, n)) => (d.put(&head), n as u8),
                    // a VFW track with its header alone, one of Annex B or a broken record plays
                    Err(_) => {
                        let (head, n) = codec::unrecorded_head(&t.codec_private, hevc);
                        (d.put(head), n as u8)
                    }
                };
        }
        _ => out.head = d.put(&t.codec_private),
    }
    out.language = d.put(t.language.as_bytes());
    out.title = d.put(t.name.as_bytes());
    out.default = t.flag_default;
    out.forced = t.flag_forced;
    out.channels = t.channels.min(u32::from(u16::MAX)) as u16;
    out.mpeg_layer = match t.codec_id.as_str() {
        "A_MPEG/L1" => 1,
        "A_MPEG/L2" => 2,
        "A_MPEG/L3" => 3,
        _ => 0,
    };
    out.cue_relative = t.codec_id == "S_TEXT/WEBVTT";
    // an HE-AAC track decodes at its output rate, twice its core rate, stated or signalled, and one
    // with parametric stereo to two channels
    let output = t.output_sampling_frequency;
    out.rate = if output > 0.0 { output } else { t.sampling_frequency } as u32;
    if family == "aac"
        && let Some(asc) = profluens_codec_parsers::asc::parse(&t.codec_private)
    {
        if asc.sbr && output <= 0.0 {
            out.rate = asc.out_rate;
        }
        // parametric stereo the config does not signal, the track alone tells
        let unsignalled = asc.config == 1 && !asc.ps && out.channels == 2;
        if let Some(channels) = asc.channels().filter(|_| !unsignalled) {
            out.channels = channels as u16;
        }
    }
    out.depth = match (kind, family) {
        (TrackKind::Video, "vp9") => {
            // what it leaves out is read from the first block, see `Walk`
            let stated = profluens_codec_parsers::config::vp9_features(&t.codec_private);
            let idc = stated.chroma_format_idc;
            out.chroma = idc.map_or(Chroma::Unknown, |idc| Chroma::from_idc(u32::from(idc)));
            stated.depth.unwrap_or(0)
        }
        (TrackKind::Video, _) => {
            profluens_codec_parsers::config::config_depth(family, &t.codec_private)
        }
        _ => t.bit_depth.min(255) as u8,
    };
    (out.width, out.height, out.crop) = (t.pixel_width, t.pixel_height, t.crop);
    if kind == TrackKind::Video && t.display_width > 0 && t.display_height > 0 {
        // pixels or an aspect ratio, either is the shape the cropped picture is shown at
        let (w, h) = t.crop.of(t.pixel_width, t.pixel_height).unwrap_or_default();
        out.par = ratio(
            u64::from(t.display_width) * u64::from(h),
            u64::from(t.display_height) * u64::from(w),
        );
    }
    out.rotation = t.rotation;
    out.frame_ns = t.default_duration_ns.unwrap_or(0);
    out.bitrate = t.bitrate;
    out.delay_ns = t.codec_delay_ns;
    out.seek_preroll_ns = t.seek_pre_roll_ns;
    out.colour = profluens_containers::mkv::track_colour(t);
    d.push(out);
}

/// The blocks [`begins`] looks at.
const BEGIN_BLOCKS: u32 = 64;
/// What a sound may lie ahead of the picture its Cluster is stamped by, the frames a codec holds
/// back.
const AHEAD_NS: u64 = 100_000_000;

/// The octets of the Cluster at the start of `b`, `u64::MAX` for one that does not say.
pub(crate) fn cluster_len(b: &[u8]) -> Option<u64> {
    let cluster = read_element_header(b, 0).ok().filter(|h| h.id == id::CLUSTER)?;
    Some(cluster.data_end().ok()?.map_or(u64::MAX, |end| end as u64))
}

/// When the Cluster at the start of `b` begins, its Timestamp less the largest delay of a sound
/// track, in ns at `tick` ns a tick. A block of a sound or picture track among the first ones in
/// `b` that lies before it, as pictures of an open group do, is where it begins. [`AHEAD_NS`]
/// earlier where `b` ends ahead of the first block of one of them. None where its Timestamp is
/// not in `b`.
pub(crate) fn begins(b: &[u8], tick: u64, tracks: &[TrackDesc]) -> Option<u64> {
    let cluster = read_element_header(b, 0).ok().filter(|h| h.id == id::CLUSTER)?;
    let end = cluster.data_end().ok()?.map_or(b.len(), |end| end.min(b.len()));
    let shown = |t: &&TrackDesc| matches!(t.kind, TrackKind::Audio | TrackKind::Video);
    let (mut at, mut stamp, mut early, mut blocks) = (cluster.data_start, None, 0i16, 0);
    // a bit for each track, one past the 64th counts as met
    let mut unmet = tracks
        .iter()
        .enumerate()
        .filter(|(_, t)| shown(t))
        .fold(0, |bits, (i, _)| bits | 1u64.checked_shl(i as u32).unwrap_or(0));
    while at < end && blocks < BEGIN_BLOCKS {
        let Ok(h) = read_element_header(&b[..end], at) else { break };
        if h.id == id::CLUSTER {
            break;
        }
        if h.id == id::BLOCK_GROUP {
            at = h.data_start;
            continue;
        }
        let Ok(Some(next)) = h.data_end() else { break };
        if h.id == id::TIMESTAMP {
            let octets = b.get(h.data_start..next).filter(|octets| octets.len() <= 8)?;
            stamp = Some(octets.iter().fold(0u64, |ticks, &octet| ticks << 8 | u64::from(octet)));
        }
        if h.id == id::SIMPLE_BLOCK || h.id == id::BLOCK {
            blocks += 1;
            let of = block_at(&b[h.data_start.min(b.len())..], tracks);
            if let Some((track, rel)) = of.filter(|&(track, _)| shown(&&tracks[track])) {
                unmet &= !1u64.checked_shl(track as u32).unwrap_or(0);
                early = early.min(rel);
            }
        }
        at = next;
    }
    let whole = cluster.data_end().ok()?.is_some_and(|end| at >= end);
    let ahead = if unmet == 0 || whole { 0 } else { AHEAD_NS };
    let delays = tracks.iter().filter(|t| t.kind == TrackKind::Audio).map(|t| t.delay_ns);
    let ticks = stamp?.saturating_sub(u64::from(early.unsigned_abs()));
    let start = ticks.saturating_mul(tick).saturating_sub(delays.max().unwrap_or(0));
    Some(start.saturating_sub(ahead))
}

/// The place in `tracks` of the track the block body `block` belongs to and the ticks it lies
/// from its Cluster's Timestamp.
fn block_at(block: &[u8], tracks: &[TrackDesc]) -> Option<(usize, i16)> {
    let (number, n, _) = read_vint(block, 0).ok()?;
    let rel = block.get(n..n + 2)?;
    let track = tracks.iter().position(|t| u64::from(t.id) == number)?;
    Some((track, i16::from_be_bytes([rel[0], rel[1]])))
}

/// The walk of the first Cluster for [`TrackDesc::hdr10plus`], the depth and chroma a VP9
/// CodecPrivate left out and the rate a sound track states as 0, an element head at a time. A block
/// is read for its frame's lead and its BlockAdditions alone, the frame's bulk is jumped over.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Walk {
    /// The file offset of the next element head.
    at: u64,
    /// Where the Cluster ends, the file's end before its head is read or for an unknown size.
    end: u64,
    /// Whether the Cluster's head was read.
    inside: bool,
    /// The video tracks whose HDR10+ is undecided, a bit by place among the first 64.
    left: u64,
    /// The tracks whose first block is still to state what their head left out, as `left`, a VP9
    /// one's depth or chroma or the rate of a sound.
    heads: u64,
    group: Option<Group>,
    reads: u8,
}

/// A BlockGroup being walked, its track once its Block was read.
#[derive(Clone, Copy, Debug)]
struct Group {
    end: u64,
    track: Option<usize>,
    stream: bool,
    /// The tracks whose T.35 BlockAddID an addition ahead of the Block carries HDR10+ at.
    added: u64,
}

/// Reads a walk makes at most, a first Cluster led by other tracks' blocks stops it.
const WALK_READS: u8 = 8;

impl Walk {
    pub(crate) fn new(first: u64, len: u64, tracks: &[TrackDesc], hdr10plus: bool) -> Walk {
        let mask = |of: &dyn Fn(&TrackDesc) -> bool| {
            let places = tracks.iter().take(64).enumerate().filter(|(_, track)| of(track));
            places.fold(0u64, |mask, (idx, _)| mask | 1 << idx)
        };
        let left = mask(&|track| hdr10plus && plus::may_carry(track));
        let heads = mask(&|t| match t.family {
            "vp9" => t.depth == 0 || t.chroma == Chroma::Unknown,
            "ac3" | "eac3" | "dts" | "mp3" => t.rate == 0,
            _ => false,
        });
        Walk { at: first, end: len, inside: false, left, heads, group: None, reads: 0 }
    }

    /// The most of a read, a VP9 or sound frame's header is its first few bytes.
    fn room(&self) -> usize {
        if self.left == 0 { BEGIN_READ } else { plus::KEY_READ }
    }

    /// The bytes wanted from the next element head on, None when the walk is over.
    pub(crate) fn want(&self) -> Option<(u64, usize)> {
        (self.left | self.heads != 0 && self.at < self.end && self.reads < WALK_READS)
            .then(|| (self.at, (self.end - self.at).min(self.room() as u64) as usize))
    }

    /// Whether `b`, the bytes from the next element head on, `eof` when they run to the file's
    /// end, are enough for [`Walk::step`], the head, a block's lead or BlockAdditions whole.
    pub(crate) fn enough(&self, b: &[u8], eof: bool) -> bool {
        // a head that does not parse from a whole head's bytes never will
        let Ok(h) = read_element_header(b, 0) else { return eof || b.len() >= EL_HEAD };
        let Some(size) = h.size.filter(|_| self.inside) else { return true };
        let total = (h.data_start as u64).saturating_add(size).min(self.end - self.at);
        let room = self.room() as u64;
        let need = match (h.id, self.group.is_some()) {
            // a read starts at the element's head, so half of it holds the lead
            (i, false) if i == id::SIMPLE_BLOCK => total.min(room / 2),
            (i, true) if i == id::BLOCK => total.min(room / 2),
            // a longer one never comes whole and is passed over
            (i, true) if i == id::BLOCK_ADDITIONS && total <= room => total,
            _ => 0,
        };
        eof || b.len() as u64 >= need
    }

    /// Counts a read the walk asked for.
    pub(crate) fn read(&mut self) {
        self.reads += 1;
    }

    /// One element from `b`, its bytes from [`Walk::want`]'s offset, short only at the file's end.
    pub(crate) fn step(&mut self, b: &[u8], p: &Parsed, tracks: &mut [TrackDesc]) {
        let stop = self.end;
        let Ok(h) = read_element_header(b, 0) else { return self.at = stop };
        let size = h.size.map(|s| (h.data_start as u64).saturating_add(s));
        let body = |n: u64| {
            let end = usize::try_from(n).map_or(b.len(), |end| end.min(b.len()));
            &b[h.data_start.min(b.len())..end]
        };
        if !self.inside {
            if h.id != id::CLUSTER {
                return self.at = stop;
            }
            self.inside = true;
            self.end = size.map_or(self.end, |n| self.at.saturating_add(n).min(self.end));
            self.at += h.data_start as u64;
            return;
        }
        // only a Cluster may be of unknown size, the next one ends this
        let Some(n) = size.filter(|_| h.id != id::CLUSTER) else { return self.at = stop };
        let next = self.at.saturating_add(n);
        match (h.id, self.group.as_mut()) {
            (i, None) if i == id::SIMPLE_BLOCK => {
                if let Some(lead) = block_lead(body(n), p, tracks, self.left | self.heads) {
                    let t = lead.track;
                    self.heads &= !lead.head_into(&mut tracks[t], self.heads);
                    if self.left & 1 << t != 0 {
                        tracks[t].hdr10plus = lead.hdr10plus(&tracks[t]);
                        self.left &= !(1 << t);
                    }
                }
            }
            (i, None) if i == id::BLOCK_GROUP => {
                let g = Group { end: next, track: None, stream: false, added: 0 };
                self.group = Some(g);
                self.at += h.data_start as u64;
                return;
            }
            (i, Some(g)) if i == id::BLOCK => {
                let lead = block_lead(body(n), p, tracks, self.left | self.heads);
                if let Some(lead) = &lead {
                    self.heads &= !lead.head_into(&mut tracks[lead.track], self.heads);
                }
                let Some(lead) = lead.filter(|lead| self.left & 1 << lead.track != 0) else {
                    // another track's group, or one decided by now
                    self.at = g.end;
                    return self.group = None;
                };
                g.stream = lead.hdr10plus(&tracks[lead.track]) == Hdr10Plus::Stream;
                g.track = Some(lead.track);
            }
            (i, Some(g)) if i == id::BLOCK_ADDITIONS && n <= b.len() as u64 => {
                g.added |= added(body(n), p, tracks, self.left);
            }
            _ => {}
        }
        self.at = next;
        if let Some(g) = self.group.filter(|g| self.at >= g.end) {
            self.close(g, tracks);
            self.at = g.end;
        }
    }

    /// Decides a BlockGroup still open when the walk ends, cut by the file's end or the reads.
    pub(crate) fn finish(&mut self, tracks: &mut [TrackDesc]) {
        if let Some(g) = self.group {
            self.close(g, tracks);
        }
    }

    fn close(&mut self, g: Group, tracks: &mut [TrackDesc]) {
        if let Some(t) = g.track {
            tracks[t].hdr10plus = match (g.stream, g.added & 1 << t != 0) {
                (true, _) => Hdr10Plus::Stream,
                (false, true) => Hdr10Plus::Addition,
                (false, false) => Hdr10Plus::None,
            };
            self.left &= !(1 << t);
        }
        self.group = None;
    }
}

/// A block of an undecided track.
struct Lead<'a> {
    /// The place of its track.
    track: usize,
    /// The bytes of its frame that were read, none of a laced one.
    frame: &'a [u8],
    /// The same with the frames and the sizes of a laced one.
    laced: &'a [u8],
    /// How the frame is coded, nothing for one stored as it is.
    steps: &'a [Step],
}

/// Enough for the header of a VP9 keyframe or a sound frame behind the few octets header stripping
/// takes off.
const JOINED: usize = 64;

impl Lead<'_> {
    /// A coded frame is not looked at.
    fn hdr10plus(&self, t: &TrackDesc) -> Hdr10Plus {
        let frame = if self.steps.is_empty() { self.frame } else { &[] };
        plus::stream(t.family, t.nal_length, frame)
    }

    /// Fills what `t` has not stated from its frame's header, the depth and the chroma of VP9 or
    /// the rate of a sound, when its bit is among `heads`. The bit, the first block settles it
    /// whatever it is.
    fn head_into(&self, t: &mut TrackDesc, heads: u64) -> u64 {
        let bit = heads & 1 << self.track;
        if bit == 0 {
            return 0;
        }
        let mut joined = [0u8; JOINED];
        let sound = t.family != "vp9";
        let bytes = match self.steps {
            [] if sound => self.laced,
            [] => self.frame,
            [Step::Strip(prefix)] => {
                let bytes = prefix.iter().chain(self.frame);
                let len = joined.iter_mut().zip(bytes).map(|(to, from)| *to = *from).count();
                &joined[..len]
            }
            _ => &[],
        };
        if sound {
            t.rate = crate::es::audio(t.family, bytes).map_or(0, |(rate, _)| rate);
            if let layer @ 1.. = crate::es::mpeg_layer(t.family, bytes) {
                t.mpeg_layer = layer;
            }
        } else if let Some(head) = vp9_head(bytes) {
            t.depth = if t.depth == 0 { head.depth } else { t.depth };
            if t.chroma == Chroma::Unknown {
                t.chroma = Chroma::from_idc(u32::from(head.chroma));
            }
        }
        bit
    }
}

/// `block` when it is of a track among `left`.
fn block_lead<'a>(
    block: &'a [u8],
    p: &'a Parsed,
    tracks: &[TrackDesc],
    left: u64,
) -> Option<Lead<'a>> {
    let (number, n, _) = read_vint(block, 0).ok()?;
    let flags = *block.get(n + 2)?;
    let i = tracks.iter().take(64).position(|t| u64::from(t.id) == number)?;
    if left & 1 << i == 0 {
        return None;
    }
    let mt = p.tracks.iter().find(|t| t.track_number == number);
    let steps = mt.map_or(&[][..], |mt| &mt.coding.frames);
    let readable = mt.is_some_and(|mt| mt.coding.refused.is_none());
    let laced = block.get(n + 3..).filter(|_| readable).unwrap_or_default();
    let frame = if flags & 0x06 == 0 { laced } else { &[] };
    Some(Lead { track: i, frame, laced, steps })
}

/// The undecided video tracks whose T.35 BlockAddID `additions` carries HDR10+ at, a bit by place.
fn added(additions: &[u8], p: &Parsed, tracks: &[TrackDesc], left: u64) -> u64 {
    let mut out = 0;
    for (i, t) in tracks.iter().take(64).enumerate().filter(|&(i, _)| left & 1 << i != 0) {
        let Some(mt) = p.tracks.iter().find(|m| m.track_number == u64::from(t.id)) else {
            continue;
        };
        if block_addition(additions, mt.t35_add_id).is_some_and(|r| plus::is_plus(&additions[r])) {
            out |= 1 << i;
        }
    }
    out
}

/// The head and what lies `behind` the Clusters parsed once for every run's demuxer.
pub(crate) fn parse(head: &[u8], behind: &[u8]) -> Result<Parsed, OpenError> {
    Parsed::of_parts(head, behind).map_err(|e| match e {
        DemuxError::TracksIncomplete => OpenError::NoTracks,
        _ => OpenError::Malformed { at: 0 },
    })
}

/// The tracks and the duration of the head, the TrackUID of each track described.
pub(crate) fn describe(p: &Parsed, d: &mut Desc) -> Result<(u64, Vec<u64>), OpenError> {
    let mut uids = Vec::with_capacity(p.tracks.len());
    for t in &p.tracks {
        let n = d.tracks.len();
        track(t, d);
        if d.tracks.len() > n {
            uids.push(t.uid);
        }
    }
    if d.tracks.is_empty() {
        return Err(OpenError::NoStreams);
    }
    Ok((p.duration_ns.unwrap_or(0), uids))
}
