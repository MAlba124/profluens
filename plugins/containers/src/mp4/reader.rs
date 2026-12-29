//! The MP4 demux engine (ISO/IEC 14496-12). [`Mp4Reader::new`] resolves the `moov` sample
//! tables up front and keeps them in the file's shape ([`crate::mp4::stbl`]), then the whole file
//! is pushed and each sample is sliced out of the retained input chunks by absolute offset.
//! Fragmented movies walk `moof`/`mdat` instead.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};
use std::sync::Arc;

use profluens_codec_parsers::h264parse;
use profluens_codec_parsers::rap::{self, NalSyntax};
use profluens_core::ctx::Disposition;
use profluens_core::memory::{Demand, IO_DEPTH_BYTES, Known, Memory};
pub use profluens_core::pipeline::CAPTION_REACH as CAPTION_REACH_NS;
use profluens_core::pipeline::{Caption, Index, IndexEntry};
use profluens_core::time::Timestamp;

use crate::inflate::InflateError;
use crate::mkv::ReframeError;
use crate::mp4::boxes::{self, BoxError, BoxHeader};
use crate::mp4::cmov;
use crate::mp4::codec::{self, Reframer, SampleEntry};
use crate::mp4::edit::{self, EditList, EditRefusal, MAX_EDITS};
use crate::mp4::frag::{self, Brief, FragmentRef, MAX_FRAGMENT_HEAD, OUTSIDE, Rest, Sidx, Trex};
use crate::mp4::list::{self, Found, Places, Rows};
use crate::mp4::look::Look;
pub use crate::mp4::stbl::SampleId;
use crate::mp4::stbl::{
    Again, Cursor, Ends, Group, Keys, Seeker, TrackIter, TrackTable, stsc_rows,
};
use stein_arena::ArenaError;

/// The most a pushed restart steps back of the keyframe for a caption that is not up yet. It is
/// read in order, with all the pictures behind it, and a track stored ahead of a film would have
/// each seek read the film from its start. 16 s of an 8 Mbit/s film.
pub(crate) const NEXT_CAPTION_BYTES: u64 = 16 << 20;

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Mp4Error {
    Box(BoxError),
    Missing(&'static str),
    Unsupported(&'static str),
    FragmentTooLarge {
        limit: u64,
    },
    InitChanged,
    Inconsistent(&'static str),
    NoConfigRecord {
        entry: boxes::FourCc,
    },
    NotPrerolled,
    SampleDropped {
        track: usize,
        cause: ReframeError,
    },
    SamplePastEnd {
        offset: u64,
        size: u32,
    },
    /// The file of `len` octets ends ahead of what its boxes state.
    CutShort {
        len: u64,
    },
    TooManySamples {
        limit: usize,
    },
    TooManyTracks {
        limit: usize,
    },
    Index(ArenaError),
    EditList {
        track: u32,
        refused: EditRefusal,
    },
    OtherCodec {
        track: u32,
        entry: boxes::FourCc,
    },
    /// Samples of the track lie in another file its data references name.
    Elsewhere {
        track: u32,
    },
    /// The `dcom` of a compressed movie names what is not read.
    Compression {
        named: boxes::FourCc,
    },
    /// A compressed movie does not inflate.
    Movie(InflateError),
}

/// A track of the movie left out for what its boxes state, the rest play.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct TrackSkipped(pub Mp4Error);

impl std::fmt::Display for TrackSkipped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}, its track is left out", self.0)
    }
}

impl std::error::Error for TrackSkipped {}

/// The most samples one file may describe, about 24 h of 60 fps video and two AAC tracks.
/// Run-length tables let a tiny head declare billions. The tables are held as stated and cost
/// what their boxes do, the limit bounds the walk of every sample an open checks them by, so
/// an embedder that knows the file length passes it in [`Limits`].
pub const MAX_SAMPLES: usize = 1 << 24;

/// What one reader may take into its sample tables, across all its tracks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// The file length when known. Samples hold at most four times its octets, so a 76 octet
    /// table cannot declare millions. A sample past it is a truncated file's tail and is left out.
    pub file_len: Option<u64>,
    /// The most samples, capped at [`MAX_SAMPLES`].
    pub samples: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { file_len: None, samples: MAX_SAMPLES }
    }
}

pub const MAX_TRACKS: usize = 256;

/// The window a pulled walk paces its video and audio tracks by. A track is taken while its
/// next lies within [`PACE_SLACK`] windows past the slowest one's, so they stay under
/// [`PACE_BOUND_NS`] apart wherever the file stores them, below what core's links grow to. A
/// file whose tracks lie within 4 s, chunks a second apart or a few seconds of edit between
/// them, is walked in file order, the links carry that.
pub(crate) const PACE_NS: u64 = 500_000_000;
/// The windows a track may lead the slowest one by before the walk holds it.
pub(crate) const PACE_SLACK: u64 = 8;
/// The windows a held track leads the slowest one by when it runs again, so each side reads
/// some 2.5 s a turn.
pub(crate) const PACE_RESUME: u64 = 4;
/// The most the tracks of a paced walk lie apart in time. Public for the tests.
pub const PACE_BOUND_NS: u64 = (PACE_SLACK + 1) * PACE_NS;
const _: () = assert!(PACE_BOUND_NS < profluens_core::weave::MAX_INTERLEAVE.0);

/// The most `trak` boxes a `moov` walk looks at, resolved or not. Leaves room for broken or
/// unsupported ones beside [`MAX_TRACKS`], a flood of them ends the walk.
pub const MAX_TRAKS: usize = 2 * MAX_TRACKS;

/// An audio track has a sync sample every packet, so its index is thinned to this.
pub const MAX_INDEX_ENTRIES: usize = 8_192;

/// The places the index names ahead of its first entry are this far apart, further where they
/// would be more than [`MAX_LEAD`].
const LEAD_STEP_NS: u64 = 1_000_000_000;
const MAX_LEAD: u64 = 256;

/// The most captions an index names across its text tracks, 8 MiB of them. An empty sample
/// costs the file no octet, so the file length does not bound them.
pub const MAX_CAPTIONS: usize = 1 << 18;

impl std::fmt::Display for Mp4Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Mp4Error::Box(e) => write!(f, "mp4demux: malformed box, {e}"),
            Mp4Error::Missing(what) => write!(f, "mp4demux: required box/table missing, {what}"),
            Mp4Error::Unsupported(what) => write!(f, "mp4demux: cannot read {what}"),
            Mp4Error::FragmentTooLarge { limit } => {
                write!(f, "mp4demux: a moof or an init segment is larger than {limit} octets")
            }
            Mp4Error::InitChanged => {
                f.write_str("mp4demux: an init segment in the stream describes other tracks")
            }
            Mp4Error::Inconsistent(what) => {
                write!(f, "mp4demux: inconsistent sample table, {what}")
            }
            Mp4Error::NoConfigRecord { entry } => write!(
                f,
                "mp4demux passthrough: '{}' entry has no avcC/hvcC record (in-band avc3/hev1 \
                 parameter sets), nothing to hand Matroska as CodecPrivate",
                entry.escape_ascii()
            ),
            Mp4Error::NotPrerolled => {
                f.write_str("mp4demux: started before preroll resolved the tables")
            }
            Mp4Error::SampleDropped { track, cause } => {
                write!(f, "mp4demux: dropping malformed sample on track {track}, {cause}")
            }
            Mp4Error::SamplePastEnd { offset, size } => write!(
                f,
                "mp4demux: the sample of {size} bytes at {offset} runs past the end of the file"
            ),
            Mp4Error::CutShort { len } => {
                write!(
                    f,
                    "mp4demux: the file is cut short, it ends at octet {len} inside its media"
                )
            }
            Mp4Error::TooManySamples { limit } => {
                write!(f, "mp4demux: the sample tables describe more than {limit} samples")
            }
            Mp4Error::TooManyTracks { limit } => {
                write!(f, "mp4demux: the movie holds more than {limit} tracks")
            }
            Mp4Error::Index(e) => write!(f, "mp4demux: reserving the sample index, {e}"),
            Mp4Error::EditList { track, refused } => {
                write!(f, "mp4demux: track {track} edit list, {refused}")
            }
            Mp4Error::OtherCodec { track, entry } => write!(
                f,
                "mp4demux: track {track} turns to samples of another codec, '{}', they are left \
                 out",
                entry.escape_ascii()
            ),
            Mp4Error::Elsewhere { track } => write!(
                f,
                "mp4demux: samples of track {track} are in another file, they are left out"
            ),
            Mp4Error::Compression { named } => {
                write!(f, "mp4demux: cannot read a moov compressed as '{}'", named.escape_ascii())
            }
            Mp4Error::Movie(e) => write!(f, "mp4demux: the compressed moov does not inflate, {e}"),
        }
    }
}

impl std::error::Error for Mp4Error {}

impl From<BoxError> for Mp4Error {
    fn from(e: BoxError) -> Self {
        Mp4Error::Box(e)
    }
}

/// 24 octets, a sample as the tables give it. Only a fragment's run holds them.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    /// The leg of the edit list it is of, the file offset and in the low octet the track index,
    /// below [`MAX_TRACKS`]. Ascending is file order, then track, each leg behind the one before.
    pub(crate) place: u64,
    pub(crate) dts: i64,
    /// `pts - dts`, the composition offset.
    cts: i32,
    /// The size in the low 30 bits, sync and hidden above.
    size_flags: u32,
}

const _: () = assert!(size_of::<Sample>() == 24);
const _: () = assert!(MAX_TRACKS <= 1 << Sample::TRACK_BITS);

impl Sample {
    pub(crate) const TRACK_BITS: u32 = 8;
    /// The sizes held, as FFmpeg's index entry holds them.
    pub const MAX_SIZE: u32 = (1 << 30) - 1;
    /// The offsets held.
    pub const MAX_OFFSET: u64 = (1 << Self::OFFSET_BITS) - 1;
    pub(crate) const OFFSET_BITS: u32 = 64 - Self::TRACK_BITS - Self::LEG_BITS;
    /// What tells the legs of an edit list apart, see [`crate::mp4::stbl`].
    pub(crate) const LEG_BITS: u32 = MAX_EDITS.ilog2();
    const SYNC: u32 = 1 << 30;
    const HIDDEN: u32 = 1 << 31;

    /// A sample of track `track_index`, below [`MAX_TRACKS`], its times in media ticks.
    /// Refused past [`Sample::MAX_SIZE`] or [`Sample::MAX_OFFSET`], and with times further
    /// apart than a composition offset states.
    pub fn new(
        track_index: u16,
        offset: u64,
        size: u32,
        dts: i64,
        pts: i64,
        sync: bool,
    ) -> Result<Sample, Mp4Error> {
        if size > Self::MAX_SIZE {
            return Err(Mp4Error::Inconsistent("a sample of 1 GiB or more"));
        }
        if offset > Self::MAX_OFFSET {
            return Err(Mp4Error::Inconsistent("a sample offset past 2^46"));
        }
        if usize::from(track_index) >= MAX_TRACKS {
            return Err(Mp4Error::Inconsistent("a sample of a track past the most resolved"));
        }
        let cts = pts.checked_sub(dts).and_then(|by| i32::try_from(by).ok());
        let cts = cts.ok_or(Mp4Error::Inconsistent("a composition offset past 32 bits"))?;
        let place = offset << Self::TRACK_BITS | u64::from(track_index);
        Ok(Sample { place, dts, cts, size_flags: size | if sync { Self::SYNC } else { 0 } })
    }

    pub fn track(&self) -> usize {
        (self.place & ((1 << Self::TRACK_BITS) - 1)) as usize
    }

    pub fn track_index(&self) -> u16 {
        self.track() as u16
    }

    pub fn offset(&self) -> u64 {
        self.at() & Self::MAX_OFFSET
    }

    /// Its place in the walk of the tables, the file offset but for one shown again.
    pub(crate) fn at(&self) -> u64 {
        self.place >> Self::TRACK_BITS
    }

    pub(crate) fn put_in(&mut self, leg: u16) {
        self.place |= u64::from(leg) << (Self::OFFSET_BITS + Self::TRACK_BITS);
    }

    pub fn size(&self) -> u32 {
        self.size_flags & Self::MAX_SIZE
    }

    /// Decode time in media ticks, moved by the edit list. Signed, an edit that trims the
    /// composition lead makes the first DTS negative (the ffmpeg convention).
    pub fn dts(&self) -> i64 {
        self.dts
    }

    /// Presentation time in media ticks on the edit list's timeline. Signed.
    pub fn pts(&self) -> i64 {
        self.dts.saturating_add(i64::from(self.cts))
    }

    pub fn sync(&self) -> bool {
        self.size_flags & Self::SYNC != 0
    }

    /// Needed by referring samples but left out by the edit list. Leaves as `DECODE_ONLY`.
    pub fn hidden(&self) -> bool {
        self.size_flags & Self::HIDDEN != 0
    }

    pub(crate) fn hide(&mut self) {
        self.size_flags |= Self::HIDDEN;
    }

    /// Both times `by` earlier.
    pub(crate) fn back(&mut self, by: i64) {
        self.dts = self.dts.saturating_sub(by);
    }

    /// Presents at `pts`, the decode time moved as far.
    pub(crate) fn present_at(&mut self, pts: i64) {
        self.dts = self.dts.saturating_add(pts.saturating_sub(self.pts()));
    }
}

impl std::fmt::Debug for Sample {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sample")
            .field("track_index", &self.track_index())
            .field("offset", &self.offset())
            .field("size", &self.size())
            .field("dts", &self.dts())
            .field("pts", &self.pts())
            .field("sync", &self.sync())
            .field("hidden", &self.hidden())
            .finish()
    }
}

/// What a track of a codec no family names holds, by its handler (8.4.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unnamed {
    /// Pictures of the track's size.
    Picture,
    Sound {
        /// The channels its sample entry states, 0 for unknown.
        channels: u32,
    },
}

#[derive(Clone, Debug)]
pub struct Track {
    pub track_id: u32,
    pub timescale: u32,
    /// The length its `mdhd` or edits state, a video's at least to the end of its last picture on
    /// the clock of [`Track::stamp_ns`]. 0 for unknown.
    pub duration_ns: u64,
    /// The first presented edit's `media_time` in media ticks (8.6.6). For audio of a family
    /// with priming this is the encoder's priming, for one without it is media the edit cuts. A
    /// fragment's samples have it taken off and the empty edits ahead of the edit added.
    pub media_time: i64,
    pub edit_refused: Option<EditRefusal>,
    /// Some of its samples are in another file and left out, their time stays.
    pub elsewhere: bool,
    /// Its edits go back in media time and show samples again, which a source that reads any
    /// range gives. A pushed one gives those up to the first that goes back.
    pub goes_back: bool,
    /// Those that lie past the length its `tkhd` states are left out.
    pub ends_early: bool,
    /// Its samples have the times they decode at alone, no `ctts`, and its SPS states pictures out
    /// of that order. The demuxer puts out the times they show at.
    pub decode_timed: bool,
    /// The entry of the track's first samples.
    pub entry: SampleEntry,
    /// None for a track of a known family, of another handler and for a chapter's images.
    pub unnamed: Option<Unnamed>,
    /// The entries its later samples turn to, in the order they do (8.5.2, 8.7.4), and the ticks
    /// each one's frames decode to as [`Track::frame_decodes`]. See [`Track::entry_at`].
    pub(crate) others: Vec<(SampleEntry, u32)>,
    /// The place of each entry of the `stsd` a fragment may name, empty where all are the first.
    pub(crate) named: Vec<u16>,
    pub width: u32,
    pub height: u32,
    /// Degrees clockwise the picture is turned to show, from the track header's matrix.
    pub rotation: u16,
    pub language: [u8; 3],
    /// The `udta` name, else the `hdlr` name unless it is a muxer's generic handler word.
    pub title: String,
    pub language_tag: String,
    pub enabled: bool,
    pub alternate_group: i16,
    pub disposition: Disposition,
    pub forced: bool,
    /// Bits a second, the entry's stated avgBitrate, else its sample sizes summed over the
    /// media's duration. 0 for unknown, a fragmented track's samples are not in the head.
    pub bitrate: u64,
    /// The sample delta most samples take in media ticks, the `stts` one, else a fragmented
    /// movie's `trex` default. 0 for unknown.
    pub frame_ticks: u32,
    /// The delay of audio without priming, what the first edit cuts of the sample it splits,
    /// else the whole media time where no edit was followed on the tables, 0 for unknown.
    pub(crate) cut_delay: i64,
    /// The ticks every frame decodes to where the codec fixes it, AAC, AC-3, E-AC-3 and MPEG
    /// audio, else 0.
    pub(crate) frame_decodes: u32,
    /// Where an audio track's real audio ends in ns on the clock of [`Track::stamp_ns`] less
    /// [`Track::delay_ticks`], the end of its last edit, else what an iTunSMPB item states for
    /// the movie's one AAC track. 0 for unknown and for a track of another kind.
    pub audio_end_ns: u64,
    /// The media ticks the first edit starts at on the movie's timeline, 0 without one.
    pub(crate) lead: i64,
    /// True when the edit list presents more than one media segment.
    pub(crate) multi_edit: bool,
}

impl Track {
    pub fn family(&self) -> &'static str {
        self.entry.family
    }

    /// The entry at `place` of those the samples name, 0 for the first, the first too for a
    /// place past them. See [`ResolvedSample::entry`].
    pub fn entry_at(&self, place: u16) -> &SampleEntry {
        let other = usize::from(place).checked_sub(1).and_then(|other| self.others.get(other));
        other.map_or(&self.entry, |other| &other.0)
    }

    /// The place of entry `index` of the `stsd`, counted from 1 as a `tfhd` and a `trex` do. The
    /// first for one there is none of.
    pub(crate) fn place_of(&self, index: u32) -> u16 {
        let at = (index as usize).checked_sub(1);
        at.and_then(|at| self.named.get(at)).copied().unwrap_or(0)
    }

    /// Makes the track of its entry `place`, which takes the place of the first.
    fn turn_to(&mut self, place: u16) {
        let other = usize::from(place).checked_sub(1).and_then(|other| self.others.get_mut(other));
        let Some((entry, ticks)) = other else { return };
        std::mem::swap(&mut self.entry, entry);
        std::mem::swap(&mut self.frame_decodes, ticks);
        for named in self.named.iter_mut().filter(|named| [0, place].contains(named)) {
            *named = place - *named;
        }
        if self.entry.width != 0 && self.entry.height != 0 {
            (self.width, self.height) = (self.entry.width, self.entry.height);
        }
    }

    pub fn codec_head(&self) -> &[u8] {
        &self.entry.codec_head
    }

    pub fn reframer(&self) -> &Reframer {
        &self.entry.reframer
    }

    /// The delay an audio track declares, in media ticks, and zero for any other. Audio is
    /// stamped in media time with the priming declared as delay, like Matroska's `CodecDelay`
    /// (RFC 9559 5.1.4.1.25), and the decoder cuts what falls before zero. Audio of a family
    /// without priming keeps only the sample its first edit splits, behind an empty edit only PCM,
    /// and declares what the edit cuts of it, less than that sample. [`Tables::tracks_of`] finds
    /// that sample by decode time among every sample the tables state, so it declares what the
    /// folded tables do but for a track of a sample an entry whose `ctts` offsets are not all 0
    /// and for a file whose end cuts samples the tables state. Where the tables of a movie that
    /// is not fragmented state no sample, no time or no chunk that holds one, as a head rebuilt
    /// without its tables does, it declares 0, unknown. PCM whose edits are followed
    /// declares none, no decoder comes behind it and the demuxer cuts it.
    pub fn delay_ticks(&self) -> i64 {
        // nothing cut, whatever the kind
        if self.media_time <= 0 && self.cut_delay == 0 {
            return 0;
        }
        match self.kind() {
            TrackKind::Audio if self.entry.pcm.is_some() && self.edit_refused.is_none() => 0,
            TrackKind::Audio if primes(self.entry.family) => self.media_time.max(0),
            TrackKind::Audio => self.cut_delay,
            _ => 0,
        }
    }

    /// Refuses edits that show no sample of the media, which ends at `ends`. Not one edit inside
    /// one sample, whose stamps the shift gives and whose end the edit does.
    fn unshown(&mut self, ends: i64) {
        let inside = self.lead == 0 && !self.multi_edit && self.edit_refused.is_none();
        if inside && self.audio_end_ns != 0 && ends > self.media_time {
            return;
        }
        self.edit_refused = Some(EditRefusal::NothingPresented);
        self.audio_end_ns = 0;
    }

    /// What the first edit cuts of the sample it splits, of audio without priming.
    pub fn split_ticks(&self) -> i64 {
        self.cut_delay
    }

    pub fn stamp_ns(&self, pts: i64) -> u64 {
        ticks_to_ns(pts.saturating_add(self.delay_ticks()), self.timescale)
    }

    /// The ticks a fragment's sample shows ahead of its media time, the first edit's media time
    /// less the empty edits before it.
    pub(crate) fn ahead(&self) -> i64 {
        self.media_time.saturating_sub(self.lead)
    }

    /// When the first edit of PCM or captions is shown, what lies ahead of it is cut. 0 where the
    /// list is not followed, which cuts no caption.
    pub(crate) fn cut_from(&self) -> i64 {
        match self.edit_refused {
            None => self.lead,
            Some(_) if self.is_text() => i64::MIN,
            Some(_) => 0,
        }
    }

    /// When the first edit is shown where it cuts priming off audio behind an empty edit. The
    /// delay cuts up to 0 alone, so none of it.
    pub(crate) fn late_priming(&self) -> Option<i64> {
        (primes(self.entry.family) && self.lead > 0).then_some(self.lead)
    }

    /// Where the first edit of a video track is shown. A fragment's pictures that end before it
    /// are decoded and not shown (8.6.6). None without an edit that moves the track.
    pub(crate) fn shown_from(&self) -> Option<i64> {
        let moved = self.media_time != 0 || self.lead != 0;
        (moved && self.kind() == TrackKind::Video).then_some(self.lead)
    }

    /// Whether the movie lasts as long as this track, no chapter track or one of a codec not
    /// known, see [`length_ns`].
    fn plays(&self) -> bool {
        self.kind() != TrackKind::Other || self.is_text()
    }

    pub fn is_text(&self) -> bool {
        self.entry.family.starts_with("subtitle/")
    }

    /// The ticks an audio sample of entry `place` decodes to, the codec's frame where it fixes
    /// one, else `stated`, what the timing tables give. A muxer shortens the last frame's `stts`
    /// delta to the real end and stretches a first `trun` duration over a gap, the frame decodes
    /// whole.
    fn decodes(&self, place: u16, stated: impl FnOnce() -> Option<i64>) -> Option<i64> {
        let other = usize::from(place).checked_sub(1).and_then(|other| self.others.get(other));
        match other.map_or(self.frame_decodes, |other| other.1) {
            0 => stated(),
            frame => Some(i64::from(frame)),
        }
    }

    pub fn kind(&self) -> TrackKind {
        track_kind(self.entry.family)
    }

    /// The decoder pre-roll ahead of a seek target in ns, from `profluens_audio::RESTARTS`.
    pub fn pre_roll_ns(&self) -> u64 {
        // an SBR frame is 1024 samples of the core rate, the entry states the output rate
        let core = match self.entry.family {
            "aac" => profluens_codec_parsers::asc::parse(&self.entry.config_record).map(|a| a.rate),
            _ => None,
        };
        pre_roll_ns(self.entry.family, core.unwrap_or(self.entry.sample_rate), self.timescale)
    }
}

/// Whether audio of `family` keeps what lies before its first edit as the decoder's priming.
fn primes(family: &str) -> bool {
    matches!(family, "aac" | "opus" | "ac3" | "eac3" | "mp3" | "flac" | "vorbis" | "dts" | "truehd")
}

/// At the sample entry's rate, else the media timescale, else 48 kHz, since `lead_of` takes a
/// rate of 0 for 1 Hz and an AAC track stating neither would restart 1024 s early.
fn pre_roll_ns(family: &str, sample_rate: u32, timescale: u32) -> u64 {
    let rate = [sample_rate, timescale].into_iter().find(|r| *r != 0).unwrap_or(48_000);
    profluens_audio::lead_of(family, u64::from(rate), 0, None).pre_roll
}

/// Outside semver, for the examples and tests.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemuxPool {
    pub bytes: u64,
    pub largest: u64,
    pub held: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TrackKind {
    Video,
    Audio,
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Restart {
    pub to_byte: u64,
    pub at_ns: u64,
}

pub struct Tables {
    tracks: Vec<Track>,
    /// Each track's sample tables as the file states them, see [`crate::mp4::stbl`]. A sample is
    /// read out of them, none is held.
    stbl: Vec<TrackTable>,
    /// The samples the tables hold, those an edit list leaves out and those past the end of
    /// the file not counted.
    count: usize,
    rules: Vec<Rule>,
    frag: Option<FragTables>,
    /// Tracks left out for a missing sample table or a `track_ID` an earlier track took.
    skipped: u32,
    /// What the first `trak` that does not resolve states.
    broken: Option<Mp4Error>,
    /// `trak` boxes past [`MAX_TRAKS`] were not looked at.
    unread: bool,
    /// See [`is_quicktime`].
    quicktime: bool,
    /// The `track_ID` of each track whose sample tables do not hold together.
    left_out: Vec<u32>,
}

struct FragTables {
    trex: Vec<Trex>,
    fragments: Vec<FragmentRef>,
    /// Those of `fragments` a restart may take, each when its key is shown, where a `sidx` tells
    /// them apart. None where all are.
    points: Option<Vec<FragmentRef>>,
    /// The `sidx` atoms of the head that list the pictures, each with its anchor.
    led: Vec<(Sidx, u64)>,
    /// What the lists state of each track, and the first fragment of each `sidx`.
    rows: Vec<Rows>,
    anchors: Vec<u64>,
    /// Where the samples the `moov` holds of each track end, a fragment without a `tfdt` goes on
    /// there (8.8.12).
    ends: Vec<u64>,
    /// What the first fragment and the last say of the others.
    known: Found,
    start: u64,
    duration_ns: u64,
    /// A `sidx` or an `mfra` listed every fragment, else those past the last listed are unknown.
    whole: bool,
}

impl std::fmt::Debug for Tables {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Tables {{ tracks: {}, samples: {} }}", self.tracks.len(), self.count)
    }
}

/// The octets the samples of a file may state for each octet of it they lie on. Movies show media
/// twice and give one track's to another, more would be output the input does not bound.
pub(crate) const MAX_SHARE: u64 = 4;

/// The file octets left for samples, [`MAX_SHARE`] times its length.
#[derive(Clone, Copy)]
pub(crate) struct Room {
    end: u64,
    left: u64,
}

impl Default for Room {
    fn default() -> Self {
        Room { end: u64::MAX, left: u64::MAX }
    }
}

impl Room {
    pub(crate) fn of(file_len: Option<u64>) -> Self {
        file_len.map_or(Room::default(), |end| Room { end, left: end.saturating_mul(MAX_SHARE) })
    }

    pub(crate) fn end(&self) -> u64 {
        self.end
    }

    pub(crate) fn left(&self) -> u64 {
        self.left
    }

    pub(crate) fn take(&mut self, bytes: u64) {
        self.left -= bytes;
    }

    /// Takes `octets` of samples. Past those left the samples overlap, so the index never holds
    /// more of them than [`MAX_SHARE`] for a file octet.
    pub(crate) fn spend(&mut self, octets: u64) -> Result<(), Mp4Error> {
        let left = self.left.checked_sub(octets);
        self.left = left.ok_or(Mp4Error::Inconsistent("samples overlap in the file"))?;
        Ok(())
    }

    /// False for a sample past the end, a truncated file's tail.
    pub(crate) fn admits(&mut self, offset: u64, size: u32) -> Result<bool, Mp4Error> {
        if offset.saturating_add(u64::from(size)) > self.end {
            return Ok(false);
        }
        self.spend(u64::from(size))?;
        Ok(true)
    }
}

#[derive(Clone, Copy)]
struct Rule {
    kind: TrackKind,
    /// [`Track::is_text`], told once as `kind` is.
    text: bool,
    timescale: u32,
    /// The priming a seek starts ahead of its point, none for a family that cuts its lead.
    delay_ticks: i64,
    pre_roll_ns: u64,
    /// The NAL syntax and length size a sample's random access is read by.
    rap: Option<(NalSyntax, u8)>,
}

impl Rule {
    /// The time a gate takes a sample presented at `pts` at, `shift` nanoseconds taken off.
    fn stamp(&self, pts: i64, shift: i128) -> u64 {
        let ns = ticks_to_ns(pts.saturating_add(self.delay_ticks), self.timescale);
        (i128::from(ns) - shift).clamp(0, i128::from(u64::MAX)) as u64
    }
}

/// Whether sample `id` is a sync sample its NAL types said is no random access point.
fn false_key(false_keys: &[SampleId], id: SampleId) -> bool {
    false_keys.binary_search(&id).is_ok()
}

/// What [`Mp4Reader::drop_false_keys`] did to the index it was given.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum IndexDrop {
    /// Nothing it holds changed.
    Same,
    /// Its entries changed in place.
    Patched,
    /// It is thinned and worn down, see [`Built::worn`], [`Mp4Reader::seek_index`] builds it
    /// again.
    Rebuild,
}

/// The lead track of the index [`Mp4Reader::seek_index`] built last, and what its false keys
/// found since took of it.
#[derive(Clone, Copy, Default)]
struct Built {
    /// Its sync samples not known false, and the entries taken of them.
    keys: u64,
    entries: u64,
    /// Its false keys found since, and the entries they took out.
    found: u64,
    dropped: u64,
}

impl Built {
    /// A thinned index, its entries taken of every few keys, holds none in place of an entry
    /// taken out. It is built again once a quarter of its keys are found false, which leaves
    /// a thinned index at most log 4/3 of the keys over a file. Else once a quarter of its
    /// entries are, of at least 1024 false keys each time.
    fn worn(&self) -> bool {
        let thinned = self.keys > MAX_INDEX_ENTRIES as u64;
        let entries = self.entries.max(MAX_INDEX_ENTRIES as u64 / 2);
        thinned && (4 * self.found >= self.keys || 4 * self.dropped >= entries)
    }
}

/// A false key of a track and the last sync sample before it that is none, the answer a
/// walk back past the false key takes, see [`Tables::key_before`].
#[derive(Clone, Copy)]
struct Prior {
    of: SampleId,
    key: Option<(SampleId, Sample)>,
}

#[cfg(test)]
thread_local! {
    /// Keys and entries the seek index visited on this thread, for a test to bound.
    static INDEX_STEPS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn index_steps(steps: u64) {
    INDEX_STEPS.with(|count| count.set(count.get() + steps));
}

#[cfg(not(test))]
fn index_steps(_steps: u64) {}

#[cfg(test)]
thread_local! {
    /// `trak` boxes a `moov` walk looked at on this thread, for a test to bound.
    static TRAKS_SEEN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn trak_seen() {
    TRAKS_SEEN.with(|count| count.set(count.get() + 1));
}

#[cfg(not(test))]
fn trak_seen() {}

/// Every sample of the tables in file order, see [`Tables::samples`].
pub struct Samples<'a> {
    stbl: &'a [TrackTable],
    cursor: Cursor,
    left: usize,
}

impl Iterator for Samples<'_> {
    type Item = Sample;

    fn next(&mut self) -> Option<Sample> {
        let (_, s) = self.cursor.peek()?;
        self.cursor.advance(self.stbl);
        self.left = self.left.saturating_sub(1);
        Some(s)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.left, Some(self.left))
    }
}

impl ExactSizeIterator for Samples<'_> {}

#[derive(Clone, Copy)]
struct Pick {
    best: (u64, i64),
    first: (u64, i64),
    /// A caption track's first sample behind the point.
    next: (u64, i64),
}

/// The largest tick count [`ticks_to_ns`] stamps at or before `ns`, compared in ticks
/// to keep the division out of a scan of every sample.
fn ticks_at_or_before(ns: u64, timescale: u32) -> i64 {
    if timescale == 0 {
        return ns.min(i64::MAX as u64) as i64;
    }
    let ticks = ((u128::from(ns) + 1) * u128::from(timescale) - 1) / 1_000_000_000;
    ticks.min(i64::MAX as u128) as i64
}

impl Tables {
    /// The tracks and the sample tables of a head through `moov`, see [`Mp4Reader::bounded`].
    // Cold path, once per file.
    #[allow(clippy::disallowed_methods)]
    pub fn resolve(head: &[u8], mfra: &[u8], limits: Limits) -> Result<Tables, Mp4Error> {
        let quicktime = is_quicktime(head);
        let moov = find_moov(head)?.ok_or(Mp4Error::Missing("moov"))?;
        let mut movie = resolve_moov(moov.body(head), quicktime, Some(limits))?;
        let trex = movie.trex.as_deref();
        let first_moof =
            trex.and_then(|trex| fragment_rates(head, moov.end, &mut movie.tracks, trex));
        let rules = rules_of(&movie.tracks);
        let frag = movie.trex.map(|trex| {
            let mut fragments = Vec::new();
            let mut led = Vec::new();
            let mut rows: Vec<Rows> = movie.tracks.iter().map(|_| Rows::default()).collect();
            let (indexed_to, past) =
                index_head(head, moov.end, &movie.tracks, &mut fragments, (&mut led, &mut rows));
            let listed = fragments.len();
            index_mfra(mfra, &movie.tracks, &mut fragments, &mut rows);
            let lead = lead_of(&movie.tracks);
            let shift = first_moof.as_ref().zip(lead).and_then(|((at, briefs), lead)| {
                rows[lead].shift(*at, &movie.tracks[lead], &briefs[lead])
            });
            for row in &mut fragments[listed..] {
                row.time_ns = row.time_ns.saturating_add_signed(shift.unwrap_or(0));
            }
            let mut points = list::points(&led, None, &movie.tracks);
            if let Some(points) = &mut points {
                let (sidx, mfra) = fragments.split_at(listed);
                let known = |row: &&FragmentRef| {
                    sidx.binary_search_by_key(&row.offset, |fragment| fragment.offset).is_ok()
                };
                points.extend(mfra.iter().filter(|row| !known(row)));
                in_order(points);
            }
            // A local sidx can cover only the first segment.
            let len = limits.file_len.unwrap_or(head.len() as u64);
            let trailer =
                len == head.len() as u64 && past < len && frag::mfra_size(head) == Some(len - past);
            let whole = fragments.len() > listed || (listed > 0 && (past == len || trailer));
            in_order(&mut fragments);
            let duration_ns = if movie.duration_ns != 0 { movie.duration_ns } else { indexed_to };
            let first = Cursor::new(&movie.stbl).peek().map(|(_, sample)| sample.offset());
            // a head that ends with the `moov` may leave an `mdat` ahead of it out, and no offset
            // tells which side of the `moov` its samples lie on
            let left_out = head.len() == moov.end;
            let start = match first {
                Some(offset) if left_out || offset < moov.body_start as u64 => 0,
                _ => moov.end as u64,
            };
            let mut known = Found::default();
            // the head goes on up to the first `mdat`, one ahead of every `moof` may be a
            // fragment's where the `moov` holds no sample and it is more than a header
            let held = |row: &FragmentRef| row.offset > head.len() as u64 + 8;
            if first.is_none() && first_moof.is_none() && fragments.first().is_some_and(held) {
                known.maybe_ahead();
            }
            if let Some((at, briefs)) = &first_moof {
                known.untimed = briefs.iter().any(|brief| brief.held && !brief.timed);
                for ((rows, track), brief) in rows.iter_mut().zip(&movie.tracks).zip(briefs) {
                    rows.weigh(*at, track, brief);
                }
                if let Some(lead) = lead {
                    known.skew_in(briefs, &movie.tracks, lead, false);
                }
            }
            FragTables {
                trex,
                fragments,
                points,
                led,
                rows,
                anchors: Vec::new(),
                ends: movie.ends,
                known,
                start,
                duration_ns,
                whole,
            }
        });
        let (skipped, broken, unread) = (movie.skipped, movie.broken, movie.unread);
        let (stbl, count) = (movie.stbl, movie.count);
        let tracks = movie.tracks;
        let left_out = movie.left_out;
        Ok(Tables {
            tracks,
            stbl,
            count,
            rules,
            frag,
            skipped,
            broken,
            unread,
            quicktime,
            left_out,
        })
    }

    /// The tracks of a head through `moov` with no sample folded, for a caller that only
    /// describes them. A table the fold refuses is not seen here, nor how far the edits that go
    /// back are followed, they count as played to their end.
    pub fn tracks_of(head: &[u8]) -> Result<Vec<Track>, Mp4Error> {
        let moov = find_moov(head)?.ok_or(Mp4Error::Missing("moov"))?;
        let mut movie = resolve_moov(moov.body(head), is_quicktime(head), None)?;
        if let Some(trex) = &movie.trex {
            fragment_rates(head, moov.end, &mut movie.tracks, trex);
        }
        Ok(movie.tracks)
    }

    /// The first video track of a head, whose keys its lists name. See [`frag::TailAt::keyed`].
    // Cold path, once per open.
    pub fn keyed_track(head: &[u8]) -> Option<u32> {
        // the fragments of the head tell rates, the kind of a track is told without them
        let moov = find_moov(head).ok()??;
        let movie = resolve_moov(moov.body(head), is_quicktime(head), None).ok()?;
        let video = movie.tracks.iter().find(|track| track.kind() == TrackKind::Video);
        video.map(|track| track.track_id)
    }

    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    /// Tracks of the movie left out for a missing sample table, chapter and metadata ones often,
    /// or for a `track_ID` an earlier track took.
    pub fn skipped_tracks(&self) -> u32 {
        self.skipped
    }

    /// The first track left out for what its boxes state, one that only lacks a table is not one.
    pub fn track_skipped(&self) -> Option<TrackSkipped> {
        self.broken.clone().map(TrackSkipped)
    }

    /// Whether the `moov` holds more `trak` boxes than were looked at, see [`MAX_TRAKS`].
    pub fn traks_unread(&self) -> bool {
        self.unread
    }

    /// Every sample in file order, each read out of its track's tables as the walk reaches it.
    pub fn samples(&self) -> Samples<'_> {
        Samples { stbl: &self.stbl, cursor: Cursor::new(&self.stbl), left: self.count }
    }

    /// The samples [`Tables::samples`] gives.
    pub fn sample_count(&self) -> usize {
        self.count
    }

    /// Octets the sample tables hold, what the `stbl` boxes stated and little over.
    pub fn index_bytes(&self) -> usize {
        size_of_val(self.stbl.as_slice()) + self.stbl.iter().map(TrackTable::bytes).sum::<usize>()
    }

    /// Track `track`'s samples in the order the file stores them.
    fn of_track(&self, track: usize) -> TrackIter<'_> {
        TrackIter::new(self.table(track), track)
    }

    /// Track `track`'s tables, empty ones for a track there is none of.
    fn table(&self, track: usize) -> &TrackTable {
        static NONE: std::sync::LazyLock<TrackTable> =
            std::sync::LazyLock::new(TrackTable::default);
        self.stbl.get(track).unwrap_or(&NONE)
    }

    /// The sizes of track `track`'s samples in the order the file stores them.
    fn sizes_of(&self, track: usize) -> impl Iterator<Item = u64> + '_ {
        let listed = self.table(track).sizes();
        let walked = listed.is_none().then(|| self.of_track(track).map(|(_, s)| s.size()));
        listed.into_iter().flatten().chain(walked.into_iter().flatten()).map(u64::from)
    }

    /// About all the tables hold, the sample tables and the tracks with their buffers by length.
    pub fn bytes(&self) -> usize {
        let tracks: usize = self
            .tracks
            .iter()
            .map(|t| {
                let held = |e: &SampleEntry| e.codec_head.len() + e.config_record.len();
                let others: usize = t.others.iter().map(|other| held(&other.0)).sum();
                let others = others + size_of_val(t.others.as_slice());
                held(&t.entry) + others + t.title.len() + t.language_tag.len()
            })
            .sum();
        let frag = self
            .frag
            .as_ref()
            .map_or(0, |f| size_of_val(f.trex.as_slice()) + size_of_val(f.fragments.as_slice()));
        self.index_bytes()
            + size_of_val(self.tracks.as_slice())
            + tracks
            + size_of_val(self.rules.as_slice())
            + frag
    }

    /// Outside semver, for the tests.
    #[doc(hidden)]
    // Cold path, once per open.
    #[allow(clippy::disallowed_methods)]
    pub fn demand(&self, track: usize, window: u32) -> Demand {
        if self.frag.is_some() {
            return Demand::unknown();
        }
        let k = window.max(1) as usize;
        let mut ring = vec![0u64; k];
        let (mut at, mut sum, mut peak, mut largest) = (0usize, 0u64, 0u64, 0u64);
        for size in self.sizes_of(track) {
            sum = sum - ring[at] + size;
            ring[at] = size;
            at = (at + 1) % k;
            (peak, largest) = (peak.max(sum), largest.max(size));
        }
        Demand { known: Known::Samples, largest, peak, window: k as u32 }
    }

    /// A passthrough remuxer's demuxer pool for `tracks`, sized for the muxer's open Cluster
    /// and the range reads in flight, with a quarter extra for class rounding. Outside semver,
    /// for the examples and tests.
    #[doc(hidden)]
    pub fn remux_pool(&self, tracks: &[usize]) -> RemuxPool {
        let demand = tracks.iter().fold(Demand::unknown(), |d, &i| d.and(self.demand(i, 1)));
        let largest = demand.largest.max(1);
        let bytes = (crate::mkv::CLUSTER_BYTES_MAX + IO_DEPTH_BYTES + 2 * largest) * 5 / 4;
        let held = tracks.iter().map(|&i| self.most_within(i, bytes)).max().unwrap_or(0);
        RemuxPool { bytes, largest, held }
    }

    /// Outside semver, for the tests.
    #[doc(hidden)]
    pub fn most_within(&self, track: usize, bytes: u64) -> u32 {
        let mut of = self.sizes_of(track);
        let mut behind = self.sizes_of(track);
        let (mut sum, mut n, mut most) = (0u64, 0u32, 0u32);
        for size in of.by_ref() {
            (sum, n) = (sum + size, n + 1);
            while sum > bytes {
                sum -= behind.next().unwrap_or(0);
                n -= 1;
            }
            most = most.max(n);
        }
        most
    }

    /// Where a seek to `point` restarts the file, video restarting at the sync sample at or
    /// before `video_from`, a caption track `on` at the sample up at `point`. The byte is the
    /// first any track needs.
    pub fn restart(&self, point: u64, video_from: u64, on: &dyn Fn(usize) -> bool) -> Restart {
        if let Some(frag) = &self.frag {
            let places = frag.places(&self.tracks, &[], &frag.known);
            return places.restart(point, video_from, sound_lead(&self.rules));
        }
        let mut gates = [0u64; MAX_TRACKS];
        self.gates((Some(point), video_from), (0, false), on, &[], &mut gates)
    }

    /// `track` is a caption track the restart goes back for.
    fn caption(&self, track: usize, on: &dyn Fn(usize) -> bool) -> bool {
        let text = |t: &Track| t.kind() == TrackKind::Other && t.is_text();
        self.tracks.get(track).is_some_and(text) && on(track)
    }

    /// A caption sample stamped `pts` is still up at `point`, within the reach.
    fn caption_up(&self, track: usize, point: u64, pts: i64) -> bool {
        let up = |t: &Track| point.saturating_sub(t.stamp_ns(pts)) <= CAPTION_REACH_NS;
        self.tracks.get(track).is_some_and(up)
    }

    /// Where caption track `track` joining at `point` reads from wherever it is stored, its
    /// sample up there, else its first behind the point. None for any other track. Over what a
    /// source that goes `back` plays, as all that take it.
    fn caption_from(&self, track: usize, point: u64, back: bool) -> Option<u64> {
        let rule = self.rules.get(track).filter(|_| self.caption(track, &|_| true))?;
        let bound = ticks_at_or_before(point, rule.timescale);
        let mut up = None;
        for (_, s) in self.of_track(track).every(back) {
            if s.pts().saturating_add(rule.delay_ticks).max(0) > bound {
                return up.or(Some(s.at()));
            }
            up = self.caption_up(track, point, s.pts()).then_some(s.at());
        }
        up
    }

    /// The last sync sample of `track` before sample `from`, in the tables and in the file,
    /// that `false_keys` does not name. A walk that reaches the false key of `known` takes its
    /// answer.
    fn key_before(
        &self,
        track: usize,
        from: SampleId,
        false_keys: &[SampleId],
        known: Option<Prior>,
    ) -> Option<(SampleId, Sample)> {
        let table = self.stbl.get(track)?;
        let least = table.starts_at(from.leg());
        for number in table.keys_before(from.number()).take_while(|number| *number >= least) {
            index_steps(1);
            let own = self.of_track(track).every(true).beside(from, number).next();
            let Some((id, sample)) = own else { continue };
            if id.number() != number || id >= from || !sample.sync() {
                continue;
            }
            match known.filter(|prior| prior.of == id) {
                Some(Prior { key: Some((key, _)), .. }) if false_key(false_keys, key) => {
                    return self.key_before(track, key, false_keys, None);
                }
                Some(prior) => return prior.key,
                None if !false_key(false_keys, id) => return Some((id, sample)),
                None => {}
            }
        }
        None
    }

    pub fn is_fragmented(&self) -> bool {
        self.frag.is_some()
    }

    /// Whether a caption track is among the tracks.
    pub(crate) fn has_captions(&self) -> bool {
        (0..self.tracks.len()).any(|track| self.caption(track, &|_| true))
    }

    /// The samples of the `moof` body `moof` and where others lie, None where it does not hold
    /// together or states no decode time. With `known` it goes on from there where it states none,
    /// and leaves there where the next goes on.
    // Cold path, a few times per seek.
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn expanded(
        &self,
        moof: &[u8],
        place: frag::Place,
        known: Option<&mut Vec<u64>>,
    ) -> Option<(Vec<(Sample, Rest)>, frag::Expansion)> {
        let movie = frag::Movie { tracks: &self.tracks, trex: &self.frag.as_ref()?.trex };
        let (mut none, mut rows) = (Vec::new(), Vec::new());
        let (sure, dts) = known.map_or((false, &mut none), |known| (!known.is_empty(), known));
        dts.resize(self.tracks.len(), 0);
        let read = frag::expand(moof, &movie, place, dts, &mut rows);
        (read.broken.is_none() && (read.independent || sure)).then_some((rows, read))
    }

    /// Track `track`'s samples the tables hold, the ticks each lasts, 0 where unknown, and the
    /// place of its entry.
    pub(crate) fn lasting(&self, track: usize) -> impl Iterator<Item = (Sample, i64, u16)> + '_ {
        let table = self.table(track);
        self.of_track(track)
            .map(|(id, s)| (s, table.lasts(id.number()).unwrap_or(0), table.entry_at(id.number())))
    }

    /// The first byte a fragment may take.
    pub(crate) fn first_byte(&self) -> u64 {
        self.frag.as_ref().map_or(0, |frag| frag.start)
    }

    /// The ticks text sample `id` is up, to its track's next sample. None for another kind
    /// and for a track's last.
    pub fn span(&self, id: SampleId) -> Option<i64> {
        self.up(id, false)
    }

    fn up(&self, id: SampleId, back: bool) -> Option<i64> {
        let track = self.tracks.get(id.track())?;
        if !track.is_text() {
            return None;
        }
        let mut own = self.of_track(id.track()).every(back).beside(id, id.number());
        let (at, s) = own.next()?;
        let (_, next) = own.next().filter(|_| at == id)?;
        Some(next.pts().saturating_sub(s.pts()))
    }

    /// The ticks audio sample `id` decodes to, see [`Track::decodes`], its track's last
    /// included. None for another kind.
    pub(crate) fn lasts(&self, id: SampleId) -> Option<i64> {
        let place = id.track();
        self.rules.get(place).filter(|rule| rule.kind == TrackKind::Audio)?;
        let (track, table) = (&self.tracks[place], self.table(place));
        track.decodes(table.entry_at(id.number()), || table.lasts(id.number()))
    }

    /// The place of sample `id`'s entry, see [`Track::entry_at`].
    pub(crate) fn entry_of(&self, id: SampleId) -> u16 {
        self.table(id.track()).entry_at(id.number())
    }

    /// What [`ResolvedSample::span`] holds for sample `id`.
    fn span_of(&self, id: SampleId, back: bool) -> Option<i64> {
        self.up(id, back).or_else(|| self.lasts(id))
    }

    /// A time in ns no sound or picture of the movie is shown before, sound less its
    /// [`Track::delay_ticks`]. By the first samples of the tables, for a track without any by the
    /// first `moof` of `head` or a `sidx` in it. None where one of the tracks states none.
    // Cold path, once per open.
    #[allow(clippy::disallowed_methods)]
    pub fn begins_ns(&self, head: &[u8]) -> Option<u64> {
        let shown = |t: &Track| matches!(t.kind(), TrackKind::Audio | TrackKind::Video);
        let first = |kind| {
            let mut at = 0;
            std::iter::from_fn(|| {
                let h = boxes::read_box_header(head, at).ok()?;
                at = h.end;
                Some(h)
            })
            .find(|h| h.kind == kind)
        };
        let place = frag::Place { moof: 0, mdat: (0, Sample::MAX_OFFSET), on: false, from: 0 };
        let rows = self
            .frag
            .as_ref()
            .and_then(|_| first(boxes::boxtype::MOOF))
            .and_then(|h| self.expanded(h.body(head), place, None))
            .map_or(Vec::new(), |(rows, _)| rows);
        let mut least = None::<u64>;
        for (i, track) in self.tracks.iter().enumerate().filter(|(_, t)| shown(t)) {
            let table = self.table(i);
            let pts = if !table.is_empty() {
                table.begins(i as u16)?
            } else if self.frag.is_some() {
                let own = rows.iter().map(|(s, _)| s).filter(|s| s.track() == i && !s.hidden());
                own.map(Sample::pts).min().or_else(|| indexed_from(head, track))?
            } else {
                continue;
            };
            let ns = ticks_to_ns(pts, track.timescale);
            least = Some(least.map_or(ns, |at| at.min(ns)));
        }
        least
    }

    pub fn fragments(&self) -> &[FragmentRef] {
        self.frag.as_ref().map_or(&[], |frag| &frag.fragments)
    }

    /// Whether no key lies past the one at `key_ns` up to `point`, by the fragments listed and
    /// those `walked` past them.
    fn last_key_before(&self, walked: &[FragmentRef], point: u64, key_ns: u64) -> bool {
        let Some(frag) = &self.frag else { return false };
        let past = |list: &[FragmentRef]| list.partition_point(|key| key.time_ns <= point);
        let (points, next, near) = (frag.points(), past(frag.points()), past(walked));
        let last = walked[..near].last().or(points[..next].last());
        // a list may state a time in ticks of its own
        let is_last = last.is_some_and(|last| last.time_ns <= key_ns.saturating_add(1_000_000));
        is_last && (frag.whole || next < points.len() || near < walked.len())
    }

    pub fn fragmented_duration_ns(&self) -> u64 {
        self.frag.as_ref().map_or(0, |frag| frag.duration_ns)
    }

    /// Raises a fragmented movie's length and each track's to where the `moof` atom `moof`, the
    /// file's last, ends them. See [`frag::TailAt`].
    // Cold path, once per open.
    #[allow(clippy::disallowed_methods)]
    pub fn last_fragment(&mut self, moof: &[u8]) {
        let Some(frag) = self.frag.as_mut() else { return };
        let Some(h) =
            boxes::read_box_header(moof, 0).ok().filter(|h| h.kind == boxes::boxtype::MOOF)
        else {
            return;
        };
        let mut briefs = vec![Brief::default(); self.tracks.len()];
        let mut deltas = vec![Tally::NEW; self.tracks.len()];
        let movie = frag::Movie { tracks: &self.tracks, trex: &frag.trex };
        let last = frag.rows.iter().filter_map(Rows::last_moof).max();
        if let Some(at) = last {
            // whether a run lies ahead of it, as QuickTime records
            let place = frag::Place { moof: at, mdat: (at, at), on: true, from: 0 };
            let (mut dts, mut none) = (vec![0; self.tracks.len()], Vec::new());
            if frag::expand(h.body(moof), &movie, place, &mut dts, &mut none).ahead {
                frag.known.ahead();
            }
        }
        if frag::summarize(h.body(moof), &movie, &mut briefs, &mut deltas).is_err() {
            return;
        }
        // the first fragment lies past the head where samples of the moov lead it
        if let Some(at) = last.filter(|_| !frag.rows.iter().any(Rows::is_weighed)) {
            for ((rows, track), brief) in frag.rows.iter_mut().zip(&self.tracks).zip(&briefs) {
                if brief.timed {
                    rows.weigh(at, track, brief);
                }
            }
        }
        if let Some(lead) = lead_of(&self.tracks) {
            frag.known.skew_in(&briefs, &self.tracks, lead, true);
            let last = frag.points().last().copied();
            if last.is_some_and(|last| briefs[lead].lacks_key(&self.tracks[lead], last.time_ns)) {
                frag.known.keyless();
            }
        }
        let any_plays = self.tracks.iter().any(Track::plays);
        for (track, brief) in self.tracks.iter_mut().zip(briefs) {
            frag.known.untimed |= brief.held && !brief.timed;
            frag.known.sure |= brief.held && brief.timed;
            let Some(end) = brief.end.filter(|_| brief.timed) else { continue };
            let ns = track.stamp_ns(end.saturating_sub(track.ahead()));
            track.duration_ns = track.duration_ns.max(ns);
            if track.plays() || !any_plays {
                frag.duration_ns = frag.duration_ns.max(ns);
            }
        }
    }

    /// Judges the place the lists name at byte `at` by its `moof`. A muxer that cuts by time or
    /// size lists every fragment as a key, and its second one tells. See [`frag::Tail::second`].
    // Cold path, once per open.
    #[allow(clippy::disallowed_methods)]
    pub fn second_fragment(&mut self, at: u64, moof: &[u8]) {
        let (Some(lead), Some(frag)) = (lead_of(&self.tracks), self.frag.as_mut()) else { return };
        let Ok(h) = boxes::read_box_header(moof, 0) else { return };
        let mut briefs = vec![Brief::default(); self.tracks.len()];
        let mut deltas = vec![Tally::NEW; self.tracks.len()];
        let movie = frag::Movie { tracks: &self.tracks, trex: &frag.trex };
        if h.kind != boxes::boxtype::MOOF
            || frag::summarize(h.body(moof), &movie, &mut briefs, &mut deltas).is_err()
        {
            return;
        }
        let listed = frag.points().iter().find(|point| point.offset == at).copied();
        // without any it lacks one whatever the row's time means
        let bare = briefs[lead].first.is_some() && briefs[lead].key.is_none();
        match listed {
            Some(listed) if bare || briefs[lead].lacks_key(&self.tracks[lead], listed.time_ns) => {
                frag.known.judge(listed, false);
            }
            // thinned out of a long list
            None if bare => frag.known.keyless(),
            _ => {}
        }
    }

    /// Adds the fragments the `sidx` atoms a [`frag::TailAt`] walk reached index, and raises
    /// the movie's length and each track's to where they end. A walk stopped at its cap at
    /// byte `at` of a file of `len` scales the movie's length by bytes and leaves the tracks'.
    // Cold path, once per open.
    #[allow(clippy::disallowed_methods)]
    pub fn sidx_chain(&mut self, tail: &frag::Tail, len: u64) {
        let Tables { tracks, frag: Some(frag), .. } = self else { return };
        let lead = lead_of(tracks).map(|lead| tracks[lead].track_id);
        let mut at = 0usize;
        let (mut refs, mut led_refs) = (0usize, 0usize);
        while let Ok(header) = boxes::read_box_header(&tail.sidx, at) {
            at = header.end;
            let Ok(sidx) = frag::parse_sidx(header.body(&tail.sidx)) else { continue };
            let count = sidx.refs.iter().filter(|entry| !entry.index).count();
            refs += count;
            led_refs += if Some(sidx.reference_id) == lead { count } else { 0 };
        }
        // another track's `sidx` states when that track shows, not the lead's key
        let led = led_refs > 0;
        refs = if led { led_refs } else { refs };
        let stride = refs.div_ceil(MAX_INDEX_ENTRIES).max(1);
        let (mut at, mut walked, mut taken) = (0usize, 0u64, 0usize);
        let mut past = 0;
        for &end in &tail.sidx_ends {
            let Ok(h) = boxes::read_box_header(&tail.sidx, at) else { break };
            at = h.end;
            let Ok(sidx) = frag::parse_sidx(h.body(&tail.sidx)) else { continue };
            let index = tracks.iter().position(|t| t.track_id == sidx.reference_id);
            if sidx.refs.iter().all(|entry| !entry.index) {
                past = past.max(frag::sidx_past(&sidx, end));
            }
            let from = frag.fragments.len();
            if !led || Some(sidx.reference_id) == lead {
                frag::sidx_fragments(&sidx, end, index.map(|i| &tracks[i]), &mut frag.fragments);
            }
            let mut kept = from;
            for pushed in from..frag.fragments.len() {
                if taken.is_multiple_of(stride) {
                    frag.fragments[kept] = frag.fragments[pushed];
                    kept += 1;
                }
                taken += 1;
            }
            frag.fragments.truncate(kept);
            let ns = frag::sidx_end_ns(&sidx);
            if states_length(tracks, index) {
                walked = walked.max(ns);
            }
            if let (None, Some(i)) = (tail.capped_at, index) {
                tracks[i].duration_ns = tracks[i].duration_ns.max(ns);
            }
        }
        in_order(&mut frag.fragments);
        for (sidx, end) in list::chain(tail) {
            if let Some(own) = tracks.iter().position(|t| t.track_id == sidx.reference_id) {
                frag.rows[own].of_sidx(&sidx, end, tracks[own].timescale);
                frag.anchors.push(end.saturating_add(sidx.first_offset));
            }
        }
        frag.anchors.truncate(MAX_INDEX_ENTRIES);
        if let Some(points) = list::points(&frag.led, Some(tail), tracks) {
            frag.points = Some(points);
        }
        frag.whole = (frag.whole || (refs > 0 && past == len)) && tail.capped_at.is_none();
        let ns = match tail.capped_at {
            Some(at) if at > 0 => (u128::from(walked) * u128::from(len) / u128::from(at))
                .min(u128::from(u64::MAX)) as u64,
            _ => walked,
        };
        frag.duration_ns = frag.duration_ns.max(ns);
    }

    /// The time to byte map of the movie. Sync samples of the first
    /// video track, else the first audio track thinned to [`MAX_INDEX_ENTRIES`], or one entry
    /// per indexed fragment. An entry restarts ahead for audio pre-roll and for the sample up
    /// on a caption track `on`, else its next within [`NEXT_CAPTION_BYTES`].
    pub fn seek_index(&self, on: &dyn Fn(usize) -> bool) -> Index {
        self.index_without(on, &[], (true, false), &[], None).0
    }

    /// The track the seek index takes its entries from, the first video track else the first
    /// audio track.
    // by the rules, a track tells its kind by its family's name
    fn lead(&self) -> Option<usize> {
        let of = |kind| self.rules.iter().position(|rule| rule.kind == kind);
        of(TrackKind::Video).or_else(|| of(TrackKind::Audio))
    }

    /// Takes video sync sample `key`, found no random access point, out of `index`, an
    /// [`Self::index_without`] of these tables. The lead track's entry at it leaves. Another
    /// track's restarts that took it go back to its sync sample before, `prior` the track's
    /// last such answer. True when the index changed.
    fn unkey(
        &self,
        index: &mut Index,
        key: SampleId,
        false_keys: &[SampleId],
        prior: &mut Option<Prior>,
    ) -> bool {
        let track = key.track();
        let video = self.rules.get(track).is_some_and(|rule| rule.kind == TrackKind::Video);
        let (Some(own_track), true, None) = (self.tracks.get(track), video, &self.frag) else {
            return false;
        };
        let own = self.of_track(track).every(true).beside(key, key.number()).next();
        let Some((_, sample)) = own.filter(|(id, _)| *id == key) else { return false };
        index_steps(1);
        let time_ns = own_track.stamp_ns(sample.pts());
        let from = index.entries.partition_point(|entry| entry.time_ns < time_ns);
        if self.lead() == Some(track) {
            let at = index.entries.get(from);
            if at.is_none_or(|entry| (entry.time_ns, entry.byte) != (time_ns, key.at())) {
                return false;
            }
            index.entries.remove(from);
            index.complete &= !index.entries.is_empty();
            return true;
        }
        let before = self.key_before(track, key, false_keys, *prior);
        *prior = Some(Prior { of: key, key: before });
        let Some((_, before)) = before else { return false };
        // The restarts from the false key up to the next sync sample took it.
        let next = Keys::new(self.table(track), track, key.at(), true)
            .inspect(|_| index_steps(1))
            .find(|(id, _)| *id > key && !false_key(false_keys, *id));
        let until = next.map_or(u64::MAX, |(_, after)| own_track.stamp_ns(after.pts()));
        let (byte, ns) = (before.at(), own_track.stamp_ns(before.pts()));
        let mut changed = false;
        for entry in index.entries[from..].iter_mut().take_while(|entry| entry.time_ns < until) {
            index_steps(1);
            changed |= entry.restart > byte || entry.restart_ns > ns;
            entry.restart = entry.restart.min(byte);
            entry.restart_ns = entry.restart_ns.min(ns);
        }
        changed
    }

    /// [`Self::seek_index`] without the sync samples `false_keys` names, see
    /// [`Mp4Reader::keyed`], and without captions unless `captions`. With the count of the lead
    /// track's sync samples it took its entries of. For a source that goes `back` it names what
    /// is shown again at its places, see [`Sample::at`].
    // Cold path, once per open, link change and thinned index worn down.
    #[allow(clippy::disallowed_methods)]
    fn index_without(
        &self,
        on: &dyn Fn(usize) -> bool,
        false_keys: &[SampleId],
        (captions, back): (bool, bool),
        walked: &[FragmentRef],
        found: Option<&Found>,
    ) -> (Index, usize) {
        let ns = match (length_ns(&self.tracks), &self.frag) {
            (0, Some(frag)) => frag.duration_ns,
            (longest, _) => longest,
        };
        let duration = if ns > 0 { Timestamp(ns) } else { Timestamp::NONE };
        let Some(track) = self.lead() else {
            return (Index { duration, ..Index::default() }, 0);
        };
        let (stream, grouped) = (Some(track as u32), self.tracks[track].kind() == TrackKind::Video);
        // captions are named for a pushed source, a pulled one reads the next caption alone
        let (pushed, reach) = (captions, if captions { NEXT_CAPTION_BYTES } else { u64::MAX });
        let (captions, uncued) = if captions { self.captions() } else { Default::default() };
        let mut entries: Vec<IndexEntry> = Vec::new();
        let ascends = |entries: &[IndexEntry], time_ns: u64, byte: u64| {
            entries.last().is_none_or(|last| time_ns > last.time_ns && byte >= last.byte)
        };
        if let Some(frag) = &self.frag {
            let found = found.unwrap_or(&frag.known);
            // no list says where a pushed source finds the captions up, and without decode times
            // no fragment on the way back to them says how far it is. Nor does a list say how far
            // ahead of the point those behind it are stored where there is none
            let unlisted = pushed || frag.fragments.is_empty();
            let whole = unlisted && found.timeless() && self.has_captions();
            let walked = if whole { &[][..] } else { walked };
            let places = frag.places(&self.tracks, walked, found);
            let points = if whole { &[][..] } else { places.points };
            let lead_ns = sound_lead(&self.rules);
            // a sidx may state the first access point past the start, what lies before it is
            // decoded from there
            let ahead = frag.fragments.first().filter(|first| {
                frag.points.is_some()
                    && points.first().is_some_and(|key| first.time_ns < key.time_ns)
            });
            let first = ((points.is_empty() && walked.is_empty()) || self.count > 0)
                .then_some(FragmentRef { time_ns: 0, offset: frag.start })
                .or(ahead.copied());
            let listed = points.iter().chain(walked).copied();
            for f in first.into_iter().chain(listed) {
                let holds = entries.is_empty() || !places.is_false(f.offset);
                if holds && ascends(&entries, f.time_ns, f.offset) {
                    let byte = places.key(f.time_ns);
                    let r = places.restart_of(byte, f.time_ns, f.time_ns, lead_ns);
                    entries.push(IndexEntry {
                        time_ns: f.time_ns,
                        byte,
                        restart: r.to_byte,
                        restart_ns: r.at_ns,
                    });
                }
            }
            let index = Index {
                complete: frag.whole,
                entries,
                file_len: None,
                duration,
                stream,
                grouped,
                captions,
                uncued,
                ..Index::default()
            };
            return (index.led_from(frag.start), 0);
        }
        let keys = || {
            let true_key = |(id, _): &(SampleId, Sample)| !false_key(false_keys, *id);
            Keys::new(self.table(track), track, 0, back).filter(true_key)
        };
        // With every sample a key and none left out, their count is known and a step over
        // them is a step of the walk's place. When `stss` itself fits in MAX_INDEX_ENTRIES,
        // stride is 1 and we count keys in the single index pass.
        let table = self.table(track);
        let listed = Keys::new(table, track, 0, back).len().filter(|_| false_keys.is_empty());
        let once = !back || table.last_leg() == 0;
        let fits_unthinned =
            once && table.sync_upper_bound().is_some_and(|bound| bound <= MAX_INDEX_ENTRIES);
        let known_count = match (listed, fits_unthinned) {
            (Some(total), _) => Some(total),
            (None, true) => None,
            (None, false) => {
                let total = keys().count();
                index_steps(total as u64);
                Some(total)
            }
        };
        let stride = known_count.map_or(1, |total| total.div_ceil(MAX_INDEX_ENTRIES).max(1));
        let seeker = |(i, rule): (usize, &Rule)| {
            Seeker::new(self.table(i), i, rule.kind == TrackKind::Video, 0, back)
        };
        let cursors = self.rules.iter().enumerate().map(seeker).collect();
        let mut sweep = Sweep { tables: self, cursors, false_keys };
        let every = listed.map(|_| Keys::new(table, track, 0, back).step_by(stride));
        let thinned = listed.is_none().then(|| keys().step_by(stride));
        let mut seen = 0usize;
        let mut lead = Vec::new();
        let (delay_ticks, timescale) =
            (self.tracks[track].delay_ticks(), self.tracks[track].timescale);
        for (_, s) in every.into_iter().flatten().chain(thinned.into_iter().flatten()) {
            seen += 1;
            index_steps(1);
            let time_ns = ticks_to_ns(s.pts().saturating_add(delay_ticks), timescale);
            if ascends(&entries, time_ns, s.at()) {
                let least = s.at().saturating_sub(reach);
                if entries.is_empty() {
                    let step = LEAD_STEP_NS.max(time_ns.div_ceil(MAX_LEAD));
                    let ahead = (0..time_ns).step_by(step as usize);
                    lead = ahead.map(|at| (at, sweep.restart(at, least, on).to_byte)).collect();
                }
                let r = sweep.restart(time_ns, least, on);
                entries.push(IndexEntry {
                    time_ns,
                    byte: s.at(),
                    restart: r.to_byte,
                    restart_ns: r.at_ns,
                });
            }
        }
        let count = known_count.unwrap_or(seen);
        let index = Index {
            complete: !entries.is_empty(),
            entries,
            file_len: None,
            duration,
            stream,
            grouped,
            captions,
            uncued,
            lead,
            ..Index::default()
        };
        (index, count)
    }

    /// Every sample of every text track as a caption up until the track's next, the stream its
    /// track index, ascending by time. A track past what is left of [`MAX_CAPTIONS`] names none
    /// and is in the uncued tracks after, a restart goes the reach back for it.
    // Cold path, once per open and link change.
    #[allow(clippy::disallowed_methods)]
    fn captions(&self) -> (Vec<Caption>, Vec<u32>) {
        let (mut named, mut uncued, mut left) = (Vec::new(), Vec::new(), MAX_CAPTIONS);
        for (i, t) in self.tracks.iter().enumerate() {
            if t.kind() != TrackKind::Other || !t.is_text() {
                continue;
            }
            // counted first, so a track past the count takes no memory
            let count = self.of_track(i).take(left + 1).count();
            if count <= left {
                named.push((i, count));
                left -= count;
            } else {
                uncued.push(i as u32);
            }
        }
        let mut captions: Vec<Caption> = Vec::with_capacity(MAX_CAPTIONS - left);
        for (i, count) in named {
            let (first, t) = (captions.len(), &self.tracks[i]);
            for (_, s) in self.of_track(i).take(count) {
                let time_ns = t.stamp_ns(s.pts());
                let end_ns = time_ns.saturating_add(CAPTION_REACH_NS);
                if let Some(last) = captions.get_mut(first..).and_then(<[Caption]>::last_mut) {
                    last.end_ns = time_ns.max(last.time_ns);
                }
                captions.push(Caption { stream: i as u32, time_ns, end_ns, byte: s.offset() });
            }
        }
        (crate::captions_by_time(&captions), uncued)
    }

    pub fn track_restart(&self, track: usize, point: u64, on: &dyn Fn(usize) -> bool) -> Restart {
        if let Some(frag) = &self.frag {
            let places = frag.places(&self.tracks, &[], &frag.known);
            return places.restart(point, point, sound_lead(&self.rules));
        }
        let mut gates = [0u64; MAX_TRACKS];
        self.gates((Some(point), point), (0, false), on, &[], &mut gates);
        let to_byte = gates.get(track).copied().unwrap_or(0);
        let sample = self.of_track(track).at_byte(to_byte).next();
        let stamp = sample.zip(self.tracks.get(track)).map(|((_, s), t)| t.stamp_ns(s.pts()));
        Restart { to_byte, at_ns: stamp.unwrap_or(point) }
    }

    /// The offset each track's samples pass from, into `gates`, behind a source that
    /// restarted at `floor`. Video from the last sync sample at or before `video_from`,
    /// audio from its pre-roll ahead of `point`, a caption track `on` from its sample at
    /// `point`, anything else whole. Each track is walked from the floor to its own bound.
    /// The restart goes back for the caption up at `point`, else for the first behind it.
    fn gates(
        &self,
        (point, video_from): (Option<u64>, u64),
        (floor, back): (u64, bool),
        on: &dyn Fn(usize) -> bool,
        false_keys: &[SampleId],
        gates: &mut [u64; MAX_TRACKS],
    ) -> Restart {
        const NONE: (u64, i64) = (u64::MAX, 0);
        let mut picks = [Pick { best: NONE, first: NONE, next: NONE }; MAX_TRACKS];
        for (i, (pick, rule)) in picks.iter_mut().zip(&self.rules).enumerate() {
            let bound_ns = match (rule.kind, point) {
                (TrackKind::Video, _) => video_from,
                (TrackKind::Audio, Some(point)) => point.saturating_sub(rule.pre_roll_ns),
                (TrackKind::Other, Some(point)) if self.caption(i, on) => point,
                _ => continue,
            };
            let bound = ticks_at_or_before(bound_ns, rule.timescale);
            let keys = rule.kind == TrackKind::Video;
            let mut seeker = Seeker::new(self.table(i), i, keys, floor, back);
            // A stamp before zero is stamped zero.
            let past = |pts: i64| pts.saturating_add(rule.delay_ticks).max(0) > bound;
            seeker.advance(&past, &|id| false_key(false_keys, id));
            let place = |(_, s): (SampleId, Sample)| (s.at(), s.pts());
            pick.first = seeker.first.map_or(NONE, place);
            pick.best = seeker.best.map_or(NONE, place);
            if rule.kind == TrackKind::Other {
                pick.next = seeker.upcoming().map_or(NONE, place);
            }
        }
        let mut restart = Restart { to_byte: u64::MAX, at_ns: u64::MAX };
        for (i, ((gate, pick), track)) in gates.iter_mut().zip(&picks).zip(&self.tracks).enumerate()
        {
            let (from, needed) = match (self.rules[i].kind, point) {
                (TrackKind::Other, Some(point)) if pick.best != NONE => {
                    let up = self.caption_up(i, point, pick.best.1);
                    (pick.best.0, if up { pick.best } else { pick.next })
                }
                (TrackKind::Other, _) => (floor, pick.next),
                (TrackKind::Audio, None) => (floor, NONE),
                _ if pick.best != NONE => (pick.best.0, pick.best),
                _ => (pick.first.0, pick.first),
            };
            *gate = from;
            if needed != NONE {
                restart.to_byte = restart.to_byte.min(needed.0);
                restart.at_ns = restart.at_ns.min(track.stamp_ns(needed.1));
            }
        }
        if restart.to_byte == u64::MAX {
            restart = Restart { to_byte: floor, at_ns: point.unwrap_or(video_from) };
        }
        restart
    }
}

/// The restarts of rising points, each track's samples taken up to the last point's bound.
struct Sweep<'a> {
    tables: &'a Tables,
    cursors: Vec<Seeker<'a>>,
    false_keys: &'a [SampleId],
}

impl Sweep<'_> {
    /// `least` is the first byte a caption behind `point` is gone back to.
    fn restart(&mut self, point: u64, least: u64, on: &dyn Fn(usize) -> bool) -> Restart {
        let tables = self.tables;
        let mut restart = Restart { to_byte: u64::MAX, at_ns: u64::MAX };
        for (i, ((rule, track), cursor)) in
            tables.rules.iter().zip(&tables.tracks).zip(&mut self.cursors).enumerate()
        {
            let bound_ns = match rule.kind {
                TrackKind::Video => point,
                TrackKind::Audio => point.saturating_sub(rule.pre_roll_ns),
                TrackKind::Other if tables.caption(i, on) => point,
                TrackKind::Other => continue,
            };
            let bound = ticks_at_or_before(bound_ns, rule.timescale);
            // A stamp before zero is stamped zero.
            let past = |pts: i64| pts.saturating_add(rule.delay_ticks).max(0) > bound;
            cursor.advance(&past, &|id| false_key(self.false_keys, id));
            let place = |(_, s): (SampleId, Sample)| (s.at(), s.pts());
            let (best, first) = (cursor.best.map(place), cursor.first.map(place));
            // The caption up, else the next, which may be stored ahead of the keyframe
            let pick = match rule.kind {
                TrackKind::Other => best
                    .filter(|&(_, pts)| tables.caption_up(i, point, pts))
                    .or_else(|| cursor.upcoming().map(place).filter(|next| next.0 >= least)),
                _ => best.or(first),
            };
            if let Some((offset, pts)) = pick {
                restart.to_byte = restart.to_byte.min(offset);
                restart.at_ns = restart.at_ns.min(track.stamp_ns(pts));
            }
        }
        if restart.to_byte == u64::MAX {
            restart = Restart { to_byte: 0, at_ns: point };
        }
        restart
    }
}

impl FragTables {
    fn points(&self) -> &[FragmentRef] {
        self.points.as_deref().unwrap_or(&self.fragments)
    }

    /// Where it may restart, `walked` the fragments read on past the last listed, see
    /// [`Walk::walked`], and `found` what reading them showed.
    fn places<'a>(
        &'a self,
        tracks: &'a [Track],
        walked: &'a [FragmentRef],
        found: &Found,
    ) -> Places<'a> {
        let (timed, back) = list::timed(&self.rows, tracks, &self.anchors, found);
        Places {
            points: self.points(),
            fragments: &self.fragments,
            keys: found.keys(self.points()),
            walked,
            key_back: found.key_back(),
            sounds: list::sounds(&self.rows, tracks),
            skew: found.skew(),
            start: self.start,
            ahead: found.is_ahead(),
            timed,
            back,
        }
    }
}

/// The longest pre-roll of a sound track.
fn sound_lead(rules: &[Rule]) -> u64 {
    let audio = rules.iter().filter(|rule| rule.kind == TrackKind::Audio);
    audio.map(|rule| rule.pre_roll_ns).max().unwrap_or(0)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Gate {
    Open,
    Shut,
    NextSync,
    From { bound_ns: u64 },
    // From the first sample `rest` takes, those before went out before a restart.
    Past { rest: Rejoin },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Step {
    Box,
    Gather {
        moov: bool,
        start: u64,
        end: u64,
    },
    /// In an `mdat` read with a `moof`, whose samples end at `data`.
    Mdat {
        data: u64,
        end: u64,
    },
    Tables {
        end: u64,
    },
    /// No box lies where one should, the next `moof` is looked for.
    Scan,
    /// Over the rest of a box from `start` on. A `moof` in there says its size is damaged.
    Skip {
        start: u64,
        end: u64,
    },
    /// Nothing behind is of this movie.
    Lost,
}

/// A `moof` read whole, its body in [`Walk::head`].
#[derive(Clone, Copy)]
struct Moof {
    at: u64,
    /// How many `mdat` boxes behind it were read with it.
    read: u32,
    /// Where the first run still to come starts, 0 where that is not known.
    next: u64,
}

/// The most `mdat` boxes one `moof` is read with, some muxers write one a track.
pub(crate) const MAX_MDATS: u32 = 32;

/// An `mdat` no box before it says anything of. A QuickTime recording stores a fragment's `moof`
/// behind its data, so the bytes are kept for it.
#[derive(Clone, Copy)]
struct Kept {
    /// The first byte of the box.
    at: u64,
    mdat: (u64, u64),
}

/// The largest `mdat` kept for the `moof` behind it or read out of the order it is stored in, the
/// 10 s QuickTime writes at once at 200 Mbit/s.
const KEPT_MAX: u64 = 256 << 20;

/// When the last fragment of a track starts to decode, the first tick past the start of its last
/// sample, and when its last is shown. How long that one lasts is often wrong, so it counts for a
/// tick, and for none where it lasts none and the next starts with it.
#[derive(Clone, Copy)]
struct Covered {
    from: i64,
    until: i64,
    shown: i64,
}

impl Covered {
    const NONE: Covered = Covered { from: i64::MAX, until: i64::MIN, shown: i64::MIN };
}

/// The walk of a fragmented stream (ISO/IEC 14496-12 8.8). A `moof` is gathered whole and
/// waits for its `mdat`, since only the `mdat` bounds what the `moof` may claim.
struct Walk {
    step: Step,
    at: u64,
    /// Where it started last, what lies before was not read.
    from: u64,
    head: Vec<u8>,
    /// The `moof` in `head`, while samples of it are to come.
    moof: Option<Moof>,
    kept: Option<Kept>,
    /// What went out last of each track.
    covered: [Covered; MAX_TRACKS],
    /// Scratch of [`Walk::cover`] and [`Walk::skew`], one a track.
    now: Vec<(Covered, bool)>,
    leasts: Vec<i64>,
    run: Vec<(Sample, Rest)>,
    next: usize,
    next_dts: Vec<u64>,
    /// See [`FragTables::ends`].
    ends: Vec<u64>,
    /// The tracks whose `next_dts` is not known since a restart, and whether one was guessed.
    unknown: Vec<bool>,
    guessed: bool,
    /// Where a track timed since a restart starts the fragment read last, in ns.
    landed: Option<u64>,
    /// Decode times as the fragment in hand came.
    before: Vec<u64>,
    found: Found,
    gates: Vec<Gate>,
    /// Nanoseconds taken off every stamp, so a segment's media time lands on the stream time
    /// its source named.
    shift: i64,
    anchor: Option<u64>,
    epoch: u32,
    marked: bool,
    error: Option<Mp4Error>,
    /// The fragments read on past the last a `sidx` or an `mfra` listed, ascending, at most
    /// [`MAX_INDEX_ENTRIES`].
    walked: Vec<FragmentRef>,
    /// How many of `walked` the index built last holds.
    published: usize,
    reach: Reach,
    /// What each track holds back behind a restart, see [`Mp4Reader::hold`].
    holds: Vec<Hold>,
    /// The samples let out of a hold, ahead of the rest of the run.
    freed: VecDeque<ResolvedSample>,
}

/// Where a track goes on once its source went back for another, at the sample stored at `next` or
/// else at the first from `behind` on. A fragment stored backwards has samples that are out
/// behind the ones that are not.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
struct Rejoin {
    next: u64,
    behind: u64,
}

impl Rejoin {
    fn takes(self, at: u64) -> bool {
        at == self.next || at >= self.behind
    }
}

/// The pictures of a track from the last random access point at or before the point of a seek, as
/// far as read. A group of pictures may run over many fragments, and only one past the point says
/// that no later key comes before it.
// An empty Vec allocates nothing.
#[derive(Default)]
struct Hold {
    on: bool,
    /// The run in hand flags every picture a key. Where the NAL types name none the group starts
    /// at the first.
    every: bool,
    /// The group starts at such a picture.
    weak: bool,
    bytes: usize,
    /// Where a source that went back for another track resumes this one.
    from: Rejoin,
    group: Vec<ResolvedSample>,
}

/// The most the tracks of a stream hold back together. A larger group goes out from its key where
/// the index says it is the last before the point, else its track starts at the next key.
const HELD_MAX: usize = 64 << 20;
/// What a picture held takes beside its bytes, a row of a list that grows by doubling and an
/// allocation, so a group of tiny ones is bounded too.
const HELD_ROW: usize = 2 * size_of::<ResolvedSample>() + 32;

/// Where the walk stands on the fragments the index lists, see [`Walk::walked`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Reach {
    /// The list is whole, or the stream is joined from segments, no fragment joins it.
    Off,
    /// A stretch since the last fragment listed was not read.
    Behind,
    /// Read on from the last fragment listed, or from the start with none listed.
    Edge,
}

pub struct Mp4Reader {
    tables: Arc<Tables>,
    /// The walk of the tables' samples, at the next one out.
    cursor: Cursor,
    /// The sample of the tables given last.
    last: Option<SampleId>,
    stream_base: u64,
    chunks: VecDeque<Chunk>,
    buffered: u64,
    /// The place of the sample entry of the fragment's sample given last.
    given: u16,
    /// The tables a file started with, once a `moov` behind replaced them.
    opened: Option<Arc<Tables>>,
    /// The window holds what lies from here on, whatever the walk is past. [`SHUT`] for nothing.
    floor: u64,
    gates: [u64; MAX_TRACKS],
    off: [bool; MAX_TRACKS],
    walk: Option<Walk>,
    /// The sync samples whose NAL types said no random access point, ascending. The tables are
    /// shared and stay as read.
    false_keys: Vec<SampleId>,
    landing: [Land; MAX_TRACKS],
    leads: [Lead; MAX_TRACKS],
    /// The false keys found since [`Self::drop_false_keys`] last took them.
    found: Vec<SampleId>,
    /// Each track's last false key its index restarts went back past, see [`Tables::unkey`].
    priors: Vec<Option<Prior>>,
    built: Built,
    /// The walk is paced, see [`PACE_NS`].
    paced: bool,
}

const SHUT: u64 = u64::MAX;

/// Where a track stands on the random access point its next sample out must be.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Land {
    Off,
    /// A restart landed, its first sample is read for one.
    On,
    /// Its first sample was none and nothing earlier is read, it waits for the next, so many
    /// samples by now.
    Waiting(u16),
}

/// The samples a track passes over for a random access point, more than the 10 s most encoders
/// keep to at 50 pictures a second. Then the sync flag is taken for one.
const MAX_WAIT: u16 = 600;

/// Where a track stands on the pictures that lead an open random access point it started at.
/// They refer to pictures before it, which were not read.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Lead {
    Off,
    /// Its next sample out is the first.
    First,
    /// It started at an open point shown at this time, up to its next key.
    Open(i64),
}

/// What the demuxer does with a sample whose NAL types were read, see [`Mp4Reader::keyed`].
/// Outside semver, for the tests.
#[doc(hidden)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Keyed {
    /// Put out, a random access point or not.
    Put { key: bool },
    /// Not put out, its track restarts at the sync sample before it, read next.
    Back,
    /// Not put out, its track waits for a random access point.
    Skip,
}

enum Chunk {
    Retained(Memory),
    Owned(Vec<u8>),
}

impl Chunk {
    fn len(&self) -> usize {
        match self {
            Chunk::Retained(m) => m.len(),
            Chunk::Owned(v) => v.len(),
        }
    }

    fn data(&self) -> &[u8] {
        match self {
            Chunk::Retained(m) => m.data(),
            Chunk::Owned(v) => v,
        }
    }
}

/// Copies as much of `data` into `piece` as it has room for, the rest is given back.
fn fill<'data>(piece: &mut Vec<u8>, data: &'data [u8]) -> &'data [u8] {
    let (fits, rest) = data.split_at(data.len().min(piece.capacity() - piece.len()));
    piece.extend_from_slice(fits);
    rest
}

/// Smaller input chunks are copied instead of retained. Retaining pins the whole pool
/// slot, so a source dribbling tiny buffers would starve its pool.
const RETAIN_MIN: usize = 4096;

const OWNED_CHUNK_CAP: usize = 64 * 1024;

/// What is copied out of the pool is held in pieces of so many bytes.
const PIECE: usize = 1 << 20;

impl Mp4Reader {
    /// Resolve a movie from its head, which covers `ftyp` and the whole `moov`. A `moov`
    /// behind the `mdat` may be appended to the bytes before the `mdat`, as offsets are absolute.
    pub fn new(head: &[u8]) -> Result<Self, Mp4Error> {
        Self::bounded(head, &[], Limits::default())
    }

    pub fn indexed(head: &[u8], mfra: &[u8]) -> Result<Self, Mp4Error> {
        Self::bounded(head, mfra, Limits::default())
    }

    /// As [`Self::indexed`], the sample tables held to `limits`.
    pub fn bounded(head: &[u8], mfra: &[u8], limits: Limits) -> Result<Self, Mp4Error> {
        Ok(Self::shared(Arc::new(Tables::resolve(head, mfra, limits)?)))
    }

    /// A reader over tables resolved once and shared, so another run over the file folds
    /// nothing.
    // Cold path, once at construction.
    #[allow(clippy::disallowed_methods)]
    pub fn shared(tables: Arc<Tables>) -> Self {
        let walk = tables.frag.as_ref().map(|frag| Walk {
            reach: if frag.whole { Reach::Off } else { Reach::Behind },
            found: frag.known.clone(),
            ..Walk::new(&frag.ends)
        });
        let cursor = Cursor::new(&tables.stbl);
        let priors = vec![None; tables.tracks.len()];
        let mut reader = Self {
            tables,
            cursor,
            last: None,
            stream_base: 0,
            chunks: VecDeque::new(),
            buffered: 0,
            floor: SHUT,
            given: 0,
            opened: None,
            gates: [0; MAX_TRACKS],
            off: [false; MAX_TRACKS],
            walk,
            false_keys: Vec::new(),
            landing: [Land::Off; MAX_TRACKS],
            leads: [Lead::First; MAX_TRACKS],
            found: Vec::new(),
            priors,
            built: Built::default(),
            paced: false,
        };
        reader.reset_stream();
        reader
    }

    pub fn tracks(&self) -> &[Track] {
        &self.tables.tracks
    }

    pub fn samples(&self) -> Samples<'_> {
        self.tables.samples()
    }

    pub fn tables(&self) -> Arc<Tables> {
        Arc::clone(&self.tables)
    }

    pub fn reset_stream(&mut self) {
        self.reopen();
        self.cursor.seek_byte(&self.tables.stbl, 0);
        self.last = None;
        self.stream_base = 0;
        self.chunks.clear();
        (self.buffered, self.floor) = (0, SHUT);
        self.gates = self.off.map(|off| if off { SHUT } else { 0 });
        self.landing = [Land::Off; MAX_TRACKS];
        self.leads = [Lead::First; MAX_TRACKS];
        let (listed, start) = self.listed();
        let Self { walk, off, .. } = self;
        if let Some(walk) = walk {
            walk.restart(0);
            walk.rejoin(0, listed, start);
            (walk.shift, walk.anchor) = (0, None);
            for (gate, off) in walk.gates.iter_mut().zip(off.iter()) {
                *gate = if *off { Gate::Shut } else { Gate::Open };
            }
        }
    }

    /// Paces the walk of the tables by [`PACE_NS`], for a source that reads ranges in any
    /// order, which goes back for what the edits show again. A pushed file comes in the order it
    /// is stored and is walked so. Outside semver, for the tests, the demuxer paces its own
    /// reader.
    #[doc(hidden)]
    pub fn pace(&mut self, on: bool) {
        if self.paced != on && self.walk.is_none() {
            self.paced = on;
            self.cursor.go_back(&self.tables.stbl, on);
            self.repace();
        }
    }

    /// The selected video and audio tracks set the pace of a paced walk, the other selected
    /// ones are held to it. A track not selected is skipped as it lies.
    fn repace(&mut self) {
        let Self { cursor, tables, off, paced, .. } = self;
        cursor.pace(|track| match tables.rules.get(track) {
            Some(rule) if *paced && !off[track] => {
                let ticks = u128::from(PACE_NS) * u128::from(rule.timescale) / 1_000_000_000;
                (ticks.clamp(1, u128::from(u64::MAX)) as u64, rule.kind != TrackKind::Other)
            }
            _ => (0, false),
        });
    }

    /// Whether a track's edits show samples again and the walk goes back for them.
    pub(crate) fn goes_back(&self) -> bool {
        self.paced && self.tables.tracks.iter().any(|track| track.goes_back)
    }

    /// Whether `track` is selected, every track is until deselected.
    pub(crate) fn is_on(&self, track: usize) -> bool {
        self.off.get(track).is_some_and(|off| !off)
    }

    /// Outside semver, for the tests.
    #[doc(hidden)]
    pub fn select(&mut self, track: usize, on: bool) {
        let Some(off) = self.off.get_mut(track) else {
            return;
        };
        *off = !on;
        self.land(track, on);
        if self.paced {
            self.repace();
        }
        if let Some(walk) = self.walk.as_mut() {
            if let Some(gate) = walk.gates.get_mut(track) {
                *gate = if on { Gate::NextSync } else { Gate::Shut };
                walk.holds[track] = Hold::default();
                walk.freed.retain(|sample| sample.track_index != track);
            }
            return;
        }
        let video = self.tables.rules.get(track).is_some_and(|rule| rule.kind == TrackKind::Video);
        let keys = &self.false_keys;
        let any = !video || self.tables.table(track).keyless();
        let next = |(id, s): &(SampleId, Sample)| (s.sync() && !false_key(keys, *id)) || any;
        let from = self.cursor.rest(&self.tables.stbl, track).and_then(|mut rest| rest.find(next));
        self.gates[track] = if on { from.map_or(SHUT, |(_, s)| s.at()) } else { SHUT };
    }

    /// `track`'s next sample out is read for a random access point, where its samples can say.
    fn land(&mut self, track: usize, on: bool) {
        let read = self.tables.rules.get(track).is_some_and(|rule| rule.rap.is_some());
        if let Some(land) = self.landing.get_mut(track) {
            *land = if on && read { Land::On } else { Land::Off };
            self.leads[track] = Lead::First;
        }
    }

    /// Whether a track waits to read its first sample out for a random access point.
    pub(crate) fn is_landing(&self) -> bool {
        self.landing.iter().any(|land| *land != Land::Off)
    }

    /// No track waits for a random access point, nothing is left to read for one.
    pub(crate) fn landed(&mut self) {
        self.landing = [Land::Off; MAX_TRACKS];
    }

    /// Outside semver, for the tests.
    #[doc(hidden)]
    pub fn rejoin(&mut self, track: usize, to_byte: u64, point: u64) {
        if track >= MAX_TRACKS {
            return;
        }
        if let Some(walk) = self.walk.as_mut() {
            // the other tracks keep what they hold, it lies before the resume
            let mut freed = std::mem::take(&mut walk.freed);
            freed.retain(|sample| sample.track_index != track);
            let mut holds = std::mem::take(&mut walk.holds);
            for (at, hold) in holds.iter_mut().enumerate() {
                match at != track && !hold.group.is_empty() {
                    true => hold.from = walk.resume(at, &self.cursor, hold.from),
                    false => *hold = Hold::default(),
                }
            }
            for track in 0..walk.gates.len() {
                if walk.gates[track] == Gate::Open {
                    let rest = walk.resume(track, &self.cursor, Rejoin::default());
                    walk.gates[track] = Gate::Past { rest };
                }
            }
            walk.restart(to_byte);
            if self.tables.frag.as_ref().is_some_and(|frag| to_byte > frag.start) {
                walk.behind_start();
            }
            (walk.freed, walk.holds) = (freed, holds);
            let rule = self.tables.rules.get(track);
            if let Some(gate) = walk.gates.get_mut(track) {
                *gate = match rule.map(|rule| (rule.kind, rule.pre_roll_ns)) {
                    Some((TrackKind::Video, _)) => Gate::From { bound_ns: point },
                    Some((TrackKind::Audio, lead)) => {
                        Gate::From { bound_ns: point.saturating_sub(lead) }
                    }
                    _ => Gate::Open,
                };
            }
            self.off[track] = false;
            self.land(track, true);
            self.chunks.clear();
            (self.buffered, self.stream_base, self.floor) = (0, to_byte, SHUT);
            return;
        }
        // a paced walk stands at no one place, the others go on where they are
        if !self.paced {
            let resume = self.cursor.peek().map_or(SHUT, |(_, s)| s.at());
            self.gates.iter_mut().for_each(|gate| *gate = (*gate).max(resume));
        }
        let mut fresh = [0u64; MAX_TRACKS];
        let off = self.off;
        let keys = &self.false_keys;
        let from = (to_byte, self.paced);
        self.tables.gates((Some(point), point), from, &|i| !off[i], keys, &mut fresh);
        (self.gates[track], self.off[track]) = (fresh[track], false);
        self.land(track, true);
        self.chunks.clear();
        self.buffered = 0;
        self.stream_base = to_byte;
        match self.paced {
            true => {
                self.repace();
                self.cursor.seek_track(&self.tables.stbl, track, to_byte);
            }
            false => self.cursor.seek_byte(&self.tables.stbl, to_byte),
        }
    }

    /// Caption track `track`, rejoined, reads from its sample up at `point` where that lies
    /// before its gate. Each sample is asked alone, so only a pulled source may go back for it.
    /// The other tracks keep their gates and put nothing out twice.
    pub(crate) fn rejoin_up(&mut self, track: usize, point: u64) {
        if self.walk.is_some() || track >= MAX_TRACKS || self.off[track] {
            return;
        }
        let Some(from) = self.tables.caption_from(track, point, self.paced) else { return };
        if from < self.gates[track] {
            self.gates[track] = from;
            if self.paced {
                if self.cursor.front(track).is_none_or(|(_, next)| from <= next.at()) {
                    self.cursor.seek_track(&self.tables.stbl, track, from);
                }
            } else if self.cursor.peek().is_none_or(|(_, s)| from <= s.at()) {
                self.cursor.seek_byte(&self.tables.stbl, from);
            }
        }
    }

    /// Follow a source that restarted at `to_byte` for a seek to `point`. Each track passes
    /// from its own sample, see [`Tables::restart`]. A fragmented stream gates by stamps as
    /// fragments arrive, and `to_byte` has to be the first byte of a box.
    pub fn seek_stream(&mut self, to_byte: u64, point: Option<u64>, video_from: u64) -> Restart {
        self.reopen();
        self.chunks.clear();
        (self.buffered, self.floor) = (0, SHUT);
        self.stream_base = to_byte;
        for track in 0..self.tables.rules.len().min(MAX_TRACKS) {
            self.land(track, !self.off[track]);
        }
        let (listed, start) = self.listed();
        if let Some(walk) = self.walk.as_mut() {
            walk.restart(to_byte);
            if to_byte > start {
                walk.behind_start();
            }
            walk.rejoin(to_byte, listed, start);
            for ((gate, rule), off) in walk.gates.iter_mut().zip(&self.tables.rules).zip(self.off) {
                *gate = match (rule.kind, point, off) {
                    (_, _, true) => Gate::Shut,
                    (TrackKind::Video, _, _) => {
                        Gate::From { bound_ns: point.unwrap_or(video_from) }
                    }
                    (TrackKind::Audio, Some(point), _) => {
                        Gate::From { bound_ns: point.saturating_sub(rule.pre_roll_ns) }
                    }
                    _ => Gate::Open,
                };
            }
            return Restart { to_byte, at_ns: point.unwrap_or(video_from) };
        }
        let off = self.off;
        let keys = &self.false_keys;
        let (at, from) = ((point, video_from), (to_byte, self.paced));
        let restart = self.tables.gates(at, from, &|i| !off[i], keys, &mut self.gates);
        for (gate, off) in self.gates.iter_mut().zip(self.off) {
            *gate = if off { SHUT } else { *gate };
        }
        self.cursor.seek_byte(&self.tables.stbl, restart.to_byte);
        restart
    }

    pub fn is_fragmented(&self) -> bool {
        self.walk.is_some()
    }

    /// The next read of `look`, None once it is over.
    pub(crate) fn look_wants(&self, look: &mut Look) -> Option<(u64, u32)> {
        look.want(&self.tables, self.walk.as_ref().map_or(&[], |walk| &walk.walked))
    }

    /// The bytes `look` wanted, the caption they are. See [`Look::served`].
    pub(crate) fn look_served(&self, look: &mut Look, mem: Memory) -> Option<ResolvedSample> {
        look.served(&self.tables, self.walk.as_ref().map(|walk| &walk.found), mem)
    }

    /// The looks back a seek to `point` from byte `from` takes, one a caption track that is on.
    pub(crate) fn looks(&self, point: u64, from: u64) -> impl Iterator<Item = Look> + '_ {
        let listed = self.tables.fragments();
        let ahead = self.walk.as_ref().is_some_and(|walk| walk.found.is_ahead());
        let at = listed.binary_search_by_key(&from, |fragment| fragment.offset).ok();
        // the walk passes over the data of a `moof` it restarts at
        let next = at.filter(|_| ahead).and_then(|at| listed.get(at + 1));
        let until = next.map_or(from, |next| next.offset);
        self.captions_on().map(move |track| Look::new(track, point, (from, until), ahead))
    }

    /// The caption tracks that are on, the only ones whose link moves a restart of the index.
    pub(crate) fn captions_on(&self) -> impl Iterator<Item = usize> + '_ {
        let on = |track: &usize| self.tables.caption(*track, &|track| self.is_on(track));
        (0..self.tables.tracks.len()).filter(on)
    }

    /// How many caption tracks that are on have their sample up at `point`, else their next,
    /// stored before `from`, where a pushed source restarted. Those captions do not come.
    pub(crate) fn captions_before(&self, point: u64, from: u64) -> usize {
        if self.walk.is_some() {
            return 0;
        }
        let before = |&track: &usize| {
            let caption = || self.tables.caption_from(track, point, false);
            self.is_on(track) && caption().is_some_and(|at| at < from)
        };
        (0..self.tables.tracks.len()).filter(before).count()
    }

    /// Whether the tables list a fragment, and the first byte past the `moov` one may take.
    fn listed(&self) -> (bool, u64) {
        self.tables
            .frag
            .as_ref()
            .map_or((false, 0), |frag| (!frag.fragments.is_empty(), frag.start))
    }

    /// Fragments walked past the list joined the index since it was built, as many as pay for
    /// a copy of it unless `now`.
    pub(crate) fn walked_due(&self, now: bool) -> bool {
        let Some(walk) = &self.walk else { return false };
        let fresh = walk.walked.len().saturating_sub(walk.published);
        let held = self.tables.fragments().len() + walk.published;
        walk.found.due(now) || (fresh > 0 && (now || fresh >= held / 2))
    }

    /// The next buffer starts a media segment. A walk not at a box boundary, or told to
    /// `reset`, drops what it holds. `media_ns` is the media time that lands on `stream_ns`.
    /// Outside semver, for the tests.
    #[doc(hidden)]
    pub fn mark(&mut self, reset: bool, stream_ns: Option<u64>, media_ns: Option<u64>) {
        let end = self.stream_base + self.buffered;
        let late = late_ns(&self.tables.tracks);
        let Some(walk) = self.walk.as_mut() else {
            return;
        };
        let clean = match walk.step {
            Step::Box => walk.at == end || walk.at == u64::MAX,
            // one of size 0 goes on to the end (4.2)
            Step::Skip { end, .. } => end == u64::MAX,
            _ => false,
        };
        let clean = clean && walk.run.is_empty() && walk.moof.is_none();
        if !clean && !reset && !matches!(walk.step, Step::Lost | Step::Scan) {
            walk.error.get_or_insert(Mp4Error::Inconsistent("a segment ended inside a box"));
        }
        self.chunks.clear();
        (self.stream_base, self.buffered, self.floor) = (end, 0, SHUT);
        match clean && !reset {
            true => (walk.at, walk.step, walk.kept) = (end, Step::Box, None),
            false => walk.restart(end),
        }
        walk.marked = true;
        walk.reach = Reach::Off;
        if let Some(stream) = stream_ns {
            let to = i64::try_from(stream).unwrap_or(i64::MAX);
            match media_ns {
                Some(media) => {
                    let media = i64::try_from(media).unwrap_or(i64::MAX);
                    walk.shift = media.saturating_sub(to).saturating_add(late);
                    walk.anchor = None;
                }
                None => walk.anchor = Some(stream),
            }
            walk.covered = [Covered::NONE; MAX_TRACKS];
        }
    }

    /// Outside semver, for the tests.
    #[doc(hidden)]
    pub fn shift_ns(&self) -> i64 {
        self.walk.as_ref().map_or(0, |walk| walk.shift)
    }

    /// Outside semver, for the tests.
    #[doc(hidden)]
    pub fn init_epoch(&self) -> u32 {
        self.walk.as_ref().map_or(0, |walk| walk.epoch)
    }

    /// Outside semver, for the tests.
    #[doc(hidden)]
    pub fn take_error(&mut self) -> Option<Mp4Error> {
        self.walk.as_mut().and_then(|walk| walk.error.take())
    }

    /// Outside semver, for the tests.
    #[doc(hidden)]
    pub fn is_lost(&self) -> bool {
        self.walk.as_ref().is_some_and(|walk| walk.step == Step::Lost && !walk.marked)
    }
    /// Feed the next chunk of the whole file. Chunks of at least `RETAIN_MIN` bytes are
    /// retained (a refcount move), smaller ones are copied.
    pub fn push(&mut self, chunk: Memory) {
        if chunk.is_empty() {
            return;
        }
        if chunk.len() >= RETAIN_MIN {
            self.buffered += chunk.len() as u64;
            self.chunks.push_back(Chunk::Retained(chunk));
        } else {
            self.push_bytes(chunk.data());
        }
    }

    /// The chunks kept whole, each a slot of the pool it came from.
    pub(crate) fn retained(&self) -> u32 {
        self.chunks.iter().filter(|chunk| matches!(chunk, Chunk::Retained(_))).count() as u32
    }

    // Cold path, small dribbles and tests only.
    #[allow(clippy::disallowed_methods)]
    pub fn push_bytes(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.buffered += data.len() as u64;
        let rest = match self.chunks.back_mut() {
            Some(Chunk::Owned(v)) if v.len() < OWNED_CHUNK_CAP => return v.extend_from_slice(data),
            Some(Chunk::Owned(v)) => fill(v, data),
            _ => data,
        };
        if !rest.is_empty() {
            self.chunks.push_back(Chunk::Owned(rest.to_vec()));
        }
    }

    /// The next sample whose bytes are fully buffered. A sample inside one retained chunk is
    /// a zero-copy slice, one straddling a chunk boundary is gathered by copy.
    pub fn next_sample(&mut self) -> Option<ResolvedSample> {
        if self.walk.is_some() {
            let sample = self.next_fragment_sample();
            self.given = sample.as_ref().map_or(self.given, |sample| sample.entry);
            return sample;
        }
        let Some((id, s)) = self.wanted() else {
            // Bytes behind the last sample, a trailing `moov`, would pin the source's slots.
            self.drop_before(self.stream_base + self.buffered);
            return None;
        };
        let mut sample = self.slice(s)?;
        self.cursor.advance(&self.tables.stbl);
        sample.span = self.span_ahead(id, s);
        sample.entry = self.tables.entry_of(id);
        self.last = Some(id);
        Some(sample)
    }

    /// The span of sample `id` of the tables the walk just passed. A text sample's is up until
    /// its track's next, which the walk now stands at. The last with fragments behind it is up as
    /// long as its `stts` states (8.6.1.2).
    fn span_ahead(&self, id: SampleId, s: Sample) -> Option<i64> {
        match self.tables.rules.get(s.track()) {
            Some(rule) if rule.text => {
                let next = self.cursor.front(s.track());
                let table = self.walk.as_ref().map(|_| self.tables.table(s.track()));
                next.map(|(_, next)| next.pts().saturating_sub(s.pts()))
                    .or_else(|| table?.lasts(id.number()))
            }
            Some(_) => self.tables.lasts(id),
            None => None,
        }
    }

    /// The next sample a gate lets out, the walk left at it.
    fn wanted(&mut self) -> Option<(SampleId, Sample)> {
        let Self { tables, cursor, gates, .. } = self;
        while cursor.peek().is_some_and(|(_, s)| s.at() < gates[s.track()]) {
            cursor.advance(&tables.stbl);
        }
        cursor.peek()
    }

    /// What [`ResolvedSample::span`] holds for sample `id`. Outside semver, for the tests.
    #[doc(hidden)]
    pub fn span_at(&self, id: SampleId) -> Option<i64> {
        self.tables.span_of(id, self.paced)
    }

    pub(crate) fn entry_at(&self, id: SampleId) -> u16 {
        self.tables.entry_of(id)
    }

    /// Whether edits that go back show samples of `track` again.
    #[inline]
    pub(crate) fn steps_back(&self, track: usize) -> bool {
        self.tables.stbl.get(track).is_some_and(TrackTable::steps_back)
    }

    /// Between which stamps the PCM `id` is heard where edits that go back cut it.
    pub(crate) fn heard(&self, id: SampleId) -> (Option<i64>, Option<i64>) {
        self.tables.stbl.get(id.track()).map_or((None, None), |table| table.heard(id))
    }

    /// The sample [`Self::next_sample`] gave last, None for a fragment's.
    pub(crate) fn last_index(&self) -> Option<SampleId> {
        self.last.filter(|_| self.walk.is_none())
    }

    /// Whether sample `index` of `track`, `sync` by its tables, goes out as a keyframe, by the
    /// NAL types of its `data` for H.264 and H.265. A sync sample that is no random access point
    /// leaves the index [`Self::seek_index`] gives. The first a restart lands on steps its
    /// track back to the sync sample before it where the bytes before can be read again,
    /// `back`, else the track waits for the next random access point, or for a sync sample that is
    /// an I picture. After [`MAX_WAIT`] samples any sync sample does. Outside semver, for the
    /// tests.
    #[doc(hidden)]
    pub fn keyed(
        &mut self,
        track: usize,
        index: Option<SampleId>,
        sync: bool,
        data: &[u8],
        back: bool,
    ) -> Keyed {
        let place = index.map_or(self.given, |id| self.tables.entry_of(id));
        let Some((syntax, len)) = self.syntax_of(track, place) else {
            return Keyed::Put { key: sync };
        };
        // an I picture the tables name an open point is one, QuickTime leads those of H.264 with
        // no recovery point
        let named = || index.is_some_and(|id| self.tables.table(track).names_open(id.number()));
        let read = match rap::random_access(syntax, len, data) {
            Some(false) if sync && named() => Some(rap::is_intra(syntax, len, data)),
            read => read,
        };
        let key = read.unwrap_or(sync);
        let false_sync = sync && read == Some(false);
        if let Some(i) = index.filter(|_| false_sync)
            && let Err(at) = self.false_keys.binary_search(&i)
        {
            self.false_keys.insert(at, i);
            self.found.push(i);
        }
        let land = self.landing.get(track).copied().unwrap_or(Land::Off);
        let step = match (land, key, false_sync) {
            (Land::Off, ..) => return Keyed::Put { key },
            (Land::On, false, true) if back => {
                match index.is_some_and(|i| self.step_back(track, i)) {
                    true => return Keyed::Back,
                    false => Keyed::Put { key },
                }
            }
            (Land::On, false, true) => {
                self.landing[track] = Land::Waiting(1);
                return Keyed::Skip;
            }
            (Land::Waiting(passed), false, _)
                if !false_sync || (passed < MAX_WAIT && !rap::is_intra(syntax, len, data)) =>
            {
                self.landing[track] = Land::Waiting(passed.saturating_add(1));
                return Keyed::Skip;
            }
            _ => Keyed::Put { key },
        };
        self.landing[track] = Land::Off;
        step
    }

    /// The NAL syntax and length size of a sample of `track` and its entry `place`.
    fn syntax_of(&self, track: usize, place: u16) -> Option<(NalSyntax, u8)> {
        let rule = self.tables.rules.get(track)?.rap;
        match place {
            0 => rule,
            _ => rule.and(self.tables.tracks.get(track)).and_then(|t| rap_of(t.entry_at(place))),
        }
    }

    /// Whether `s`, put out next, a key where its `sync` says, leads the open point its track
    /// started at and refers to what was not read. It is decoded by those that can and not shown.
    pub(crate) fn leads(&mut self, s: &ResolvedSample) -> bool {
        let Some(&lead) = self.leads.get(s.track_index) else { return false };
        let open = match (lead, s.sync) {
            (Lead::Off, _) => return false,
            (Lead::Open(at), false) if s.pts >= at => return false,
            (Lead::Open(_), true) | (Lead::First, false) => None,
            _ => self.syntax_of(s.track_index, s.entry),
        };
        let data = s.payload.data();
        match (lead, open) {
            (Lead::Open(_), Some((syntax, len))) => return rap::leads_open(syntax, len, data),
            (_, Some((syntax, len))) if rap::is_open(syntax, len, data) => {
                self.leads[s.track_index] = Lead::Open(s.pts);
            }
            _ => self.leads[s.track_index] = Lead::Off,
        }
        false
    }

    /// Restarts `track` at the last sync sample before sample `from` its NAL types did not
    /// refuse, the other tracks going on past `from`. False when there is none.
    fn step_back(&mut self, track: usize, from: SampleId) -> bool {
        if self.walk.is_some() {
            return false;
        }
        let Some((id, s)) = self.tables.key_before(track, from, &self.false_keys, None) else {
            return false;
        };
        // a paced walk takes the track back alone, the others go back to what was not read
        // with the plan
        if self.paced {
            self.gates[track] = s.at();
            self.cursor.rewind(&self.tables.stbl, std::iter::once(id));
            return true;
        }
        let past = from.at().saturating_add(1);
        self.gates.iter_mut().for_each(|gate| *gate = (*gate).max(past));
        self.gates[track] = s.at();
        self.cursor.seek_id(&self.tables.stbl, id);
        true
    }

    /// Takes the false keys found since last asked out of `index`, the [`Self::seek_index`]
    /// built last, each at the cost of the entries it changes.
    pub(crate) fn drop_false_keys(&mut self, index: &mut Index) -> IndexDrop {
        let Self { tables, false_keys, found, priors, built, .. } = self;
        let lead = tables.lead();
        let mut changed = false;
        for key in found.drain(..) {
            let Some(prior) = priors.get_mut(key.track()) else { continue };
            let patched = tables.unkey(index, key, false_keys, prior);
            if lead == Some(key.track()) {
                built.found += 1;
                built.dropped += u64::from(patched);
            }
            changed |= patched;
        }
        match (built.worn(), changed) {
            (true, _) => IndexDrop::Rebuild,
            (false, true) => IndexDrop::Patched,
            (false, false) => IndexDrop::Same,
        }
    }

    /// The seek index of the tables without the false keys found so far, naming the captions
    /// of the text tracks where `captions`. The false keys found are in it.
    pub(crate) fn seek_index(&mut self, on: &dyn Fn(usize) -> bool, captions: bool) -> Index {
        let (walked, found) = self.walk.as_mut().map_or((&[][..], None), |walk| {
            walk.published = walk.walked.len();
            walk.found.told();
            (&walk.walked, Some(&walk.found))
        });
        let (index, keys) =
            self.tables.index_without(on, &self.false_keys, (captions, self.paced), walked, found);
        self.found.clear();
        let entries = index.entries.len() as u64;
        self.built = Built { keys: keys as u64, entries, ..Built::default() };
        index
    }

    /// Outside semver, for the tests.
    #[doc(hidden)]
    pub fn next_wanted(&mut self) -> Option<(SampleId, Sample)> {
        if self.walk.is_some() {
            return None;
        }
        let next = self.wanted()?;
        self.cursor.advance(&self.tables.stbl);
        Some(next)
    }

    /// Whether a range may read the bytes from `from` up to `sample`, they hold no sample of
    /// another selected track. The walk in file order went past any such already, a paced one
    /// may have read it or have it still to read.
    pub(crate) fn clear(&mut self, from: u64, sample: &Sample) -> bool {
        let gap = (from, sample.offset());
        !self.paced || gap.1 <= from || !self.cursor.holds(&self.tables.stbl, gap)
    }

    /// The walk back at sample `id`, when it is past it.
    pub(crate) fn rewind_to(&mut self, id: SampleId) {
        self.rewind(std::iter::once(id));
    }

    /// The walk back at the first of `ids`, samples it gave and that were not read, in the order
    /// given, when it is past it. A paced walk takes each track back to its first of them.
    pub(crate) fn rewind(&mut self, mut ids: impl Iterator<Item = SampleId>) {
        if self.paced {
            return self.cursor.rewind(&self.tables.stbl, ids);
        }
        let Some(id) = ids.next() else { return };
        if self.cursor.peek().is_none_or(|(next, _)| id < next) {
            self.cursor.seek_id(&self.tables.stbl, id);
        }
    }

    /// Octets pushed and not let go of yet.
    pub fn held(&self) -> u64 {
        self.buffered
    }

    fn drop_before(&mut self, start: u64) {
        let start = if start > self.floor { self.kept_from(start) } else { start };
        while let Some(front) = self.chunks.front() {
            let flen = front.len() as u64;
            if self.stream_base + flen > start {
                break;
            }
            self.stream_base += flen;
            self.buffered -= flen;
            self.chunks.pop_front();
        }
    }

    /// The first byte the window keeps for a walk at `start`, past the floor.
    #[cold]
    fn kept_from(&mut self, start: u64) -> u64 {
        if start - self.floor > KEPT_MAX {
            // no `moof` came for what is kept, the boxes since count too
            self.let_go();
        }
        start.min(self.floor)
    }

    /// The sample at `start` waits for bytes past the window. Once it spans two chunks they
    /// are copied out so a sample larger than the source's pool does not pin every slot, into
    /// pieces that stay where they are. Only the last has room left.
    // Per input chunk of a sample wider than the window, every such sample in push mode.
    #[allow(clippy::disallowed_methods)]
    fn gather_from(&mut self, start: u64) {
        let start = start.min(self.floor);
        let retained = self.chunks.iter().position(|c| matches!(c, Chunk::Retained(_)));
        let Some(mut at) = retained.filter(|_| self.chunks.len() > 1 && start >= self.stream_base)
        else {
            return;
        };
        while at < self.chunks.len() {
            let empty = Chunk::Owned(Vec::new());
            let chunk = std::mem::replace(&mut self.chunks[at], empty);
            let mut data = chunk.data();
            if at == 0 {
                data = data.get((start - self.stream_base) as usize..).unwrap_or_default();
                let gone = (chunk.len() - data.len()) as u64;
                (self.stream_base, self.buffered) = (self.stream_base + gone, self.buffered - gone);
            } else if let Some(Chunk::Owned(piece)) = self.chunks.get_mut(at - 1) {
                data = fill(piece, data);
            }
            if data.is_empty() {
                self.chunks.remove(at);
                continue;
            }
            let left = data.len();
            self.chunks[at] = Chunk::Owned(match chunk {
                Chunk::Owned(mut own) => {
                    own.drain(..own.len() - left);
                    own
                }
                Chunk::Retained(_) => {
                    let mut piece =
                        Vec::with_capacity(left.max((self.buffered as usize).min(PIECE)));
                    piece.extend_from_slice(data);
                    piece
                }
            });
            at += 1;
        }
    }

    fn peek(&self, at: u64, out: &mut [u8]) -> bool {
        let Some(end) = at.checked_add(out.len() as u64) else {
            return false;
        };
        if at < self.stream_base || end > self.stream_base + self.buffered {
            return false;
        }
        let (mut base, mut done) = (self.stream_base, 0usize);
        for chunk in &self.chunks {
            let clen = chunk.len() as u64;
            if at + (done as u64) < base + clen && done < out.len() {
                let lo = (at + done as u64 - base) as usize;
                let take = (out.len() - done).min(chunk.len() - lo);
                out[done..done + take].copy_from_slice(&chunk.data()[lo..lo + take]);
                done += take;
            }
            base += clen;
        }
        done == out.len()
    }

    fn slice(&mut self, s: Sample) -> Option<ResolvedSample> {
        let start = s.offset();
        let end = s.offset().checked_add(s.size() as u64)?;
        self.drop_before(start);

        // an empty sample needs no byte, one behind the window does not wait for it
        let gone = start < self.stream_base && s.size() != 0;
        if gone || end > self.stream_base + self.buffered {
            self.gather_from(start);
            return None;
        }
        if s.size() == 0 {
            // Zero-length sample. `Vec::new()` does not allocate.
            #[allow(clippy::disallowed_methods)]
            return Some(ResolvedSample {
                track_index: s.track(),
                pts: s.pts(),
                dts: s.dts,
                sync: s.sync(),
                hidden: s.hidden(),
                span: None,
                entry: 0,
                payload: SamplePayload::Copied(Vec::new()),
            });
        }

        let mut base = self.stream_base;
        let mut idx = 0usize;
        while idx < self.chunks.len() {
            let clen = self.chunks[idx].len() as u64;
            if start < base + clen {
                break;
            }
            base += clen;
            idx += 1;
        }
        let rel = (start - base) as usize;
        let sliced = match &self.chunks[idx] {
            Chunk::Retained(m) => m.slice(rel, s.size() as usize),
            Chunk::Owned(_) => None,
        };
        let payload = match sliced {
            Some(m) => SamplePayload::Slice(m),
            None => {
                // Cold path, only for a sample crossing retained chunk bounds.
                #[allow(clippy::disallowed_methods)]
                let mut v = Vec::with_capacity(s.size() as usize);
                let (mut at, mut cbase, mut i) = (start, base, idx);
                while at < end {
                    let c = &self.chunks[i];
                    let lo = (at - cbase) as usize;
                    let take = ((end - at) as usize).min(c.len() - lo);
                    v.extend_from_slice(&c.data()[lo..lo + take]);
                    at += take as u64;
                    cbase += c.len() as u64;
                    i += 1;
                }
                SamplePayload::Copied(v)
            }
        };
        Some(ResolvedSample {
            track_index: s.track(),
            pts: s.pts(),
            dts: s.dts,
            sync: s.sync(),
            hidden: s.hidden(),
            span: None,
            entry: 0,
            payload,
        })
    }

    /// Takes `sample` of a track that holds back. A random access point at or before the point of
    /// the seek starts its group anew, by its NAL types where they say. The first sample past the
    /// point lets the group out ahead of it. Without a group the track waits for its next key.
    fn hold(&mut self, sample: ResolvedSample, at: u64) -> Option<ResolvedSample> {
        let track = sample.track_index;
        let syntax = self.syntax_of(track, sample.entry);
        let rule = self.tables.rules.get(track)?;
        let walk = self.walk.as_mut()?;
        let Some(&Gate::From { bound_ns }) = walk.gates.get(track) else { return Some(sample) };
        let shift = i128::from(walk.shift);
        let key =
            syntax.and_then(|(syntax, len)| rap::random_access(syntax, len, sample.payload.data()));
        let (key, past) = (key.unwrap_or(sample.sync), rule.stamp(sample.pts, shift) > bound_ns);
        let hold = walk.holds.get_mut(track)?;
        if !hold.from.takes(at) {
            return None;
        }
        hold.from = Rejoin::default();
        match (key, past) {
            (true, false) => {
                (hold.bytes, hold.weak) = (0, false);
                hold.group.clear();
            }
            (false, _) if hold.group.is_empty() && !hold.every => return None,
            (false, _) if hold.group.is_empty() => hold.weak = true,
            (true, true) if hold.group.is_empty() => {
                walk.release(track);
                return Some(sample);
            }
            _ => {}
        }
        // a copy, the window would hold every slot of the source's pool
        let sample = sample.owned();
        hold.bytes += sample.payload.data().len() + HELD_ROW;
        hold.group.push(sample);
        let from = hold.group.first().map_or(0, |first| rule.stamp(first.pts, shift));
        if past {
            walk.release(track);
        } else if walk.holds.iter().map(|hold| hold.bytes).sum::<usize>() > HELD_MAX {
            let weak = walk.holds[track].weak;
            match weak || self.tables.last_key_before(&walk.walked, bound_ns, from) {
                true => walk.release(track),
                false => walk.holds[track] = Hold { on: true, ..Hold::default() },
            }
        }
        None
    }

    /// Whether the tables state samples past the end of the file.
    pub(crate) fn past_end(&self) -> bool {
        self.tables.stbl.iter().any(TrackTable::past_end)
    }

    /// Whether the stream, over at octet `len`, ended inside a box or ahead of a sample the box
    /// before it states. A box to the end of the file has none to miss, and [`Self::finish`] says
    /// it of a fragment.
    pub(crate) fn cut_at(&self, len: u64) -> bool {
        if self.stream_base + self.buffered != len {
            return false;
        }
        let Some(walk) = self.walk.as_ref() else { return self.past_end() };
        let end = match walk.step {
            _ if walk.inside() => return false,
            Step::Box => walk.at,
            Step::Mdat { end, .. }
            | Step::Gather { end, .. }
            | Step::Skip { end, .. }
            | Step::Tables { end } => end,
            Step::Scan | Step::Lost => return false,
        };
        end > len && end != u64::MAX
    }

    /// The stream is over, what is held back goes out. One cut inside a fragment is said.
    pub fn finish(&mut self) {
        let Some(walk) = self.walk.as_mut() else { return };
        walk.part(&self.tables);
        if walk.inside() {
            let len = self.stream_base + self.buffered;
            walk.error.get_or_insert(Mp4Error::CutShort { len });
        }
        for track in 0..walk.holds.len() {
            if !walk.holds[track].group.is_empty() {
                walk.release(track);
            }
        }
    }

    /// Past the sample of the tables the walk waits for, once the stream is over ahead of its end.
    /// The samples behind it may be in, a broken size runs over them. Where the stream ended, None
    /// when it waits for none.
    pub(crate) fn skip_cut(&mut self) -> Option<u64> {
        let waits = match self.walk.as_ref().map(|walk| walk.step) {
            None => self.wanted(),
            Some(Step::Tables { end }) => self.wanted_within(end),
            Some(_) => None,
        };
        waits?;
        self.cursor.advance(&self.tables.stbl);
        Some(self.stream_base + self.buffered)
    }

    fn next_fragment_sample(&mut self) -> Option<ResolvedSample> {
        loop {
            if let Some(sample) = self.walk.as_mut()?.freed.pop_front() {
                return Some(sample);
            }
            let (step, at) = self.walk.as_ref().map(|walk| (walk.step, walk.at))?;
            match step {
                Step::Lost => {
                    self.chunks.clear();
                    (self.stream_base, self.buffered) = (self.stream_base + self.buffered, 0);
                    self.floor = SHUT;
                    return None;
                }
                Step::Scan => {
                    self.floor = SHUT;
                    let (found, next) = self.scan(at, u64::MAX);
                    let walk = self.walk.as_mut()?;
                    walk.at = next;
                    if found {
                        walk.step = Step::Box;
                        continue;
                    }
                    self.drop_before(next);
                    return None;
                }
                Step::Skip { end, .. } => {
                    let (found, next) = self.scan(at, end);
                    let over = self.stream_base + self.buffered >= end;
                    let walk = self.walk.as_mut()?;
                    if found {
                        walk.at = next;
                        let runs = BoxError::Malformed("a box that runs over a fragment");
                        walk.scan(Some(Mp4Error::Box(runs)), &self.tables);
                    } else if over {
                        (walk.at, walk.step) = (end, Step::Box);
                    } else {
                        walk.at = next;
                        self.drop_before(next);
                        self.gather_kept();
                        return None;
                    }
                }
                Step::Mdat { data, end } => {
                    let walk = self.walk.as_mut()?;
                    match walk.run.get(walk.next).copied() {
                        Some((s, Rest { ticks, entry, .. })) => {
                            let mut sample = self.slice(s)?;
                            let walk = self.walk.as_mut()?;
                            sample.entry = entry;
                            sample.span = match self.tables.rules.get(s.track()) {
                                // the next may hold no octet and is not read, nothing is up then
                                Some(rule) if rule.text => Some(i64::from(ticks)),
                                Some(rule) if rule.kind == TrackKind::Audio => {
                                    let track = &self.tables.tracks[s.track()];
                                    track.decodes(entry, || Some(i64::from(ticks)))
                                }
                                _ => None,
                            };
                            walk.next += 1;
                            match walk.holds[s.track()].on {
                                false => return Some(sample),
                                true => match self.hold(sample, s.offset()) {
                                    Some(sample) => return Some(sample),
                                    None => continue,
                                },
                            }
                        }
                        None => {
                            walk.run.clear();
                            (walk.next, walk.at) = (0, data);
                            walk.step = match data < end {
                                true => Step::Skip { start: data, end },
                                false => Step::Box,
                            };
                            self.floor = SHUT;
                        }
                    }
                }
                Step::Tables { end } => {
                    let Some((id, wanted)) = self.wanted_within(end) else {
                        let walk = self.walk.as_mut()?;
                        (walk.at, walk.step) = (end, Step::Box);
                        continue;
                    };
                    let mut sample = self.slice(wanted)?;
                    self.cursor.advance(&self.tables.stbl);
                    sample.span = self.span_ahead(id, wanted);
                    sample.entry = self.tables.entry_of(id);
                    match self.walk.as_ref()?.holds[wanted.track()].on {
                        false => return Some(sample),
                        true => match self.hold(sample, wanted.offset()) {
                            Some(sample) => return Some(sample),
                            None => continue,
                        },
                    }
                }
                Step::Box => {
                    self.drop_before(at);
                    let mut head = [0u8; 16];
                    if !self.peek(at, &mut head[..8]) {
                        self.gather_kept();
                        return None;
                    }
                    let size = u64::from(u32::from_be_bytes([head[0], head[1], head[2], head[3]]));
                    let kind = [head[4], head[5], head[6], head[7]];
                    let (header, size) = match size {
                        1 if !self.peek(at, &mut head) => {
                            self.gather_kept();
                            return None;
                        }
                        1 => (
                            16u64,
                            u64::from_be_bytes([
                                head[8], head[9], head[10], head[11], head[12], head[13], head[14],
                                head[15],
                            ]),
                        ),
                        0 => (8, u64::MAX - at),
                        size => (8, size),
                    };
                    let Some(end) = at.checked_add(size).filter(|_| size >= header) else {
                        let small = BoxError::Malformed("box size smaller than its own header");
                        self.walk.as_mut()?.scan(Some(Mp4Error::Box(small)), &self.tables);
                        continue;
                    };
                    let moov = kind == boxes::boxtype::MOOV;
                    if (moov || kind == boxes::boxtype::MOOF) && size - header > MAX_FRAGMENT_HEAD {
                        let large = Mp4Error::FragmentTooLarge { limit: MAX_FRAGMENT_HEAD };
                        self.walk.as_mut()?.scan(Some(large), &self.tables);
                    } else if moov || kind == boxes::boxtype::MOOF {
                        let walk = self.walk.as_mut()?;
                        walk.part(&self.tables);
                        walk.head.clear();
                        walk.at = at + header;
                        walk.step = Step::Gather { moov, start: at, end };
                    } else if kind == boxes::boxtype::MDAT {
                        self.enter_mdat(at, (at + header, end));
                    } else if matches!(&kind, b"free" | b"skip" | b"wide") {
                        // may hold what an editor left out, fragments too
                        self.walk.as_mut()?.at = end;
                    } else if head[..8] == [0; 8] {
                        // padding, or a stretch that was never written
                        self.walk.as_mut()?.scan(None, &self.tables);
                    } else if kind[0] == b' '
                        || !kind.iter().all(|byte| matches!(byte, b' '..=b'~' | 0xA9))
                    {
                        let none = BoxError::Malformed("no box type where a box should start");
                        self.walk.as_mut()?.scan(Some(Mp4Error::Box(none)), &self.tables);
                    } else {
                        // `styp`, `sidx`, `emsg`, `prft` and unknown boxes are stepped over (4.2).
                        self.walk.as_mut()?.step = Step::Skip { start: at, end };
                    }
                }
                Step::Gather { moov, start, end } => {
                    // Gather and release the chunks so a large `moof` does not pin the source's
                    // pool.
                    self.drop_before(at);
                    let have = (self.stream_base + self.buffered).min(end);
                    let Self { walk, chunks, stream_base, .. } = self;
                    let walk = walk.as_mut()?;
                    let mut base = *stream_base;
                    for chunk in chunks.iter() {
                        let clen = chunk.len() as u64;
                        if walk.at < base + clen && walk.at < have {
                            let lo = (walk.at - base) as usize;
                            let take = ((have - walk.at) as usize).min(chunk.len() - lo);
                            walk.head.extend_from_slice(&chunk.data()[lo..lo + take]);
                            walk.at += take as u64;
                        }
                        base += clen;
                    }
                    let whole = walk.at == end;
                    if whole {
                        walk.step = Step::Box;
                        walk.moof = (!moov).then_some(Moof { at: start, read: 0, next: 0 });
                    }
                    self.drop_before(have);
                    if !whole {
                        self.gather_kept();
                        return None;
                    }
                    let kept = self.walk.as_mut()?.kept.take();
                    if moov {
                        self.floor = SHUT;
                        self.reinit();
                    } else if let Some(kept) = kept
                        && !self.enter_fragment(Some(kept.at), kept.mdat, end)
                    {
                        self.floor = SHUT;
                    }
                }
            }
        }
    }

    fn let_go(&mut self) {
        self.floor = SHUT;
        if let Some(walk) = self.walk.as_mut() {
            walk.kept = None;
        }
    }

    /// Copies what is kept of the window out of the source's pool.
    fn gather_kept(&mut self) {
        if self.floor != SHUT {
            self.gather_from(self.floor);
        }
    }

    /// Whether the heads of a `moof` and of the `mfhd` it starts with (8.8.5) lie from byte `at` on
    /// and before `until`, and where, else the first byte one may start at still.
    fn scan(&self, at: u64, until: u64) -> (bool, u64) {
        const HEADS: usize = 16;
        let mut at = at.max(self.stream_base);
        let end = (self.stream_base + self.buffered).min(until);
        let mut bytes = [0u8; 4096];
        while end.saturating_sub(at) >= HEADS as u64 {
            let held = (end - at).min(bytes.len() as u64) as usize;
            if !self.peek(at, &mut bytes[..held]) {
                break;
            }
            let is_moof = |head: &[u8]| {
                let size = u64::from(u32::from_be_bytes([head[0], head[1], head[2], head[3]]));
                head[4..8] == boxes::boxtype::MOOF
                    && head[12..16] == *b"mfhd"
                    && (HEADS as u64..=MAX_FRAGMENT_HEAD).contains(&size)
            };
            // most stretches hold none, told without a branch an octet
            let near = |any, (first, last): (&u8, &u8)| any | (*first == b'm') & (*last == b'f');
            if bytes[..held].iter().zip(&bytes[3..held]).fold(false, near)
                && let Some(place) = bytes[..held].windows(HEADS).position(is_moof)
            {
                return (true, at + place as u64);
            }
            at += (held + 1 - HEADS) as u64;
        }
        (false, at)
    }

    /// Enters the `mdat` whose box is at `at`. The samples of the `moof` before it are out next,
    /// else those of the tables, else it is kept for the `moof` behind it.
    fn enter_mdat(&mut self, at: u64, mdat: (u64, u64)) {
        let (body, end) = mdat;
        let Some(walk) = self.walk.as_mut() else { return };
        if let Some(moof) = walk.moof.as_mut() {
            // an `mdat` that ends ahead of the first row still to come holds none of them
            if moof.read > 0 && moof.read < MAX_MDATS && end <= moof.next {
                moof.read += 1;
                (walk.at, walk.step) = (end, Step::Box);
                return;
            }
            if self.enter_fragment(None, mdat, end) {
                return;
            }
        }
        let Some(walk) = self.walk.as_mut() else { return };
        self.cursor.seek_byte(&self.tables.stbl, body);
        if self.cursor.peek().is_some_and(|(_, sample)| sample.offset() < end) {
            return self.enter_tables(body, end);
        }
        // with those kept before it, the `moof` may lie behind more than one
        let first = walk.kept.take().map(|kept| Kept { mdat: (kept.mdat.0, end), ..kept });
        let mut held = first.into_iter().chain([Kept { at, mdat }]);
        walk.kept = held.find(|kept| end - kept.at <= KEPT_MAX);
        (walk.at, self.floor) = (end, walk.kept.as_ref().map_or(SHUT, |kept| kept.mdat.0));
    }

    /// The samples of the `moof` in hand that lie in `mdat` are out next, the walk goes on at `end`
    /// behind them. `kept` is the first byte of an `mdat` that lies before the `moof`. False where
    /// the `moof` is one whose data lies ahead of it and was not kept, the `mdat` is the next
    /// one's.
    fn enter_fragment(&mut self, kept: Option<u64>, mdat: (u64, u64), end: u64) -> bool {
        let Self { walk, tables, floor, .. } = self;
        let (Some(walk), Some(tables_frag)) = (walk.as_mut(), tables.frag.as_ref()) else {
            return false;
        };
        let Some(mut moof) = walk.moof.take() else { return false };
        // where a restart reads the fragment from, or where a list names it
        let listed = |at: u64| tables_frag.rows.iter().any(|rows| rows.lists(at));
        let at = kept.filter(|_| !listed(moof.at)).unwrap_or(moof.at);
        walk.run.clear();
        walk.next = 0;
        let movie = frag::Movie { tracks: &tables.tracks, trex: &tables_frag.trex };
        let place = frag::Place { moof: moof.at, mdat, on: moof.read > 0, from: walk.from };
        // each `mdat` of a `moof` is read from the times it came with
        match moof.read {
            0 => walk.before.clone_from(&walk.next_dts),
            _ => walk.next_dts.clone_from(&walk.before),
        }
        let mut read = frag::expand(&walk.head, &movie, place, &mut walk.next_dts, &mut walk.run);
        let missed = walk.run.is_empty() && read.ahead && !read.later && moof.read == 0;
        let held = !walk.run.is_empty() && kept.is_some_and(|kept| kept != at);
        if held || (missed && listed(moof.at)) {
            walk.found.ahead();
        }
        if missed {
            // a restart may lie at it, those behind go on from its times
            if !read.independent && walk.unknown.contains(&true) {
                walk.times_passed(moof.at, tables, &tables_frag.rows, place);
            }
            read.broken.take().into_iter().for_each(|error| _ = walk.error.get_or_insert(error));
            walk.keep_unknown();
            return false;
        }
        walk.step = Step::Mdat { data: end, end };
        if !read.independent && walk.decode_times(at, tables, &tables_frag.rows) {
            walk.run.clear();
            walk.next_dts.clone_from(&walk.before);
            read = frag::expand(&walk.head, &movie, place, &mut walk.next_dts, &mut walk.run);
        }
        let none = walk.run.is_empty();
        if read.later {
            moof.next = if read.broken.is_none() { read.next } else { 0 };
            // none of it before the `moof` says nothing of the `mdat` behind
            moof.read += u32::from(kept.is_none() || !none);
            match moof.read > MAX_MDATS {
                true => read.broken = read.broken.or(Some(OUTSIDE)),
                false => walk.moof = Some(moof),
            }
            // it is read as new again, else the clocks stand behind the runs still to come
            if moof.read == 0 {
                walk.next_dts.clone_from(&walk.before);
            }
        }
        if read.broken.is_some()
            && !(none && kept.is_some() && read.later)
            && let Some(e) = read.broken.take()
        {
            walk.error.get_or_insert(e);
        }
        if none && read.later {
            return true;
        }
        if !read.independent && !none {
            walk.found.bare();
        }
        if !none && kept.is_none() && tables.fragments().first().is_some_and(|row| row.offset == at)
        {
            walk.found.behind();
        }
        let timed = walk.timed(at, read.independent, tables);
        let lead = tables.lead();
        if let Some(lead) = lead {
            walk.skew(tables, lead);
            walk.judge(at, tables, (lead, tables_frag.points()));
        }
        if walk.reach != Reach::Off {
            let key = walk
                .run
                .iter()
                .map(|(sample, _)| sample)
                .find(|sample| Some(sample.track()) == lead && sample.sync());
            let key_ns = key
                .and_then(|sample| Some(tables.tracks.get(sample.track())?.stamp_ns(sample.pts())));
            // a restart there has to know the decode times the fragment leaves out
            let timed = timed || key_ns.is_none() || walk.clocked(at);
            if !timed {
                walk.reach = Reach::Behind;
            } else {
                walk.reached(at, key_ns, &tables_frag.fragments);
            }
        }
        if let (Some(stream), Some(first)) = (walk.anchor, read.first) {
            let (first, stream) = (
                i64::try_from(first).unwrap_or(i64::MAX),
                i64::try_from(stream).unwrap_or(i64::MAX),
            );
            let late = late_ns(&tables.tracks);
            (walk.shift, walk.anchor) = (first.saturating_sub(stream).saturating_add(late), None);
        }
        if kept.is_none() {
            let ends = walk.run.iter().map(|(sample, _)| sample.offset() + sample.size() as u64);
            walk.step = Step::Mdat { data: ends.max().unwrap_or(mdat.0), end };
        }
        walk.cover(&tables.tracks);
        walk.gate(&tables.rules);
        let octets = mdat.1 - mdat.0;
        let turned = octets <= KEPT_MAX && walk.is_turned();
        *floor = if turned { mdat.0 } else { SHUT };
        walk.arrange(octets, turned.then_some(tables.tracks.as_slice()));
        true
    }

    /// Enters an `mdat` no `moof` names, the samples the tables hold in it out next. Each
    /// track's gate lets them through as [`Walk::gate`] lets a run through. A walk of them
    /// finds where each gate opens.
    fn enter_tables(&mut self, body: u64, end: u64) {
        self.let_go();
        let Self { walk, tables, cursor, gates, .. } = self;
        let Some(walk) = walk.as_mut() else { return };
        walk.step = Step::Tables { end };
        cursor.seek_byte(&tables.stbl, body);
        if walk.gates.iter().all(|gate| *gate == Gate::Open) {
            gates.fill(0);
            return;
        }
        let (mut first, mut best) = ([SHUT; MAX_TRACKS], [SHUT; MAX_TRACKS]);
        let mut last = [None; MAX_TRACKS];
        let shift = i128::from(walk.shift);
        while let Some((id, sample)) = cursor.peek().filter(|(_, sample)| sample.offset() < end) {
            cursor.advance(&tables.stbl);
            let (track, offset) = (sample.track(), sample.offset());
            let (Some(gate), Some(rule)) = (walk.gates.get(track), tables.rules.get(track)) else {
                continue;
            };
            if offset.saturating_add(u64::from(sample.size())) > end {
                continue;
            }
            let lands = sample.sync() || rule.kind != TrackKind::Video;
            match *gate {
                Gate::NextSync if lands => first[track] = first[track].min(offset),
                Gate::Past { rest } if rest.takes(offset) => {
                    first[track] = first[track].min(offset)
                }
                Gate::From { bound_ns } => {
                    let early = rule.stamp(sample.pts(), shift) <= bound_ns;
                    let shown = (sample.pts(), id.number());
                    last[track] = last[track].max(Some(shown));
                    if lands {
                        first[track] = first[track].min(offset);
                        best[track] = if early { offset } else { best[track] };
                    }
                }
                _ => {}
            }
        }
        for (track, byte) in gates.iter_mut().enumerate().take(walk.gates.len()) {
            *byte = match walk.gates[track] {
                Gate::Open => 0,
                Gate::Shut => SHUT,
                Gate::From { bound_ns } => {
                    let rule = &tables.rules[track];
                    let past = last[track].is_some_and(|(pts, n)| {
                        let duration = tables.stbl[track].lasts(n).unwrap_or(0);
                        rule.stamp(pts, shift) >= bound_ns
                            || rule.stamp(pts.saturating_add(duration), shift) > bound_ns
                    });
                    let of = |byte: u64| Some(byte).filter(|byte| *byte != SHUT);
                    match walk.passes(track, rule, (of(best[track]), of(first[track])), past, 0) {
                        Pass::From(byte) => byte,
                        Pass::Held(from) => {
                            *byte = from;
                            continue;
                        }
                        Pass::None => SHUT,
                    }
                }
                Gate::NextSync | Gate::Past { .. } => first[track],
            };
            if *byte != SHUT {
                walk.gates[track] = Gate::Open;
            }
        }
        cursor.seek_byte(&tables.stbl, body);
    }

    /// The next sample of the tables a gate lets out of an `mdat` ending at `end`, the walk
    /// left at it.
    fn wanted_within(&mut self, end: u64) -> Option<(SampleId, Sample)> {
        let Self { tables, cursor, gates, .. } = self;
        while let Some((id, sample)) = cursor.peek().filter(|(_, sample)| sample.offset() < end) {
            let inside = sample.offset().saturating_add(u64::from(sample.size())) <= end;
            if inside && sample.offset() >= gates[sample.track()] {
                return Some((id, sample));
            }
            cursor.advance(&tables.stbl);
        }
        None
    }

    // Cold path, once per init segment.
    #[allow(clippy::disallowed_methods)]
    fn reinit(&mut self) {
        let Some(walk) = self.walk.as_mut() else {
            return;
        };
        // The init's own samples are dropped below, so its tables are not folded.
        let movie = resolve_moov(&walk.head, self.tables.quicktime, None);
        walk.head.clear();
        let (mut movie, mut trex) = match movie.map(|m| (m.trex.clone(), m)) {
            Ok((Some(trex), movie)) => (movie, trex),
            Ok((None, _)) => return walk.lose(Mp4Error::InitChanged),
            Err(e) => return walk.scan(Some(e), &self.tables),
        };
        // unfolded, so a track the first `moov` lost to its tables is still among them
        for id in &self.tables.left_out {
            if let Some(at) = movie.tracks.iter().position(|track| track.track_id == *id) {
                movie.tracks.remove(at);
                movie.ends.remove(at);
                trex.remove(at);
            }
        }
        let old = &self.tables.tracks;
        for (old, new) in old.iter().zip(&mut movie.tracks) {
            // the pad stays of the entry the first fragment named
            let of = |other: &(SampleEntry, u32)| other.0.family == old.family();
            if let Some(at) =
                new.others.iter().position(of).filter(|_| new.family() != old.family())
            {
                new.turn_to(at as u16 + 1);
            }
        }
        let same_shape = old.len() == movie.tracks.len()
            && old.iter().zip(&movie.tracks).all(|(a, b)| a.kind() == b.kind());
        if !same_shape {
            return walk.lose(Mp4Error::InitChanged);
        }
        let same = old.iter().zip(&movie.tracks).all(|(a, b)| {
            a.track_id == b.track_id
                && a.timescale == b.timescale
                && (a.media_time, a.lead) == (b.media_time, b.lead)
                && a.entry.kind == b.entry.kind
                && a.entry.config_record == b.entry.config_record
                && a.entry.codec_head == b.entry.codec_head
                && (a.width, a.height) == (b.width, b.height)
                && (a.entry.sample_rate, a.entry.channels)
                    == (b.entry.sample_rate, b.entry.channels)
        });
        let same = same && self.tables.frag.as_ref().is_some_and(|frag| frag.trex == trex);
        if same {
            return;
        }
        walk.ends.clone_from(&movie.ends);
        walk.next_dts.clone_from(&walk.ends);
        walk.covered = [Covered::NONE; MAX_TRACKS];
        if walk.marked {
            let later = late_ns(&movie.tracks).saturating_sub(late_ns(old));
            walk.shift = walk.shift.saturating_add(later);
        }
        walk.epoch = walk.epoch.wrapping_add(1);
        walk.unhold();
        walk.walked.clear();
        (walk.published, walk.reach) = (0, Reach::Off);
        let rules = rules_of(&movie.tracks);
        // what lies before is of the first `moov`, see [`Self::reopen`]
        let start = match walk.marked {
            true => self.tables.frag.as_ref().map_or(0, |frag| frag.start),
            false => 0,
        };
        let duration_ns = movie.duration_ns;
        let frag = FragTables {
            trex,
            fragments: Vec::new(),
            points: None,
            led: Vec::new(),
            rows: Vec::new(),
            anchors: Vec::new(),
            ends: movie.ends,
            known: Found::default(),
            start,
            duration_ns,
            whole: true,
        };
        let stbl: Vec<TrackTable> = movie.tracks.iter().map(|_| TrackTable::default()).collect();
        self.cursor = Cursor::new(&stbl);
        let tables = Arc::new(Tables {
            tracks: movie.tracks,
            stbl,
            count: 0,
            rules,
            frag: Some(frag),
            skipped: movie.skipped,
            broken: movie.broken,
            unread: movie.unread,
            quicktime: self.tables.quicktime,
            left_out: self.tables.left_out.clone(),
        });
        let before = std::mem::replace(&mut self.tables, tables);
        if self.walk.as_ref().is_some_and(|walk| !walk.marked) {
            self.opened.get_or_insert(before);
        }
    }

    /// The tables the file started with again, a restart reads it from its first byte.
    fn reopen(&mut self) {
        let Some(tables) = self.opened.take() else { return };
        self.cursor = Cursor::new(&tables.stbl);
        self.tables = tables;
        let (Some(walk), Some(frag)) = (self.walk.as_mut(), self.tables.frag.as_ref()) else {
            return;
        };
        walk.ends.clone_from(&frag.ends);
        walk.epoch = walk.epoch.wrapping_add(1);
    }

    /// Media ticks to non-negative ns via i128. A negative time clamps to 0, a zero timescale
    /// passes the ticks through.
    pub fn ticks_to_ns(&self, track_index: usize, ticks: i64) -> u64 {
        let ts = self.tables.tracks.get(track_index).map(|t| t.timescale).unwrap_or(0);
        ticks_to_ns(ticks, ts)
    }
}

pub struct ResolvedSample {
    pub track_index: usize,
    pub pts: i64,
    pub dts: i64,
    pub sync: bool,
    pub hidden: bool,
    /// The ticks the sample lasts. A text sample's up to its track's next, an audio sample's
    /// the ticks its frame decodes to, the last of a track included. None for any other.
    pub span: Option<i64>,
    /// The place of its sample entry among those of its track, [`Track::entry_at`].
    pub entry: u16,
    pub payload: SamplePayload,
}

pub enum SamplePayload {
    Slice(Memory),
    Copied(Vec<u8>),
}

impl ResolvedSample {
    /// With its bytes copied out of the window.
    // Per picture held back behind a seek.
    #[allow(clippy::disallowed_methods)]
    fn owned(self) -> ResolvedSample {
        let payload = match self.payload {
            SamplePayload::Slice(mem) => SamplePayload::Copied(mem.data().to_vec()),
            copied => copied,
        };
        ResolvedSample { payload, ..self }
    }
}

impl SamplePayload {
    pub fn data(&self) -> &[u8] {
        match self {
            SamplePayload::Slice(m) => m.data(),
            SamplePayload::Copied(v) => v,
        }
    }
}

/// Media ticks to non-negative ns via i128. Timescale 0 passes through.
pub(crate) fn ticks_to_ns(ticks: i64, timescale: u32) -> u64 {
    if timescale == 0 {
        return ticks.max(0) as u64;
    }
    let ns = (ticks as i128 * 1_000_000_000i128) / timescale as i128;
    ns.clamp(0, u64::MAX as i128) as u64
}

/// The first child of `kind` of a box that may be missing, none behind one malformed.
fn optional(body: &[u8], kind: boxes::FourCc) -> Option<BoxHeader> {
    boxes::find_child(body, kind).ok().flatten()
}

/// Whether what lies behind the last box of `body` that holds together names a box of `kind`.
fn hides(body: &[u8], kind: boxes::FourCc) -> bool {
    let mut at = 0usize;
    while let Ok(whole) = boxes::read_box_header(body, at) {
        at = whole.end;
    }
    body.get(at..).unwrap_or_default().windows(4).any(|name| name == kind)
}

/// Whether a file is of QuickTime's own brand, Sony's `mqt ` of it, or older than brands.
fn is_quicktime(head: &[u8]) -> bool {
    head.get(4..8) != Some(b"ftyp") || matches!(head.get(8..12), Some(b"qt  " | b"mqt "))
}

/// The `moov`, of one the head cuts short what it holds.
fn find_moov(head: &[u8]) -> Result<Option<BoxHeader>, BoxError> {
    let mut at = 0usize;
    while at + 8 <= head.len() {
        let (h, cut) = boxes::read_cut_header(head, at)?;
        if h.kind == boxes::boxtype::MOOV {
            return Ok(Some(h));
        }
        if cut {
            return Err(BoxError::Truncated("box runs past the buffer"));
        }
        at = h.end;
    }
    Ok(None)
}

struct Movie {
    tracks: Vec<Track>,
    stbl: Vec<TrackTable>,
    count: usize,
    trex: Option<Vec<Trex>>,
    /// See [`FragTables::ends`].
    ends: Vec<u64>,
    duration_ns: u64,
    /// See [`Tables::left_out`].
    left_out: Vec<u32>,
    skipped: u32,
    broken: Option<Mp4Error>,
    unread: bool,
}

/// The tracks of a `moov` that resolve, each with its sample tables as the boxes hold them.
struct Traks<'a> {
    tracks: Vec<Track>,
    stbls: Vec<Option<Stbl<'a>>>,
    skipped: u32,
    broken: Option<Mp4Error>,
    /// `trak` boxes past [`MAX_TRAKS`] were not looked at.
    unread: bool,
    /// A fragmented movie carries `mvex` in `moov` (8.8.1).
    mvex: Option<BoxHeader>,
    movie_scale: u32,
}

// Cold path, once per movie and per init segment.
#[allow(clippy::disallowed_methods)]
fn resolve_traks(
    moov_body: &[u8],
    quicktime: bool,
    collect_stats: bool,
) -> Result<Traks<'_>, Mp4Error> {
    let mvex = optional(moov_body, boxes::boxtype::MVEX);
    // the first of a track counts as many as there are traks looked at
    let mut defaults: Vec<(u32, u32)> = Vec::new();
    if let Some(mvex) = mvex {
        let mvex_body = mvex.body(moov_body);
        // a box cut short is said where the defaults are read
        let _ = boxes::for_each_child(mvex_body, |child| {
            if child.kind == boxes::boxtype::TREX && defaults.len() < MAX_TRAKS {
                let trex = frag::parse_trex(child.body(mvex_body))?;
                defaults.push((trex.track_id, trex.entry));
            }
            Ok(())
        });
    }
    let defaults = mvex.map(|_| defaults.as_slice());
    let movie = match optional(moov_body, boxes::boxtype::MVHD) {
        Some(mvhd) => boxes::parse_mvhd(mvhd.body(moov_body))?,
        None => boxes::Mvhd::default(),
    };
    let movie_scale = movie.timescale;

    let mut tracks = Vec::new();
    let mut stbls = Vec::new();
    let (mut skipped, mut seen, mut unread) = (0u32, 0usize, false);
    // A trak that does not resolve is skipped like one with no tables, its error said when no
    // track is left.
    let mut first_error = None;
    let (mut at, mut cut) = (0usize, false);
    while at + 8 <= moov_body.len() {
        let trak = match boxes::read_cut_header(moov_body, at) {
            // the last, it holds what came of it
            Ok((trak, past)) => {
                cut |= past;
                trak
            }
            Err(e) if tracks.is_empty() => return Err(e.into()),
            // the tracks ahead of what is malformed play
            Err(e) => {
                first_error = first_error.or(Some(e.into()));
                break;
            }
        };
        at = trak.end;
        if trak.kind != boxes::boxtype::TRAK {
            continue;
        }
        if seen == MAX_TRAKS {
            unread = true;
            break;
        }
        seen += 1;
        trak_seen();
        let trak_body = trak.body(moov_body);
        let resolved =
            resolve_track(trak_body, tracks.len(), defaults, quicktime, movie, collect_stats);
        let (track, stbl) = match resolved {
            // the stream name and every lookup by id take the first track of an id
            Ok(Some((track, _))) if tracks.iter().any(|t: &Track| t.track_id == track.track_id) => {
                skipped += 1;
                continue;
            }
            Ok(Some(resolved)) => resolved,
            Ok(None) => {
                skipped += 1;
                continue;
            }
            Err(e) => {
                (skipped, first_error) = (skipped + 1, first_error.or(Some(e)));
                continue;
            }
        };
        if tracks.len() == MAX_TRACKS {
            return Err(Mp4Error::TooManyTracks { limit: MAX_TRACKS });
        }
        tracks.push(track);
        stbls.push(stbl);
    }

    if tracks.is_empty() && unread {
        return Err(Mp4Error::TooManyTracks { limit: MAX_TRAKS });
    }
    if tracks.is_empty() {
        // QTFF's own, it names files that hold the movie
        if optional(moov_body, boxes::fourcc(b"rmra")).is_some() {
            return Err(Mp4Error::Unsupported("a reference movie"));
        }
        return Err(first_error.unwrap_or(match cut {
            true => BoxError::Truncated("box runs past the buffer").into(),
            false => Mp4Error::Missing("no resolvable track in moov"),
        }));
    }
    Ok(Traks { tracks, stbls, skipped, broken: first_error, unread, mvex, movie_scale })
}

/// The samples of a head as the flat index held them, see [`crate::mp4::flat`].
#[cfg(test)]
pub(crate) fn flat_of(head: &[u8], limits: Limits) -> Result<Vec<Sample>, Mp4Error> {
    let moov = find_moov(head)?.ok_or(Mp4Error::Missing("moov"))?;
    let traks = resolve_traks(moov.body(head), false, true)?;
    Ok(crate::mp4::flat::fold(&traks.stbls, limits)?.0)
}

/// What [`fold_tables`] makes of each track's tables.
#[derive(Default)]
pub(crate) struct Folded {
    /// What the samples left of the file, see [`Room`].
    pub(crate) room: Room,
    /// Empty ones for a track without or a `broken` one.
    pub(crate) stbl: Vec<TrackTable>,
    /// The samples they hold.
    pub(crate) count: usize,
    /// The tracks whose edit list presents no sample.
    pub(crate) unpresented: Vec<usize>,
    /// The tracks whose tables do not hold together, in the order folded.
    pub(crate) broken: Vec<(usize, Mp4Error)>,
}

/// Each track's tables of `stbls` held to `limits`.
// Cold path, once per movie.
#[allow(clippy::disallowed_methods)]
pub(crate) fn fold_tables(stbls: &[Option<Stbl<'_>>], limits: Limits) -> Result<Folded, Mp4Error> {
    let limit = limits.samples.min(MAX_SAMPLES);
    let mut stbl: Vec<TrackTable> = stbls.iter().map(|_| TrackTable::default()).collect();
    let (mut unpresented, mut broken, mut stated) = (Vec::new(), Vec::new(), 0usize);
    let mut room = Room::of(limits.file_len);
    // The track of the fewest samples first, the order the room is charged in.
    let count_of = |stbl: &Option<Stbl<'_>>| stbl.as_ref().map_or(0, |s| s.count);
    let mut order: Vec<(usize, usize)> = stbls.iter().map(count_of).zip(0..).collect();
    order.sort_unstable();
    for (_, track_index) in order {
        let Some(s) = &stbls[track_index] else { continue };
        let (after, mut left) = (stated.saturating_add(s.count), room);
        let folded = match after <= limit {
            true => TrackTable::fold(track_index as u16, s, &mut left),
            false => Err(Mp4Error::TooManySamples { limit }),
        };
        match folded {
            Ok((table, presented)) => {
                // a track that breaks leaves the budget to the others
                (stbl[track_index], room, stated) = (table, left, after);
                unpresented.extend((!presented).then_some(track_index));
            }
            Err(e) => broken.push((track_index, e)),
        }
    }
    if let Some(count) = crate::mp4::stbl::disjoint(&stbl) {
        return Ok(Folded { room, stbl, count, unpresented, broken });
    }
    stbl.iter_mut().for_each(TrackTable::unshare);
    // Tracks may share octets up to [`MAX_SHARE`], held at each place of the walk, as a reader of a
    // file of no known length puts the samples out before it knows what the rest holds. The track
    // past it is left out.
    let (mut covered, mut lain, mut stated) = (0u64, 0u64, 0u64);
    let mut counts = vec![Some(0usize); stbl.len()];
    let mut walk = Cursor::new(&stbl);
    while let Some((_, s)) = walk.peek() {
        walk.advance(&stbl);
        let Some(count) = &mut counts[s.track()] else { continue };
        let (size, end) = (u64::from(s.size()), s.offset().saturating_add(u64::from(s.size())));
        let fresh = end.saturating_sub(covered.max(s.offset()));
        if stated.saturating_add(size) > (lain + fresh).saturating_mul(MAX_SHARE) {
            counts[s.track()] = None;
            continue;
        }
        (covered, lain, stated) = (covered.max(end), lain + fresh, stated + size);
        *count += 1;
    }
    for (track_index, _) in counts.iter().enumerate().filter(|(_, count)| count.is_none()) {
        stbl[track_index] = TrackTable::default();
        broken.push((track_index, Mp4Error::Inconsistent("samples overlap in the file")));
    }
    let count = counts.iter().flatten().sum();
    Ok(Folded { room, stbl, count, unpresented, broken })
}

/// See [`Track::decode_timed`]. Where the SPS states no depth the order is taken for that of the
/// times, and an edit that hides pictures hides them by the times they decode at.
// Cold path, once per track.
#[allow(clippy::disallowed_methods)]
fn decode_timed(track: &Track, stbl: &Stbl<'_>) -> bool {
    let later = stbl.ctts.is_some_and(|rows| rows.get(4..8).is_some_and(|count| count != [0; 4]));
    let edits = stbl.edits.iter().flat_map(|list| list.edits.iter().chain(&list.again));
    if later || track.family() != "h264/annexb" || !track.others.is_empty() {
        return false;
    }
    let head = track.codec_head();
    let states = |nal: &h264parse::Nal| {
        let sps =
            (nal.unit_type == h264parse::NAL_SPS).then(|| h264parse::parse_sps(nal.raw(head)));
        sps.flatten().is_some_and(|sps| sps.max_num_reorder_frames > Some(0))
    };
    edits.into_iter().all(|edit| edit.media == 0) && h264parse::split_nals(head).iter().any(states)
}

/// `None` resolves the tracks and leaves the sample tables unfolded.
// Cold path, once per movie and per init segment.
#[allow(clippy::disallowed_methods)]
fn resolve_moov(
    moov_body: &[u8],
    quicktime: bool,
    limits: Option<Limits>,
) -> Result<Movie, Mp4Error> {
    let moov_body = &*cmov::movie(moov_body)?;
    let Traks { mut tracks, mut stbls, mut skipped, mut broken, unread, mvex, movie_scale } =
        resolve_traks(moov_body, quicktime, limits.is_some())?;
    let text = |track: &Track| &track.entry.kind == b"text";
    if tracks.iter().any(|track| track.unnamed == Some(Unnamed::Picture) || text(track)) {
        for id in crate::mp4::chapters::chapter_ids(moov_body) {
            for track in tracks.iter_mut().filter(|track| track.track_id == id) {
                track.unnamed = None;
                // the titles of chapters are no captions
                let entries = track.others.iter_mut().map(|other| &mut other.0);
                for entry in
                    entries.chain([&mut track.entry]).filter(|entry| &entry.kind == b"text")
                {
                    entry.family = "bytes";
                }
            }
        }
    }
    if let Some((priming, samples)) = crate::mp4::ilst::itunsmpb(moov_body) {
        gapless_end(&mut tracks, priming, samples);
    }

    let (mut stbl, mut count) =
        (tracks.iter().map(|_| TrackTable::default()).collect::<Vec<_>>(), 0);
    let mut left_out = Vec::new();
    // whether each track's edits that go back are followed, a fragmented movie is read in order
    let mut again = vec![Went::Not; tracks.len()];
    if let Some(limits) = limits {
        let folded = fold_tables(&stbls, limits)?;
        (stbl, count) = (folded.stbl, folded.count);
        for track_index in folded.unpresented {
            tracks[track_index].unshown(stbl[track_index].ends());
        }
        for (track, table) in tracks.iter_mut().zip(&stbl) {
            track.cut_delay = table.cut_delay().unwrap_or(track.cut_delay);
        }
        for (track, stbl) in tracks.iter_mut().zip(&stbls).filter(|_| mvex.is_none()) {
            track.decode_timed = stbl.as_ref().is_some_and(|stbl| decode_timed(track, stbl));
        }
        // such a track is left out like one that does not resolve
        let mut lost = folded.broken;
        if lost.len() == tracks.len() && !lost.is_empty() {
            return Err(lost.swap_remove(0).1);
        }
        lost.sort_unstable_by_key(|(track_index, _)| *track_index);
        skipped += lost.len() as u32;
        for (track_index, _) in lost.iter().rev() {
            left_out.push(tracks.remove(*track_index).track_id);
            stbl.remove(*track_index);
            stbls.remove(*track_index);
        }
        broken = broken.or(lost.into_iter().next().map(|(_, e)| e));
        if mvex.is_none() {
            show_again(&mut stbl, &stbls, folded.room, (&tracks, movie_scale), &mut again);
        }
    } else {
        let fragmented = mvex.is_some();
        // no table is folded to say how far, which is all the way in most files
        if !fragmented {
            again.fill(Went::All);
        }
        for (track, stbl) in tracks.iter_mut().zip(&stbls) {
            track.cut_delay = match stbl.as_ref().map(crate::mp4::stbl::split_delay_of) {
                Some(Ok(crate::mp4::stbl::EditCut::Delay(delay))) => delay,
                Some(Ok(crate::mp4::stbl::EditCut::Unshown { ends })) => {
                    track.unshown(ends);
                    track.cut_delay
                }
                Some(Err(crate::mp4::stbl::Unstated)) if !fragmented => 0,
                _ => track.cut_delay,
            };
        }
    }

    for (track, went) in tracks.iter_mut().zip(again).filter(|(track, _)| track.goes_back) {
        // every sample of a fragmented movie is played
        let end = match went {
            Went::All => continue,
            Went::Until(at) if track.kind() == TrackKind::Audio => {
                ticks_to_ns(at.min(i64::MAX as u64) as i64, movie_scale)
            }
            Went::Until(_) | Went::Not => 0,
        };
        (track.edit_refused, track.audio_end_ns) = (Some(EditRefusal::Backwards), end);
    }
    for (track, table) in tracks.iter_mut().zip(&stbl) {
        track.goes_back = table.last_leg() > 0;
    }

    let Some(mvex) = mvex else {
        return Ok(Movie {
            tracks,
            stbl,
            count,
            trex: None,
            ends: Vec::new(),
            duration_ns: 0,
            left_out,
            skipped,
            broken,
            unread,
        });
    };
    let mvex_body = mvex.body(moov_body);
    let mut trex: Vec<Trex> =
        tracks.iter().map(|t| Trex { track_id: t.track_id, ..Trex::default() }).collect();
    let mut fragment_duration = 0u64;
    boxes::for_each_child(mvex_body, |child| {
        let body = child.body(mvex_body);
        if child.kind == boxes::boxtype::TREX {
            let parsed = frag::parse_trex(body)?;
            if let Some(slot) = trex.iter_mut().find(|slot| slot.track_id == parsed.track_id) {
                *slot = parsed;
            }
        } else if child.kind == boxes::boxtype::MEHD {
            fragment_duration = frag::parse_mehd(body)?;
        }
        Ok(())
    })?;
    let duration_ns = match movie_scale {
        0 => 0,
        scale => ticks_to_ns(fragment_duration.min(i64::MAX as u64) as i64, scale),
    };
    for track in tracks.iter_mut().filter(|track| track.duration_ns == 0) {
        track.duration_ns = duration_ns;
    }
    let ends = |stbl: &Option<Stbl<'_>>| {
        let stbl = stbl.as_ref()?;
        // the frames of a grouped track, which `count` has in groups
        let count = declared_count(stbl.sizes, stbl.stz2).ok()?;
        Some(crate::mp4::stbl::decoded_ticks(stbl.stts, count))
    };
    let ends = stbls.iter().map(|stbl| ends(stbl).unwrap_or(0)).collect();
    let trex = Some(trex);
    Ok(Movie { tracks, stbl, count, trex, ends, duration_ns, left_out, skipped, broken, unread })
}

/// How far a track's edits that go back in media time are followed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Went {
    All,
    /// To a movie tick.
    Until(u64),
    Not,
}

/// Follows the edits that go back in media time out of the `room` left, in the order the movie
/// shows them. Where that does not reach they end at one time in every track, or the pictures go
/// on without their sound. What a track shows ahead of its first step back is not cut.
// Cold path, once per movie.
#[allow(clippy::disallowed_methods)]
fn show_again(
    tables: &mut [TrackTable],
    stbls: &[Option<Stbl<'_>>],
    mut room: Room,
    (tracks, movie_scale): (&[Track], u32),
    went: &mut [Went],
) {
    let lists =
        stbls.iter().map(|stbl| stbl.as_ref().and_then(|s| Some((s.kind, s.edits.as_ref()?))));
    let again = tables.iter().zip(lists);
    let mut again: Vec<Option<Again<'_>>> = again
        .map(|(table, list)| list.and_then(|(kind, list)| table.again(kind, list, &room)))
        .collect();
    let next = |(track, again): (usize, &Option<Again<'_>>)| {
        again.as_ref().and_then(Again::next_at).map(|at| Reverse((at, track)))
    };
    let mut order: BinaryHeap<_> = again.iter().enumerate().filter_map(next).collect();
    let mut end = u64::MAX;
    while let Some(Reverse((at, track))) = order.pop() {
        let Some(one) = &mut again[track] else { continue };
        match tables[track].follow_run(one, &mut room) {
            Ok(()) => order.extend(one.next_at().map(|at| Reverse((at, track)))),
            Err(Ends::Shared) => {}
            Err(Ends::Spent) => {
                end = at;
                break;
            }
        }
    }
    for (track, one) in again.into_iter().enumerate() {
        let Some(one) = one else { continue };
        let scales = (tracks[track].timescale, movie_scale);
        went[track] = tables[track].play_again(one, end, scales).map_or(Went::All, Went::Until);
    }
}

// Cold path, once per movie.
#[allow(clippy::disallowed_methods)]
fn rules_of(tracks: &[Track]) -> Vec<Rule> {
    tracks
        .iter()
        .map(|track| Rule {
            kind: track.kind(),
            text: track.is_text(),
            timescale: track.timescale,
            delay_ticks: if primes(track.family()) { track.delay_ticks() } else { 0 },
            pre_roll_ns: track.pre_roll_ns(),
            rap: rap_of(&track.entry),
        })
        .collect()
}

fn rap_of(entry: &SampleEntry) -> Option<(NalSyntax, u8)> {
    let syntax = match entry.family {
        "h264/annexb" => NalSyntax::Avc,
        "h265/annexb" => NalSyntax::Hevc,
        _ => return None,
    };
    Some((syntax, rap::length_size(syntax, &entry.config_record)))
}

/// How late in ns the empty edits show the video and audio track that is the least so. A segment
/// lands where its source says without it.
fn late_ns(tracks: &[Track]) -> i64 {
    let shown = tracks.iter().filter(|track| track.kind() != TrackKind::Other);
    let late = shown.map(|track| ticks_to_ns(track.lead, track.timescale)).min();
    i64::try_from(late.unwrap_or(0)).unwrap_or(i64::MAX)
}

/// The first video track, else the first audio track.
fn lead_of(tracks: &[Track]) -> Option<usize> {
    let of = |kind| tracks.iter().position(|track| track.kind() == kind);
    of(TrackKind::Video).or(of(TrackKind::Audio))
}

/// The earliest time a `sidx` in `head` states for `track`, the edits applied (8.16.3).
fn indexed_from(head: &[u8], track: &Track) -> Option<i64> {
    let mut at = 0;
    while let Ok(h) = boxes::read_box_header(head, at) {
        at = h.end;
        let sidx = (h.kind == boxes::boxtype::SIDX).then(|| frag::parse_sidx(h.body(head)).ok());
        let own = |sidx: &frag::Sidx| {
            sidx.reference_id == track.track_id && sidx.timescale == track.timescale
        };
        if let Some(sidx) = sidx.flatten().filter(own) {
            return Some(sidx.earliest.min(i64::MAX as u64) as i64);
        }
    }
    None
}

/// The fragments the `sidx` atoms behind the `moov` index, and the end of the last. Those of
/// the lead track where it has one, another's states when that track shows. The atoms go into
/// `pictures` where the lead track is video.
fn index_head(
    head: &[u8],
    mut at: usize,
    tracks: &[Track],
    out: &mut Vec<FragmentRef>,
    (pictures, rows): (&mut Vec<(Sidx, u64)>, &mut [Rows]),
) -> (u64, u64) {
    let (mut end_ns, mut past) = (0u64, 0u64);
    let lead = lead_of(tracks).map(|lead| tracks[lead].track_id);
    let led = lead.filter(|lead| frag::sidx_tracks(head).contains(lead));
    while let Ok(h) = boxes::read_box_header(head, at) {
        if h.kind == boxes::boxtype::MOOF || h.kind == boxes::boxtype::MDAT {
            break;
        }
        if let Some(sidx) =
            (h.kind == boxes::boxtype::SIDX).then(|| frag::parse_sidx(h.body(head)).ok()).flatten()
        {
            let own = tracks.iter().position(|t| t.track_id == sidx.reference_id);
            let track = own.map(|own| &tracks[own]);
            if let Some(own) = own {
                rows[own].of_sidx(&sidx, h.end as u64, tracks[own].timescale);
            }
            if led.is_none_or(|lead| lead == sidx.reference_id) {
                frag::sidx_fragments(&sidx, h.end as u64, track, out);
            }
            // what one lists by other atoms is not listed yet
            if sidx.refs.iter().all(|entry| !entry.index) {
                past = past.max(frag::sidx_past(&sidx, h.end as u64));
            }
            if states_length(tracks, own) {
                end_ns = end_ns.max(frag::sidx_end_ns(&sidx));
            }
            if track.is_some_and(|own| own.kind() == TrackKind::Video && led == Some(own.track_id))
            {
                pictures.push((sidx, h.end as u64));
            }
        }
        at = h.end;
    }
    (end_ns, past)
}

/// A fragmented track's frame delta, its `stts`'s, else the one most rows of the first `moof`
/// behind the `moov` take, else its `trex` default. Where that `moof` lies and what it states.
// Cold path, once per movie.
#[allow(clippy::disallowed_methods)]
fn fragment_rates(
    head: &[u8],
    mut at: usize,
    tracks: &mut [Track],
    trex: &[Trex],
) -> Option<(u64, Vec<Brief>)> {
    let mut deltas = vec![Tally::NEW; tracks.len()];
    let mut first = None;
    while let Ok(h) = boxes::read_box_header(head, at) {
        if h.kind == boxes::boxtype::MDAT {
            break;
        }
        if h.kind == boxes::boxtype::MOOF {
            let mut briefs = vec![Brief::default(); tracks.len()];
            let movie = frag::Movie { tracks, trex };
            let read = frag::summarize(h.body(head), &movie, &mut briefs, &mut deltas);
            for (track, brief) in tracks.iter_mut().zip(&briefs) {
                // no sample of the `moov` is of another
                let (place, own) = (track.place_of(brief.entry), track.frame_ticks != 0);
                let family = track.entry_at(place).family;
                let turns = family != track.family() && track_kind(family) == track.kind();
                if brief.held && !own && turns {
                    track.turn_to(place);
                }
            }
            first = read.is_ok().then_some((at as u64, briefs));
            break;
        }
        at = h.end;
    }
    for ((track, tally), x) in tracks.iter_mut().zip(&deltas).zip(trex) {
        if track.frame_ticks == 0 {
            track.frame_ticks = match tally.most() {
                0 => x.duration,
                most => most,
            };
            track.frame_decodes = frame_decodes(&track.entry, track.timescale, track.frame_ticks);
        }
    }
    first
}

/// `fragments` ascending, one a byte, thinned.
pub(crate) fn in_order(fragments: &mut Vec<FragmentRef>) {
    fragments.sort_unstable();
    fragments.dedup_by_key(|fragment| fragment.offset);
    thin(fragments);
}

/// Every few of `fragments` from the first, at most [`MAX_INDEX_ENTRIES`] left, as the index
/// of a progressive movie strides its keys.
// Cold path, once per open.
#[allow(clippy::disallowed_methods)]
fn thin(fragments: &mut Vec<FragmentRef>) {
    let stride = fragments.len().div_ceil(MAX_INDEX_ENTRIES);
    if stride > 1 {
        let mut seen = 0usize;
        fragments.retain(|_| {
            seen += 1;
            (seen - 1).is_multiple_of(stride)
        });
        fragments.shrink_to_fit();
    }
}

/// Whether the times of the `tfra` rows `rows`, each with its byte, ascend as their fragments are
/// stored, a second for pictures shown out of order. A list that says otherwise is not of its file.
fn in_file_order(rows: &mut [(u64, u64)], timescale: u32) -> bool {
    rows.sort_unstable_by_key(|row| row.1);
    let mut most = 0u64;
    // GStreamer lists the end of a track at byte 0
    rows.iter().filter(|row| row.1 > 0).all(|row| {
        most = most.max(row.0);
        row.0.saturating_add(u64::from(timescale)) >= most
    })
}

fn index_mfra(mfra: &[u8], tracks: &[Track], out: &mut Vec<FragmentRef>, listed: &mut [Rows]) {
    let Ok(h) = boxes::read_box_header(mfra, 0) else {
        return;
    };
    if h.kind != boxes::boxtype::MFRA {
        return;
    }
    let body = h.body(mfra);
    let Some(track) = tracks.get(lead_of(tracks).unwrap_or(0)) else { return };
    let mut ordered = true;
    let _ = boxes::for_each_child(body, |child| {
        if child.kind == boxes::boxtype::TFRA {
            let (id, mut rows) = frag::parse_tfra(child.body(body))?;
            ordered &= id != track.track_id || in_file_order(&mut rows, track.timescale);
        }
        Ok(())
    });
    if !ordered {
        return;
    }
    let _ = boxes::for_each_child(body, |child| {
        if child.kind != boxes::boxtype::TFRA {
            return Ok(());
        }
        let (id, rows) = frag::parse_tfra(child.body(body))?;
        if let Some(own) = tracks.iter().position(|track| track.track_id == id) {
            listed[own].of_tfra(&rows);
        }
        if id == track.track_id {
            out.extend(rows.iter().map(|(time, offset)| {
                let time = (*time).min(i64::MAX as u64) as i64;
                FragmentRef { time_ns: track.stamp_ns(time), offset: *offset }
            }));
        }
        Ok(())
    });
}

/// What [`Walk::passes`] lets through of a run.
enum Pass<T> {
    None,
    From(T),
    /// From there into the track's hold.
    Held(T),
}

impl Walk {
    // Cold path, once per reader of a fragmented movie.
    #[allow(clippy::disallowed_methods)]
    fn new(ends: &[u64]) -> Self {
        let tracks = ends.len();
        Walk {
            step: Step::Box,
            at: 0,
            from: 0,
            head: Vec::new(),
            moof: None,
            kept: None,
            covered: [Covered::NONE; MAX_TRACKS],
            now: vec![(Covered::NONE, false); tracks],
            leasts: vec![i64::MAX; tracks],
            run: Vec::new(),
            next: 0,
            next_dts: ends.to_vec(),
            ends: ends.to_vec(),
            unknown: vec![false; tracks],
            guessed: false,
            landed: None,
            before: vec![0; tracks],
            found: Found::default(),
            gates: vec![Gate::Open; tracks],
            shift: 0,
            anchor: None,
            epoch: 0,
            marked: false,
            error: None,
            walked: Vec::new(),
            published: 0,
            reach: Reach::Off,
            holds: (0..tracks).map(|_| Hold::default()).collect(),
            freed: VecDeque::new(),
        }
    }

    /// Drops what the tracks hold back and what they let out of it.
    fn unhold(&mut self) {
        self.holds.iter_mut().for_each(|hold| *hold = Hold::default());
        self.freed.clear();
    }

    /// Lets out what `track` holds back, it passes from here on.
    fn release(&mut self, track: usize) {
        let hold = std::mem::take(&mut self.holds[track]);
        self.freed.extend(hold.group);
        self.gates[track] = Gate::Open;
    }

    /// How `track`, waiting for the point of a seek, passes a run it has its last key at or before
    /// the point at `best` in, else its first key at `first`. `past` where the run reaches the
    /// point, `start` is the first place of it.
    fn passes<T>(
        &mut self,
        track: usize,
        rule: &Rule,
        (best, first): (Option<T>, Option<T>),
        past: bool,
        start: T,
    ) -> Pass<T> {
        let from = match best {
            Some(best) if past => Some(best),
            Some(best) if rule.kind == TrackKind::Video => {
                self.holds[track].on = true;
                let from = if self.holds[track].group.is_empty() { best } else { start };
                return Pass::Held(from);
            }
            Some(_) => None,
            None if rule.kind == TrackKind::Video
                && (rule.rap.is_some() || !self.holds[track].group.is_empty()) =>
            {
                self.holds[track].on = true;
                return Pass::Held(start);
            }
            None => first,
        };
        match from {
            Some(from) => {
                (self.holds[track], self.gates[track]) = (Hold::default(), Gate::Open);
                Pass::From(from)
            }
            None => Pass::None,
        }
    }

    fn restart(&mut self, at: u64) {
        (self.step, self.at, self.moof, self.next) = (Step::Box, at, None, 0);
        self.from = at;
        (self.kept, self.covered) = (None, [Covered::NONE; MAX_TRACKS]);
        self.head.clear();
        self.run.clear();
        self.next_dts.clone_from(&self.ends);
        self.unknown.fill(false);
        (self.guessed, self.landed) = (false, None);
        self.unhold();
    }

    /// Restarted behind the first fragment, no track's decode time is known.
    fn behind_start(&mut self) {
        self.next_dts.fill(list::UNKNOWN);
        self.unknown.fill(true);
    }

    fn lose(&mut self, error: Mp4Error) {
        self.error.get_or_insert(error);
        self.restart(self.at);
        self.step = Step::Lost;
        if self.reach != Reach::Off {
            self.reach = Reach::Behind;
        }
    }

    /// The next `moof` is looked for from here on, `error` said. Behind one nothing is known of the
    /// decode times, behind octets that say nothing they go on.
    fn scan(&mut self, error: Option<Mp4Error>, tables: &Tables) {
        let damaged = error.is_some();
        if let Some(error) = error {
            self.error.get_or_insert(error);
        }
        self.part(tables);
        let held = std::mem::take(&mut self.holds);
        let freed = std::mem::take(&mut self.freed);
        let clock = (std::mem::take(&mut self.next_dts), std::mem::take(&mut self.unknown));
        let place = (self.guessed, self.landed);
        self.restart(self.at);
        (self.holds, self.freed) = (held, freed);
        ((self.next_dts, self.unknown), (self.guessed, self.landed)) = (clock, place);
        if damaged {
            (self.guessed, self.landed) = (false, None);
            self.behind_start();
        }
        self.step = Step::Scan;
        if self.reach != Reach::Off {
            self.reach = Reach::Behind;
        }
    }

    /// The `moof` in hand is over, said where samples of it never came. Its tracks go on behind
    /// what it states all the same.
    fn part(&mut self, tables: &Tables) {
        let (Some(moof), Some(frag)) = (self.moof.take(), tables.frag.as_ref()) else { return };
        let mut lacks = moof.read > 0;
        if !lacks {
            self.before.clone_from(&self.next_dts);
            let movie = frag::Movie { tracks: &tables.tracks, trex: &frag.trex };
            // every run lies behind an `mdat` of nothing, so none is put out
            let place = frag::Place { moof: moof.at, mdat: (0, 0), on: true, from: 0 };
            lacks =
                frag::expand(&self.head, &movie, place, &mut self.next_dts, &mut self.run).later;
        }
        self.keep_unknown();
        if lacks {
            self.error.get_or_insert(OUTSIDE);
        }
    }

    /// The clocks behind the fragment at `at` in hand, which is passed over, for the tracks whose
    /// times there are not known since a restart but by the walk or a list.
    fn times_passed(&mut self, at: u64, tables: &Tables, rows: &[Rows], place: frag::Place) {
        let Self { head, unknown, before, next_dts, run, found, .. } = self;
        let trex = tables.frag.as_ref().map_or(&[][..], |frag| &frag.trex);
        let movie = frag::Movie { tracks: &tables.tracks, trex };
        // a list tells the time of a sample, so they are read wherever they lie
        let anywhere = frag::Place { mdat: (0, u64::MAX), ..place };
        next_dts.clone_from(before);
        frag::expand(head, &movie, anywhere, next_dts, run);
        let lists = (rows, tables.tracks.as_slice());
        for (track, unknown) in unknown.iter_mut().enumerate().filter(|(_, unknown)| **unknown) {
            if let Some(dts) = list::decode_time(track, at, run, lists, found) {
                (before[track], *unknown) = (dts, false);
            }
        }
        next_dts.clone_from(before);
        run.clear();
        frag::expand(head, &movie, place, next_dts, run);
        run.clear();
    }

    /// A clock not known is not either behind a fragment none of was read.
    fn keep_unknown(&mut self) {
        for track in (0..self.unknown.len()).filter(|track| self.unknown[*track]) {
            self.next_dts[track] = self.before[track];
        }
    }

    /// Whether samples of the fragment in hand are still to come.
    fn inside(&self) -> bool {
        match self.step {
            Step::Mdat { .. } => self.next < self.run.len(),
            step => matches!(step, Step::Gather { .. }),
        }
    }

    /// Hides what the run in hand states again of what its tracks put out before. 8.8.12 does not
    /// say which of two fragments that overlap wins, and the earlier one is out already. It has
    /// to start inside the last one and to go on past it, a source that starts over at an earlier
    /// time plays whole.
    fn cover(&mut self, tracks: &[Track]) {
        let Self { covered, now, run, .. } = self;
        // on the media's own times, an edit puts the pictures ahead of it at one
        let of = |sample: &Sample, rest: &Rest| {
            (sample.dts().saturating_sub(rest.moved), sample.pts().saturating_sub(rest.moved))
        };
        let (mut begun, mut any) = ([0u64; MAX_TRACKS.div_ceil(64)], false);
        for (sample, rest) in run.iter() {
            let (track, (dts, pts)) = (sample.track(), of(sample, rest));
            let (own, begun, bit) =
                (&mut covered[track], &mut begun[track / 64], 1u64 << (track % 64));
            if *begun & bit == 0 {
                *begun |= bit;
                // what went out before, and whether this starts inside it
                let inside = dts < own.until;
                now[track] = (*own, inside);
                any |= inside;
                *own = Covered::NONE;
            }
            own.from = own.from.min(dts);
            own.until = own.until.max(dts.saturating_add(i64::from(rest.ticks.min(1))));
            own.shown = own.shown.max(pts);
        }
        if !any {
            return;
        }
        // a track not in the run keeps what it had, no sample asks for it
        for ((track, (last, again)), own) in tracks.iter().zip(now.iter_mut()).zip(covered) {
            *again = *again
                && (last.from < own.from && last.until < own.until)
                && matches!(track.kind(), TrackKind::Video | TrackKind::Audio);
        }
        for (sample, rest) in run {
            let ((last, again), (dts, pts)) = (now[sample.track()], of(sample, rest));
            // one that leads a key stated twice decodes behind it and was not out
            if again && dts < last.until && pts <= last.shown {
                sample.hide();
            }
        }
    }

    /// Whether the run in hand, in the order of its `moof`, decodes a sample of a track ahead of
    /// one stored before it.
    fn is_turned(&self) -> bool {
        if self.run.is_sorted_by_key(|(sample, _)| sample.offset()) {
            return false;
        }
        let mut last = [0u64; MAX_TRACKS];
        self.run.iter().any(|(sample, _)| {
            let last = &mut last[sample.track()];
            sample.offset() < std::mem::replace(last, sample.offset())
        })
    }

    /// Puts the run of an `mdat` of `octets` in the order it goes out, as stored, or as decoded on
    /// the clocks of `tracks`. Samples may share octets, all of them hold no more than the `mdat`,
    /// what lies past that is left out and said.
    fn arrange(&mut self, octets: u64, tracks: Option<&[Track]>) {
        match tracks {
            // stable, samples of no ticks stay in their order
            Some(tracks) => self.run.sort_by_key(|(sample, _)| {
                ticks_to_ns(sample.dts(), tracks[sample.track()].timescale)
            }),
            // by track where two start together, allocates nothing
            None => self.run.sort_unstable_by_key(|(sample, _)| sample.place),
        }
        let mut left = octets;
        let past = self.run.iter().position(|(sample, _)| {
            let rest = left.checked_sub(u64::from(sample.size()));
            left = rest.unwrap_or(left);
            rest.is_none()
        });
        if let Some(past) = past {
            self.error.get_or_insert(Mp4Error::Inconsistent("samples overlap in the fragment"));
            self.run.truncate(past);
        }
    }

    /// Restarted at byte `at`. From the start with no fragment listed it reads on from the
    /// start, `start` the first byte past the `moov` a fragment may take.
    fn rejoin(&mut self, at: u64, listed: bool, start: u64) {
        if self.reach != Reach::Off {
            let edge = !listed && self.walked.is_empty() && at <= start;
            self.reach = if edge { Reach::Edge } else { Reach::Behind };
        }
    }

    /// Finds the decode times of the tracks the fragment at `at` in hand leaves out and that are
    /// not known since a restart. Whether one was, the samples are read again then.
    fn decode_times(&mut self, at: u64, tables: &Tables, rows: &[Rows]) -> bool {
        if !self.unknown.contains(&true) {
            return false;
        }
        let Self { head, unknown, before, run, found, guessed, landed, .. } = self;
        let mut lacks = [false; MAX_TRACKS];
        frag::untimed(head, &tables.tracks, |track| lacks[track] = unknown[track]);
        let mut any = lacks.contains(&true);
        // when a track of this fragment starts that is known, else where the restart landed
        let mut near = run.iter().map(|(sample, _)| sample).find(|s| !lacks[s.track()]).map(|s| {
            let track = &tables.tracks[s.track()];
            ticks_to_ns(s.dts().saturating_add(track.ahead()), track.timescale)
        });
        for track in 0..unknown.len() {
            // the walk knew it of a track without samples here too
            if unknown[track]
                && !lacks[track]
                && let Some(dts) = found.clock(at, track, tables.tracks.len())
            {
                (before[track], unknown[track], any) = (dts, false, true);
            }
            if !lacks[track] {
                continue;
            }
            let lists = (rows, tables.tracks.as_slice());
            let Some(dts) = list::decode_time(track, at, run, lists, found) else { continue };
            (before[track], lacks[track]) = (dts, false);
            near.get_or_insert(ticks_to_ns(
                dts.min(i64::MAX as u64) as i64,
                tables.tracks[track].timescale,
            ));
        }
        *landed = near.or(*landed);
        for track in (0..unknown.len()).filter(|track| lacks[*track]) {
            let own = run.iter().find(|(sample, _)| sample.track() == track);
            let (scale, lasts) = (tables.tracks[track].timescale, own.map_or(1, |row| row.1.ticks));
            before[track] = list::decode_near(landed.unwrap_or(0), scale, lasts);
            *guessed = true;
        }
        any
    }

    /// The samples of the fragment at `at` are read, its tracks' decode times are known from here
    /// on. Whether a restart there knows them, noted where the fragment is one of `listed` in a
    /// file that leaves some out.
    fn timed(&mut self, at: u64, independent: bool, tables: &Tables) -> bool {
        let listed = tables.fragments();
        if self.unknown.contains(&true) {
            if let (None, Some((sample, _))) = (self.landed, self.run.first()) {
                let track = &tables.tracks[sample.track()];
                let dts = sample.dts().saturating_add(track.ahead());
                self.landed = Some(ticks_to_ns(dts, track.timescale));
            }
            for (sample, _) in &self.run {
                self.unknown[sample.track()] = false;
            }
        }
        let is_listed = |list: &[FragmentRef]| {
            let place = list.partition_point(|fragment| fragment.offset < at);
            list.get(place).is_some_and(|fragment| fragment.offset == at)
        };
        if self.marked || (independent && !self.found.untimed && self.found.sure) {
            return independent;
        }
        if !is_listed(listed) {
            return independent;
        }
        if independent && !self.found.untimed {
            // a segment's first states its times where the others may not
            let anchors = tables.frag.as_ref().map_or(&[][..], |frag| &frag.anchors);
            let tells = listed.first().is_some_and(|first| first.offset < at)
                && anchors.binary_search(&at).is_err();
            (self.found.sure, self.found.fresh) = (tells, self.found.fresh || tells);
            return true;
        }
        if !self.found.untimed {
            (self.found.untimed, self.found.fresh) = (true, true);
        }
        self.clocked(at)
    }

    /// Notes whether the fragment at `at` in hand holds a key of track `lead` at the time `points`
    /// list it at.
    fn judge(&mut self, at: u64, tables: &Tables, (lead, points): (usize, &[FragmentRef])) {
        if points.is_empty() {
            return;
        }
        let mut own = self.run.iter().map(|(sample, _)| sample).filter(|s| s.track() == lead);
        // looked for first, a list may be long
        let Some(first) = own.next() else { return };
        let place = points.partition_point(|point| point.offset < at);
        let Some(listed) = points.get(place).filter(|point| point.offset == at) else { return };
        let until = listed.time_ns.saturating_add(list::LIST_TICK);
        let shown = |sample: &Sample| tables.tracks[lead].stamp_ns(sample.pts()) <= until;
        let holds = first.sync() || own.any(|sample| sample.sync() && shown(sample));
        self.found.judge(*listed, holds);
    }

    /// Notes how far behind the pictures of track `lead` the sound stored from the fragment in hand
    /// on starts.
    fn skew(&mut self, tables: &Tables, lead: usize) {
        let Self { leasts, run, .. } = self;
        leasts.fill(i64::MAX);
        for (sample, _) in run.iter() {
            let least = &mut leasts[sample.track()];
            *least = sample.pts().min(*least);
        }
        let first = |track: usize| Some(leasts[track]).filter(|least| *least < i64::MAX);
        let Some(shown) = first(lead) else { return };
        let shown = ticks_to_ns(shown, tables.tracks[lead].timescale);
        for (n, track) in tables.tracks.iter().enumerate() {
            if tables.rules[n].kind != TrackKind::Audio || n == lead {
                continue;
            }
            // none here, it goes on where its last fragment ended
            let on = (!self.unknown[n] && self.before[n] > 0).then(|| {
                (self.before[n].min(i64::MAX as u64) as i64).saturating_sub(track.ahead())
            });
            if let Some(first) = first(n).or(on) {
                self.found.skewed(track, shown, ticks_to_ns(first, track.timescale));
            }
        }
    }

    /// Notes the decode times at the fragment at `at`, none where one is not known.
    fn clocked(&mut self, at: u64) -> bool {
        let sure = !self.guessed && !self.unknown.contains(&true);
        sure && self.found.clocked(at, &self.before)
    }

    /// The `moof` at byte `moof` was read, its lead track's first sync sample shows at `key_ns`.
    /// `listed` holds the fragments the tables list.
    fn reached(&mut self, moof: u64, key_ns: Option<u64>, listed: &[FragmentRef]) {
        let last = self.walked.last().or(listed.last()).copied();
        match self.reach {
            Reach::Off => {}
            _ if last.is_some_and(|last| last.offset == moof) => self.reach = Reach::Edge,
            Reach::Edge if last.is_none_or(|last| moof > last.offset) => {
                let ascends = |time_ns: &u64| last.is_none_or(|last| *time_ns > last.time_ns);
                if let Some(time_ns) = key_ns.filter(ascends)
                    && self.walked.len() + listed.len() < MAX_INDEX_ENTRIES
                {
                    self.walked.push(FragmentRef { time_ns, offset: moof });
                }
            }
            Reach::Edge => self.reach = Reach::Behind,
            Reach::Behind => {}
        }
    }

    /// Where `track` goes on with what the walk has not let out, `before` where it waits for its
    /// place still.
    fn resume(&self, track: usize, cursor: &Cursor, before: Rejoin) -> Rejoin {
        let step = match self.step {
            Step::Mdat { end, .. } => {
                let mut rest = self.run.get(self.next..).unwrap_or_default().iter();
                let own = rest.find(|(sample, _)| sample.track() == track);
                (own.map_or(end, |(sample, _)| sample.offset()), end)
            }
            Step::Tables { end } => {
                let next = cursor.peek().map_or(end, |(_, sample)| sample.offset().min(end));
                (next, next)
            }
            Step::Gather { start, .. } | Step::Skip { start, .. } => (start, start),
            Step::Box | Step::Scan | Step::Lost => (self.at, self.at),
        };
        let (next, behind) =
            self.kept.map_or(step, |kept| (step.0.min(kept.at), step.1.min(kept.at)));
        match behind <= before.behind {
            true => before,
            false => Rejoin { next, behind },
        }
    }

    /// Let through the run as each track's gate says, in `moof` order. A sync sample comes from
    /// the sample flags (ISO/IEC 14496-12 8.8.3.1). Pictures of a fragment ending before the bound
    /// are held back, sound of one is dropped and the gate stays.
    fn gate(&mut self, rules: &[Rule]) {
        if self.gates.iter().all(|gate| *gate == Gate::Open) {
            return;
        }
        let mut cut = [0usize; MAX_TRACKS];
        let shift = i128::from(self.shift);
        for (track, rule) in rules.iter().enumerate().take(self.gates.len()) {
            let video = rule.kind == TrackKind::Video;
            let stamp = |pts: i64| rule.stamp(pts, shift);
            let of = self.run.iter().filter(|(s, _)| s.track() == track);
            let mut sync = of.clone();
            let next = match self.gates[track] {
                Gate::Open => Some(0),
                Gate::Shut => None,
                Gate::NextSync => sync.position(|(s, _)| s.sync() || !video),
                Gate::Past { rest } => sync.position(|(s, _)| rest.takes(s.offset())),
                Gate::From { bound_ns } => {
                    let (mut best, mut first) = (None, None);
                    let mut past = false;
                    let mut others = 0;
                    for (n, (sample, rest)) in of.enumerate() {
                        let pts = sample.pts();
                        let shown = stamp(pts);
                        if !past {
                            past = shown >= bound_ns
                                || stamp(pts.saturating_add(i64::from(rest.ticks))) > bound_ns;
                        }
                        if sample.sync() || !video {
                            first.get_or_insert(n);
                            if shown <= bound_ns {
                                best = Some(n);
                            }
                        } else {
                            others += 1;
                        }
                    }
                    // flags that call every picture a key do not tell which is, the NAL types do
                    let every = rule.rap.is_some() && others == 0;
                    best = best.filter(|_| !every);
                    self.holds[track].every = every;
                    cut[track] = match self.passes(track, rule, (best, first), past, 0) {
                        Pass::From(n) | Pass::Held(n) => n,
                        Pass::None => usize::MAX,
                    };
                    continue;
                }
            };
            cut[track] = next.unwrap_or(usize::MAX);
            if next.is_some() {
                self.gates[track] = Gate::Open;
            }
        }
        let mut seen = [0usize; MAX_TRACKS];
        self.run.retain(|(s, _)| {
            let n = seen[s.track()];
            seen[s.track()] += 1;
            n >= cut[s.track()]
        });
    }
}

/// The pixel aspect of a picture, its `pasp` first. Else what brings the coded size to the size
/// the track is `shown` at and the matrix then makes of it (8.3.2), 0 to 0 for one near square.
/// Some writers state the size of a picture on its side as it is after the turn.
fn pixel_shape(entry: &SampleEntry, shown: (u32, u32), matrix: [i32; 4]) -> (u32, u32) {
    let sizes = [entry.width, entry.height, shown.0, shown.1];
    if entry.par != (0, 0) || sizes.contains(&0) {
        return entry.par;
    }
    let on_side = matches!(boxes::rotation_of(matrix), 90 | 270);
    let shown = match (entry.width > entry.height) == (shown.0 > shown.1) {
        false if on_side => (shown.1, shown.0),
        _ => shown,
    };
    let (wide, high) = boxes::pixel_of(matrix).unwrap_or((1, 1));
    // sizes of 16 bits, a matrix of 33
    let mut par = (
        u128::from(wide) * u128::from(shown.0) * u128::from(entry.height),
        u128::from(high) * u128::from(shown.1) * u128::from(entry.width),
    );
    if boxes::near(par.0, par.1) {
        return (0, 0);
    }
    let (mut whole, mut rest) = par;
    while rest != 0 {
        (whole, rest) = (rest, whole % rest);
    }
    par = (par.0 / whole, par.1 / whole);
    let over = (u128::BITS - (par.0 | par.1).leading_zeros()).saturating_sub(u32::BITS);
    ((par.0 >> over).max(1) as u32, (par.1 >> over).max(1) as u32)
}

/// The `stsc` payload `stsc` with a row behind its own for the entry of `stsd` that fragments name
/// by default and one for each of its entries, so [`codec::described`] reads those too. How many
/// rows are its own. None for one entry.
// Cold path, once per track of a fragmented movie.
#[allow(clippy::disallowed_methods)]
fn naming(stsd: &[u8], stsc: Option<&[u8]>, default: u32) -> Option<(Vec<u8>, usize)> {
    let word = |at: usize, body: &[u8]| {
        body.get(at..at + 4).map_or(0, |b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    };
    let entries = word(4, stsd).min(codec::MAX_ENTRIES as u32);
    if entries < 2 {
        return None;
    }
    let rows = stsc.and_then(|stsc| stsc.get(8..)).unwrap_or_default().as_chunks::<12>().0;
    let own = rows.len().min(stsc.map_or(0, |stsc| word(4, stsc)) as usize);
    let default = if own == 0 && default > entries { last_alike(stsd) } else { default };
    let count = own as u32 + 1 + entries;
    let mut out = Vec::with_capacity(8 + count as usize * 12);
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&count.to_be_bytes());
    out.extend_from_slice(rows[..own].as_flattened());
    for entry in std::iter::once(default).chain(1..=entries) {
        // a row without samples names no entry
        [1, 1, entry].iter().for_each(|word: &u32| out.extend_from_slice(&word.to_be_bytes()));
    }
    Some((out, own))
}

/// The place of the last entry of the first one's format, which FFmpeg takes for the track. For a
/// `trex` that names an entry past the last, the entry is then stated in each `tfhd` alone.
fn last_alike(stsd: &[u8]) -> u32 {
    let entries = stsd.get(8..).unwrap_or_default();
    let (mut at, mut place, mut last, mut first) = (0usize, 0u32, 1u32, None);
    while place < codec::MAX_ENTRIES as u32
        && let Ok(entry) = boxes::read_box_header(entries, at)
    {
        place += 1;
        if *first.get_or_insert(entry.kind) == entry.kind {
            last = place;
        }
        at = entry.end;
    }
    last
}

/// Whether the media of each entry of the `stsd` is in another file, one its data reference names
/// by an alias (QTFF, 14496-12 8.7.2). Octets at its offsets in this one are not its samples. A
/// `url ` that does not state the file as its own is often one of a careless muxer, and an alias
/// too short names nothing. Empty where no reference is such an alias.
// Cold path, once per track.
#[allow(clippy::disallowed_methods)]
fn elsewhere(minf_body: &[u8], stsd_body: &[u8]) -> Vec<bool> {
    const ALIAS_LEAST: usize = 142;
    let Some(dinf) = optional(minf_body, boxes::fourcc(b"dinf")) else { return Vec::new() };
    let Some(dref) = optional(dinf.body(minf_body), boxes::fourcc(b"dref")) else {
        return Vec::new();
    };
    let dref = dref.body(dinf.body(minf_body)).get(8..).unwrap_or_default();
    let mut at = 0usize;
    let files = std::iter::from_fn(|| {
        let entry = boxes::read_box_header(dref, at).ok()?;
        at = entry.end;
        let body = entry.body(dref);
        let own = body.get(3).is_none_or(|flags| flags & 1 != 0);
        Some(entry.kind == boxes::fourcc(b"alis") && !own && body.len() > ALIAS_LEAST)
    });
    let mut files = files.take(usize::from(u16::MAX)).peekable();
    let mut own = 0usize;
    while files.next_if(|away| !away).is_some() {
        own += 1;
    }
    if files.peek().is_none() {
        return Vec::new();
    }
    let files: Vec<bool> = std::iter::repeat_n(false, own).chain(files).collect();
    let (mut away, mut at) = (Vec::new(), 0usize);
    let stsd = stsd_body.get(8..).unwrap_or_default();
    while away.len() < codec::MAX_ENTRIES
        && let Ok(entry) = boxes::read_box_header(stsd, at)
    {
        // six reserved octets ahead of the index, which counts from 1
        let index = entry.body(stsd).get(6..8).map_or(0, |b| u16::from_be_bytes([b[0], b[1]]));
        away.push(files.get(usize::from(index.max(1)) - 1) == Some(&true));
        at = entry.end;
    }
    away
}

/// Whether each row of the `stsc` names an entry `away`, a row that names none the one of the row
/// before. Empty where none with samples does. An error where all do, or of tables without a
/// sample the first entry.
// Cold path, once per track.
#[allow(clippy::disallowed_methods)]
fn rows_away(stsc: Option<&[u8]>, away: &[bool]) -> Result<Vec<bool>, Mp4Error> {
    if !away.contains(&true) {
        return Ok(Vec::new());
    }
    let rows = stsc.and_then(|stsc| stsc_rows(stsc).ok()).unwrap_or_default();
    let word = |at: &[u8]| at.first_chunk().map_or(0, |b| u32::from_be_bytes(*b)) as usize;
    let first = away[0];
    let (mut last, mut here, mut gone, mut out) = (first, false, false, Vec::new());
    for row in rows {
        let named = word(&row[8..]).checked_sub(1).and_then(|index| away.get(index));
        last = named.copied().unwrap_or(last);
        let holds = word(&row[4..]) > 0;
        (here, gone) = (here || (holds && !last), gone || (holds && last));
        out.push(last && holds);
    }
    match (here, gone) {
        (false, gone) if gone || first => Err(Mp4Error::Unsupported("media in another file")),
        (_, true) => Ok(out),
        _ => Ok(Vec::new()),
    }
}

// Cold path, once per track.
#[allow(clippy::disallowed_methods)]
fn resolve_track<'a>(
    trak_body: &'a [u8],
    track_index: usize,
    fragments: Option<&[(u32, u32)]>,
    quicktime: bool,
    movie: boxes::Mvhd,
    collect_stats: bool,
) -> Result<Option<(Track, Option<Stbl<'a>>)>, Mp4Error> {
    let movie_scale = movie.timescale;
    let tkhd = match optional(trak_body, boxes::boxtype::TKHD) {
        Some(h) => Some(boxes::parse_tkhd(h.body(trak_body))?),
        None => None,
    };

    let mdia =
        boxes::find_child(trak_body, boxes::boxtype::MDIA)?.ok_or(Mp4Error::Missing("mdia"))?;
    let mdia_body = mdia.body(trak_body);

    let mdhd =
        boxes::find_child(mdia_body, boxes::boxtype::MDHD)?.ok_or(Mp4Error::Missing("mdhd"))?;
    let mut mdhd = boxes::parse_mdhd(mdhd.body(mdia_body))?;
    if mdhd.timescale == 0 {
        // the movie's, or whole seconds, as FFmpeg does
        mdhd.timescale = movie_scale.max(1);
    }

    let named = match optional(trak_body, boxes::boxtype::UDTA) {
        Some(udta) => {
            let udta_body = udta.body(trak_body);
            let name = optional(udta_body, boxes::boxtype::NAME);
            name.and_then(|name| std::str::from_utf8(name.body(udta_body)).ok())
        }
        None => None,
    };
    let handler = match optional(mdia_body, boxes::boxtype::HDLR) {
        Some(hdlr) => boxes::parse_hdlr_name(hdlr.body(mdia_body)),
        None => "",
    };
    let title = named.map(|name| name.trim_end_matches('\0')).filter(|name| !name.is_empty());
    let title =
        title.unwrap_or(if handler.ends_with("Handler") { "" } else { handler }).to_string();
    let (role, forced) = kinds(trak_body);
    let language_tag = match optional(mdia_body, boxes::boxtype::ELNG) {
        Some(elng) => boxes::parse_elng(elng.body(mdia_body)).unwrap_or("").to_string(),
        None => String::new(),
    };

    let minf =
        boxes::find_child(mdia_body, boxes::boxtype::MINF)?.ok_or(Mp4Error::Missing("minf"))?;
    let minf_body = minf.body(mdia_body);

    let stbl =
        boxes::find_child(minf_body, boxes::boxtype::STBL)?.ok_or(Mp4Error::Missing("stbl"))?;
    let stbl_body = stbl.body(minf_body);

    let stsd =
        boxes::find_child(stbl_body, boxes::boxtype::STSD)?.ok_or(Mp4Error::Missing("stsd"))?;
    // A track missing a mandatory table is skipped, not an error. Chapter and metadata
    // tracks often carry an empty stbl.
    let stts = optional(stbl_body, boxes::boxtype::STTS);
    let sizes_box = optional(stbl_body, boxes::boxtype::STSZ)
        .or_else(|| optional(stbl_body, boxes::boxtype::STZ2));
    let stsc = optional(stbl_body, boxes::boxtype::STSC);
    let stsc_body = stsc.map(|h| h.body(stbl_body));
    let track_id = tkhd.map_or(track_index as u32 + 1, |tkhd| tkhd.track_id);
    let stsd_body = stsd.body(stbl_body);
    let elsewhere = elsewhere(minf_body, stsd_body);
    let away = rows_away(stsc_body, &elsewhere)?;
    let default = fragments.map(|defaults| {
        defaults.iter().find(|(id, _)| *id == track_id).map_or(1, |(_, entry)| *entry)
    });
    let naming = default.and_then(|default| naming(stsd_body, stsc_body, default));
    let named_rows = naming.as_ref().map(|(stsc, _)| stsc.as_slice()).or(stsc_body);
    let codec::Described { entries, rows: mut entry_rows } =
        codec::described(stsd_body, named_rows, mdhd.timescale, &elsewhere)?;
    let own = naming.map_or(entry_rows.len(), |(_, own)| own.min(entry_rows.len()));
    // the row of the default is no entry's
    let named = entry_rows.split_off(own);
    let named = named.get(1..).unwrap_or_default().to_vec();
    let (mut entries, mut named) = (entries, named);
    let known = entries.iter().position(|entry| entry.family != "bytes");
    if let Some(known) = known.filter(|known| *known > 0 && own == 0) {
        // a clear start ahead of an encrypted rest, the track is of the entry that plays
        entries.swap(0, known);
        for place in named.iter_mut().filter(|place| [0, known].contains(&usize::from(**place))) {
            *place = known as u16 - *place;
        }
    }
    let matrix = tkhd.map_or([0; 4], |t| boxes::followed(t.matrix, movie.matrix));
    let shown = tkhd.map_or((0, 0), |t| (t.width, t.height));
    let mut entries = entries.into_iter().map(|mut entry| {
        entry.par = pixel_shape(&entry, shown, matrix);
        entry
    });
    let entry = entries.next().ok_or(Mp4Error::Missing("stsd entry"))?;
    let chunk_offsets_box = optional(stbl_body, boxes::boxtype::STCO)
        .or_else(|| optional(stbl_body, boxes::boxtype::CO64));

    let mut listed = edit_list(trak_body)?;
    let stated = tkhd.and_then(|tkhd| tkhd.duration);
    let stated = stated.filter(|_| fragments.is_none() && movie_scale != 0);
    let followed = |listed: &[boxes::ElstEntry]| {
        let mut list = edit::follow(listed, mdhd.timescale, movie_scale)?;
        if let Some(stated) = stated {
            list.end_at(stated, mdhd.duration, (mdhd.timescale, movie_scale));
        }
        Some(EditList { divides: entry.pcm.is_some(), ..list })
    };
    let mut edits = followed(&listed);
    let kind = track_kind(entry.family);
    let unnamed = match crate::mp4::ilst::handler_type(mdia_body).as_ref() {
        _ if kind != TrackKind::Other => None,
        Some(b"vide") => Some(Unnamed::Picture),
        Some(b"soun") => {
            let format = crate::mp4::ilst::audio_format(mdia_body, mdhd.timescale);
            Some(Unnamed::Sound { channels: format.map_or(0, |(_, channels)| channels) })
        }
        _ => None,
    };

    let (bytes, size_stats) = if collect_stats {
        let stats = sizes_box.and_then(|box_hdr| {
            sizes_stats(box_hdr.body(stbl_body), box_hdr.kind == boxes::boxtype::STZ2)
        });
        (stats.map(|stats| stats.total), stats)
    } else if entry.avg_bitrate == 0 {
        let total = sizes_box.and_then(|box_hdr| {
            sizes_total(box_hdr.body(stbl_body), box_hdr.kind == boxes::boxtype::STZ2)
        });
        (total, None)
    } else {
        (None, None)
    };
    let sound = kind == TrackKind::Audio || matches!(unnamed, Some(Unnamed::Sound { .. }));
    let group = match (sizes_box, stts) {
        (Some(sizes), Some(stts)) if sound => {
            let stz2 = sizes.kind == boxes::boxtype::STZ2;
            let (sizes, stts) = (sizes.body(stbl_body), stts.body(stbl_body));
            let runs_over = |size: u32| {
                let (Some(stsc), Some(chunks)) = (stsc, chunk_offsets_box) else { return false };
                let co64 = chunks.kind == boxes::boxtype::CO64;
                let (stsc, chunks) = (stsc.body(stbl_body), chunks.body(stbl_body));
                crate::mp4::stbl::runs_over(size, stsc, chunks, co64)
            };
            group_of(sizes, stz2, stts, &entry, mdhd.timescale, runs_over)
        }
        _ => Group::NONE,
    };
    let bytes = match bytes.and(sizes_box).filter(|_| !group.is_none()) {
        Some(sizes) => {
            let count = declared_count(sizes.body(stbl_body), false).unwrap_or(0);
            Some(group.total(count as u64))
        }
        None => bytes,
    };
    let bitrate = match entry.avg_bitrate {
        0 => bytes.map_or(0, |b| bits_per_second(b, mdhd.duration, mdhd.timescale)),
        avg => u64::from(avg),
    };
    let frame_ticks = stts.map_or(0, |b| frame_ticks(b.body(stbl_body)));
    // pictures are all keys without a table (8.6.2), one a damaged box hides leaves that untold
    let stss = match boxes::find_child(stbl_body, boxes::boxtype::STSS) {
        Ok(stss) => stss.map(|h| h.body(stbl_body)),
        Err(_) => {
            let hidden = kind == TrackKind::Video && hides(stbl_body, boxes::boxtype::STSS);
            hidden.then_some(&[0; 8][..])
        }
    };
    let mut stbl = match (stts, sizes_box, stsc, chunk_offsets_box) {
        (Some(stts), Some(sizes_box), Some(stsc), Some(chunk_offsets_box)) => {
            let stz2 = sizes_box.kind == boxes::boxtype::STZ2;
            let sizes = sizes_box.body(stbl_body);
            let offsets = chunk_offsets_box.body(stbl_body);
            let chunks =
                offsets.get(4..8).map_or(0, |b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
            let count = group.most(declared_count(sizes, stz2)?, chunks as usize);
            Some(Stbl {
                count,
                stts: stts.body(stbl_body),
                sizes,
                stz2,
                size_stats,
                stsc: stsc.body(stbl_body),
                offsets,
                co64: chunk_offsets_box.kind == boxes::boxtype::CO64,
                group,
                ctts: optional(stbl_body, boxes::boxtype::CTTS).map(|h| h.body(stbl_body)),
                stss,
                raps: rap_group(stbl_body),
                stps: optional(stbl_body, boxes::boxtype::STPS).map(|h| h.body(stbl_body)),
                edits: edits.clone(),
                kind,
                primed: primes(entry.family),
                entry_rows,
                text: entry.family.starts_with("subtitle/"),
                away,
            })
        }
        _ if fragments.is_some() => None,
        _ => return Ok(None),
    };
    let elsewhere = stbl.as_ref().is_some_and(|stbl| !stbl.away.is_empty());
    if let Some(stbl) = stbl.as_mut().filter(|_| elsewhere) {
        let scales = (mdhd.timescale, movie_scale);
        // tables that do not hold together say so where they are folded
        if crate::mp4::stbl::empty_away(stbl, &mut listed, scales).unwrap_or(false) {
            edits = followed(&listed);
            stbl.edits.clone_from(&edits);
        }
    }
    let media_time = edits.as_ref().map_or(0, EditList::first_media);

    let (tk_w, tk_h) = tkhd.map_or((0, 0), |t| (t.width, t.height));
    // the entry's is the coded size, the tkhd's the shown one a `pasp` stretches
    let width = if entry.width != 0 { entry.width } else { tk_w };
    let height = if entry.height != 0 { entry.height } else { tk_h };

    let mut duration_ns = ticks_to_ns(mdhd.duration as i64, mdhd.timescale);
    // The edit list's span is used where it differs from the media's by more than a movie
    // tick, its rounding.
    if let Some(list) = edits.as_ref().filter(|l| l.movie_len != 0 && movie_scale != 0) {
        let spans = ticks_to_ns(list.movie_len.min(i64::MAX as u64) as i64, movie_scale);
        if spans.abs_diff(duration_ns) > ticks_to_ns(1, movie_scale) {
            duration_ns = spans;
        }
    } else if kind == TrackKind::Video && duration_ns != 0 {
        // the composition offsets and the empty edits show the pictures later than decoded
        let late = edits.as_ref().and_then(|list| list.again.last().or(list.edits.last()));
        let late = late.map_or(0, |edit| edit.start.saturating_sub(edit.media));
        let end = stbl.as_ref().and_then(crate::mp4::stbl::pictures_end).unwrap_or(0);
        duration_ns = duration_ns.max(ticks_to_ns(end.saturating_add(late), mdhd.timescale));
    }
    // a group of packets lasts what its tables say
    let grouped = stbl.as_ref().is_some_and(|stbl| !stbl.group.is_none());
    let ticks_of = |entry: &SampleEntry| match grouped {
        true => 0,
        false => frame_decodes(entry, mdhd.timescale, frame_ticks),
    };
    let others = entries.map(|other| (ticks_of(&other), other)).map(|(ticks, e)| (e, ticks));
    let others: Vec<(SampleEntry, u32)> = others.collect();
    let frame_decodes = ticks_of(&entry);
    // the stamps less the delay run on the edits' timeline, the last one ends the audio
    let audio_end_ns = match edits.as_ref() {
        Some(list) if kind == TrackKind::Audio && list.refused.is_none() && movie_scale != 0 => {
            ticks_to_ns(list.shown_end.min(i64::MAX as u64) as i64, movie_scale)
        }
        _ => 0,
    };
    let lead = edits.as_ref().and_then(|list| list.edits.first()).map_or(0, |edit| edit.start);
    let track = Track {
        track_id,
        timescale: mdhd.timescale,
        duration_ns,
        media_time,
        edit_refused: edits.as_ref().and_then(|l| l.refused),
        elsewhere,
        goes_back: edits.as_ref().is_some_and(|list| !list.again.is_empty()),
        ends_early: edits.as_ref().is_some_and(|list| list.past_end),
        decode_timed: false,
        entry,
        unnamed,
        others,
        named,
        width,
        height,
        rotation: boxes::rotation_of(matrix),
        language: mdhd.macintosh.filter(|_| quicktime).unwrap_or(mdhd.language),
        title,
        language_tag,
        enabled: tkhd.is_none_or(|t| t.enabled),
        alternate_group: tkhd.map_or(0, |t| t.alternate_group),
        disposition: role,
        forced,
        bitrate,
        frame_ticks,
        cut_delay: media_time.max(0),
        frame_decodes,
        audio_end_ns,
        lead,
        multi_edit: edits.as_ref().is_some_and(|list| list.edits.len() + list.again.len() > 1),
    };
    Ok(Some((track, stbl)))
}

/// More than an AAC coder pads at the end, some packets of 2048 samples at 8 kHz.
const MAX_PADDING_NS: u64 = 1_000_000_000;

/// The audio end an iTunSMPB item states as `priming` and `samples` for the movie's one audio
/// track, when it is AAC and no edit states the end or takes priming off. Its stamps keep the
/// priming, the real audio ends behind it. An end the track outlasts by more than a coder pads is
/// that of another file, as one joined or cut keeps the item.
fn gapless_end(tracks: &mut [Track], priming: u64, samples: u64) {
    let mut audio = tracks.iter_mut().filter(|track| track.kind() == TrackKind::Audio);
    let (Some(track), None) = (audio.next(), audio.next()) else { return };
    let unedited = track.media_time == 0 && track.edit_refused.is_none() && !track.multi_edit;
    if track.family() != "aac" || track.audio_end_ns != 0 || !unedited {
        return;
    }
    let end = priming.saturating_add(samples).min(i64::MAX as u64) as i64;
    let rate = profluens_codec_parsers::asc::parse(&track.entry.config_record)
        .map(|asc| asc.out_rate)
        .filter(|&rate| rate != 0)
        .unwrap_or(track.entry.sample_rate);
    let ends_ns = if rate != 0 { ticks_to_ns(end, rate) } else { 0 };
    if ends_ns != 0 && track.duration_ns <= ends_ns.saturating_add(MAX_PADDING_NS) {
        track.audio_end_ns = ends_ns.saturating_add(ticks_to_ns(track.lead, track.timescale));
    }
}

/// The ticks at `timescale` every frame of `entry` decodes to where its codec fixes the frame,
/// 0 for any other or where the ticks are not whole. An AAC core holds 1024 or 960 samples
/// (ISO/IEC 14496-3 4.5.1.1), AC-3 1536 (ATSC A/52 5.4), E-AC-3 1, 2, 3 or 6 blocks of 256
/// (annex E) and MPEG audio 1152, 576 or 384 by its layer and rate. `usual`, the delta most
/// samples take, picks among those the entry does not tell apart, the first for one that is
/// none of them. 0 for unknown leaves them untold, as one past the first does, samples of
/// several frames.
fn frame_decodes(entry: &SampleEntry, timescale: u32, usual: u32) -> u32 {
    let (samples, rate): (&[u32], u32) = match entry.family {
        "aac" => match profluens_codec_parsers::asc::parse(&entry.config_record) {
            Some(asc) if matches!(asc.object, 1..=4) => {
                (if asc.short_frame { &[960] } else { &[1024] }, asc.rate)
            }
            _ => return 0,
        },
        "ac3" => (&[1536], entry.sample_rate),
        "eac3" => (&[1536, 768, 512, 256], entry.sample_rate),
        "mp3" if entry.sample_rate < 32_000 => (&[576, 1152, 384], entry.sample_rate),
        "mp3" => (&[1152, 384], entry.sample_rate),
        _ => return 0,
    };
    let ticks = |samples: u32| {
        let ticks = u64::from(samples) * u64::from(timescale);
        match u64::from(rate) {
            0 => 0,
            rate if ticks.is_multiple_of(rate) => u32::try_from(ticks / rate).unwrap_or(0),
            _ => 0,
        }
    };
    if usual == 0 && samples.len() > 1 {
        return 0;
    }
    let stated = samples.iter().map(|&samples| ticks(samples)).find(|&ticks| ticks == usual);
    let first = ticks(samples[0]);
    let several = samples.len() > 1 && usual > first;
    stated.unwrap_or(if several { 0 } else { first })
}

/// Summary of an `stsz` or `stz2` box collected in a single scan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SizeStats {
    pub(crate) total: u64,
    pub(crate) max: u32,
    pub(crate) has_zero: bool,
}

/// Total bytes an `stsz` or `stz2` body states, walked in place without extra stats.
fn sizes_total(body: &[u8], stz2: bool) -> Option<u64> {
    let be32 = |off: usize| {
        body.get(off..off + 4)
            .map(|bytes| u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    };
    let (size, count) = (be32(4)?, u64::from(be32(8)?));
    if !stz2 && size != 0 {
        return Some(u64::from(size) * count);
    }
    let bits = if stz2 { u64::from(body[7]) } else { 32 };
    let table = body.get(12..)?;
    if !matches!(bits, 4 | 8 | 16 | 32) || (count * bits).div_ceil(8) > table.len() as u64 {
        return None;
    }
    let count_usize = count as usize;
    let total = match bits {
        32 => table.as_chunks::<4>().0[..count_usize]
            .iter()
            .map(|chunk| u64::from(u32::from_be_bytes(*chunk)))
            .sum(),
        16 => table.as_chunks::<2>().0[..count_usize]
            .iter()
            .map(|chunk| u64::from(u16::from_be_bytes(*chunk)))
            .sum(),
        8 => table[..count_usize].iter().map(|&byte| u64::from(byte)).sum(),
        _ => (0..count_usize)
            .map(|idx| u64::from((table[idx / 2] >> (4 * (1 - idx % 2))) & 0x0F))
            .sum(),
    };
    Some(total)
}

/// Total bytes, maximum sample size, and zero-size presence in an `stsz` or `stz2` body.
pub(crate) fn sizes_stats(body: &[u8], stz2: bool) -> Option<SizeStats> {
    let be32 = |off: usize| {
        body.get(off..off + 4)
            .map(|bytes| u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    };
    let (size, count) = (be32(4)?, u64::from(be32(8)?));
    if !stz2 && size != 0 {
        return Some(SizeStats { total: u64::from(size) * count, max: size, has_zero: false });
    }
    let bits = if stz2 { u64::from(body[7]) } else { 32 };
    let table = body.get(12..)?;
    if !matches!(bits, 4 | 8 | 16 | 32) || (count * bits).div_ceil(8) > table.len() as u64 {
        return None;
    }
    let count_usize = count as usize;
    let (mut total, mut max_val, mut min_val) = (0u64, 0u32, u32::MAX);
    match bits {
        32 => {
            for chunk in &table.as_chunks::<4>().0[..count_usize] {
                let sample_size = u32::from_be_bytes(*chunk);
                total += u64::from(sample_size);
                max_val = max_val.max(sample_size);
                min_val = min_val.min(sample_size);
            }
        }
        16 => {
            for chunk in &table.as_chunks::<2>().0[..count_usize] {
                let sample_size = u32::from(u16::from_be_bytes(*chunk));
                total += u64::from(sample_size);
                max_val = max_val.max(sample_size);
                min_val = min_val.min(sample_size);
            }
        }
        8 => {
            for &byte in &table[..count_usize] {
                let sample_size = u32::from(byte);
                total += u64::from(sample_size);
                max_val = max_val.max(sample_size);
                min_val = min_val.min(sample_size);
            }
        }
        _ => {
            for idx in 0..count_usize {
                let sample_size = u32::from((table[idx / 2] >> (4 * (1 - idx % 2))) & 0x0F);
                total += u64::from(sample_size);
                max_val = max_val.max(sample_size);
                min_val = min_val.min(sample_size);
            }
        }
    }
    Some(SizeStats { total, max: max_val, has_zero: count_usize > 0 && min_val == 0 })
}

/// Distinct deltas a [`Tally`] keeps, a table with more takes the mean.
const DELTAS: usize = 16;

/// The delta most samples take, of up to [`DELTAS`] distinct ones, the mean past them.
#[derive(Clone, Copy)]
pub(crate) struct Tally {
    seen: [(u32, u64); DELTAS],
    used: usize,
    over: bool,
    ticks: u128,
    samples: u64,
}

impl Tally {
    pub(crate) const NEW: Tally =
        Tally { seen: [(0, 0); DELTAS], used: 0, over: false, ticks: 0, samples: 0 };

    pub(crate) fn add(&mut self, delta: u32, count: u64) {
        if count == 0 || delta == 0 {
            return;
        }
        self.ticks += u128::from(count) * u128::from(delta);
        self.samples = self.samples.saturating_add(count);
        match self.seen[..self.used].iter_mut().find(|t| t.0 == delta) {
            Some(t) => t.1 += count,
            None if self.used < DELTAS => {
                self.seen[self.used] = (delta, count);
                self.used += 1;
            }
            None => self.over = true,
        }
    }

    /// 0 for no timed sample.
    pub(crate) fn most(&self) -> u32 {
        if self.samples == 0 {
            return 0;
        }
        if self.over {
            return u32::try_from(self.ticks / u128::from(self.samples)).unwrap_or(0);
        }
        // the first of equal counts, a table's leading run
        let mut best = self.seen[0];
        for t in &self.seen[1..self.used] {
            if t.1 > best.1 {
                best = *t;
            }
        }
        best.0
    }
}

/// The delta most samples of an `stts` body take, walked in place, see [`Tally`].
fn frame_ticks(body: &[u8]) -> u32 {
    let be32 = |o: usize| body.get(o..o + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
    let Some(n) = be32(4) else { return 0 };
    let mut tally = Tally::NEW;
    for i in 0..n as usize {
        let at = 8 + i * 8;
        let (Some(count), Some(delta)) = (be32(at), be32(at + 4)) else { break };
        tally.add(delta, u64::from(count));
    }
    tally.most()
}

/// `bytes` over `duration` ticks of `timescale` a second, as bits a second.
fn bits_per_second(bytes: u64, duration: u64, timescale: u32) -> u64 {
    if duration == 0 || timescale == 0 {
        return 0;
    }
    let bits = u128::from(bytes) * 8 * u128::from(timescale) / u128::from(duration);
    u64::try_from(bits).unwrap_or(u64::MAX)
}

/// ISO/IEC 23009-1 5.8.5.5.
const ROLE_SCHEME: &[u8] = b"urn:mpeg:dash:role:2011";

fn kinds(trak_body: &[u8]) -> (Disposition, bool) {
    let (mut role, mut forced) = (Disposition::MAIN, false);
    let Some(udta) = optional(trak_body, boxes::boxtype::UDTA) else {
        return (role, forced);
    };
    let udta_body = udta.body(trak_body);
    // none is read behind one malformed
    let _ = boxes::for_each_child(udta_body, |h| {
        let kind = (h.kind == boxes::boxtype::KIND)
            .then(|| boxes::parse_kind(h.body(udta_body)))
            .flatten();
        match kind {
            Some((ROLE_SCHEME, b"commentary")) => role.commentary = true,
            Some((ROLE_SCHEME, b"description")) => role.visual_impaired = true,
            Some((ROLE_SCHEME, b"caption" | b"enhanced-audio-intelligibility")) => {
                role.hearing_impaired = true
            }
            Some((ROLE_SCHEME, b"forced-subtitle")) => forced = true,
            _ => {}
        }
        Ok(())
    });
    (role, forced)
}

pub(crate) struct Stbl<'a> {
    pub(crate) count: usize,
    pub(crate) stts: &'a [u8],
    pub(crate) sizes: &'a [u8],
    pub(crate) stz2: bool,
    pub(crate) size_stats: Option<SizeStats>,
    pub(crate) stsc: &'a [u8],
    pub(crate) offsets: &'a [u8],
    pub(crate) co64: bool,
    pub(crate) group: Group,
    pub(crate) ctts: Option<&'a [u8]>,
    pub(crate) stss: Option<&'a [u8]>,
    pub(crate) raps: Option<RapGroup<'a>>,
    /// The partial sync samples of a QuickTime file, open points as `raps` names them.
    pub(crate) stps: Option<&'a [u8]>,
    pub(crate) edits: Option<EditList>,
    pub(crate) kind: TrackKind,
    /// Audio that keeps what lies before its first edit as priming.
    pub(crate) primed: bool,
    /// The place of each `stsc` row's sample entry, empty where all are the first.
    pub(crate) entry_rows: Vec<u16>,
    /// Captions, one is up from an edit that starts within it.
    pub(crate) text: bool,
    /// Whether the samples of each `stsc` row are in another file, empty where none are.
    pub(crate) away: Vec<bool>,
}

/// The `rap ` sample group of an `stbl`, the samples a decoder may start at that are no sync
/// samples (ISO/IEC 14496-12 10.4).
#[derive(Clone, Copy)]
pub(crate) struct RapGroup<'a> {
    /// The rows of the `sbgp`, a count of samples and the entry they are of, 0 for none.
    pub(crate) rows: &'a [[u8; 8]],
    /// The entries of the `sgpd`.
    pub(crate) entries: u32,
}

/// The `rap ` group of `stbl_body`, None without both of its boxes (8.9.2, 8.9.3). A box
/// malformed behind the tables is none.
fn rap_group(stbl_body: &[u8]) -> Option<RapGroup<'_>> {
    const RAP: [u8; 4] = *b"rap ";
    let word = |body: &[u8], at: usize| Some(u32::from_be_bytes(*body.get(at..)?.first_chunk()?));
    let (mut rows, mut entries) = (None, None);
    let read = boxes::for_each_child(stbl_body, |h| {
        let body = h.body(stbl_body);
        if !matches!(h.kind, boxes::boxtype::SBGP | boxes::boxtype::SGPD)
            || body.get(4..8) != Some(&RAP[..])
        {
            return Ok(());
        }
        // the parameter behind the type of an sbgp, the default length and default entry of an sgpd
        let at = match (h.kind, body[0]) {
            (_, 0) => 8,
            (_, 1) | (boxes::boxtype::SBGP, _) => 12,
            _ => 16,
        };
        let count = word(body, at);
        if h.kind == boxes::boxtype::SGPD {
            entries = entries.or(count);
        } else if let Some(count) = count {
            let all = body[at + 4..].as_chunks::<8>().0;
            rows = rows.or(Some(&all[..all.len().min(count as usize)]));
        }
        Ok(())
    });
    read.ok()?;
    Some(RapGroup { rows: rows?, entries: entries? })
}

/// The longest of the video, audio and text tracks, of the others where those state nothing. A
/// chapter track a cut kept from the whole movie runs hours past the last picture.
pub fn length_ns(tracks: &[Track]) -> u64 {
    let (mut played, mut other) = (0, 0);
    for track in tracks {
        let longest = if track.plays() { &mut played } else { &mut other };
        *longest = track.duration_ns.max(*longest);
    }
    if played == 0 { other } else { played }
}

/// Whether a `sidx` of track `own` states the movie's length, one of a track that does not play
/// only where none does.
fn states_length(tracks: &[Track], own: Option<usize>) -> bool {
    own.is_none_or(|own| tracks[own].plays()) || !tracks.iter().any(Track::plays)
}

fn track_kind(family: &str) -> TrackKind {
    match family {
        family if codec::is_video_family(family) => TrackKind::Video,
        family if crate::mkv::is_audio_family(family) => TrackKind::Audio,
        _ => TrackKind::Other,
    }
}

/// How the entries of sound that states one size for all lie in the file (QTFF Sample Size Atoms,
/// Sound Sample Descriptions). `runs_over` tells of a size whether its samples run a chunk into
/// the one behind it.
fn group_of(
    sizes: &[u8],
    stz2: bool,
    stts: &[u8],
    entry: &SampleEntry,
    timescale: u32,
    runs_over: impl FnOnce(u32) -> bool,
) -> Group {
    let constant = sizes.get(4..8).map_or(0, |b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
    if stz2 || constant == 0 {
        return Group::NONE;
    }
    // each entry lasts one tick
    let ticks = || {
        let count = stts.get(4..8).map_or(0, |b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
        let rows = stts.get(8..).unwrap_or_default().as_chunks::<8>().0;
        let mut rows = rows.iter().take(count as usize).filter(|row| row[..4] != [0; 4]);
        rows.all(|row| row[4..] == [0, 0, 0, 1])
    };
    match entry.pcm {
        // no sample holds less than a frame, nor more in one tick of the rate
        Some(pcm)
            if constant <= pcm.frame
                || (entry.sample_rate == timescale && ticks())
                || runs_over(constant) =>
        {
            Group::of(1, pcm.frame)
        }
        Some(_) => Group::NONE,
        // that of a packet too, FFmpeg `mov_build_index` goes by the ticks alone
        None if ticks() => Group::of(entry.packet.frames, entry.packet.octets),
        None => Group::NONE,
    }
}

fn declared_count(body: &[u8], stz2: bool) -> Result<usize, Mp4Error> {
    let held = body.len().saturating_sub(12) as u64;
    if let (Some(&[a, b, c, d]), Some(&kind)) = (body.get(8..12), body.get(7)) {
        let count = u32::from_be_bytes([a, b, c, d]) as u64;
        let constant = !stz2 && body.get(4..8).is_some_and(|s| s != [0; 4]);
        let bits = if constant {
            0
        } else if stz2 {
            u64::from(kind)
        } else {
            32
        };
        if (count * bits).div_ceil(8) <= held && (!stz2 || matches!(kind, 4 | 8 | 16)) {
            return Ok(count as usize);
        }
    }
    let sizes = if stz2 { boxes::parse_stz2(body)? } else { boxes::parse_stsz(body)? };
    Ok(sizes.count())
}

// Cold path, once per track.
#[allow(clippy::disallowed_methods)]
fn edit_list(trak_body: &[u8]) -> Result<Vec<boxes::ElstEntry>, Mp4Error> {
    let Some(edts) = optional(trak_body, boxes::boxtype::EDTS) else {
        return Ok(Vec::new());
    };
    let Some(elst) = optional(edts.body(trak_body), boxes::boxtype::ELST) else {
        return Ok(Vec::new());
    };
    Ok(boxes::parse_elst(elst.body(edts.body(trak_body)))?)
}

/// Uncompressed audio frames per sample, the samples of one chunk grouped as FFmpeg's mov does.
pub(crate) const PCM_GROUP: u32 = 1024;

#[cfg(test)]
mod tests {
    use super::*;

    /// An `stts` body of `runs`, count and delta each.
    fn stts(runs: &[(u32, u32)]) -> Vec<u8> {
        let mut b = vec![0u8; 4];
        b.extend_from_slice(&(runs.len() as u32).to_be_bytes());
        for (c, d) in runs {
            b.extend_from_slice(&c.to_be_bytes());
            b.extend_from_slice(&d.to_be_bytes());
        }
        b
    }

    /// The delta most samples take, a short last sample left out. Past `DELTAS` distinct ones the
    /// mean, an empty or cut table is 0 or what it holds.
    #[test]
    fn the_frame_delta_is_the_one_most_samples_take() {
        assert_eq!(frame_ticks(&stts(&[(299, 1001), (1, 500)])), 1001);
        assert_eq!(frame_ticks(&stts(&[(10, 3000), (50, 1500), (10, 3000), (5, 1500)])), 1500);
        assert_eq!(frame_ticks(&stts(&[(4, 1000), (4, 2000)])), 1000, "a tie takes the first");
        let vfr: Vec<(u32, u32)> = (0..40).map(|i| (1, 990 + i)).collect();
        assert_eq!(frame_ticks(&stts(&vfr)), 1009, "the mean of 990 to 1029");
        assert_eq!(frame_ticks(&stts(&[])), 0);
        assert_eq!(frame_ticks(&stts(&[(5, 0), (0, 40)])), 0, "no timed sample");
        let mut cut = stts(&[(3, 512), (9, 256)]);
        cut.truncate(cut.len() - 4);
        assert_eq!(frame_ticks(&cut), 512, "the runs the body holds");
        assert_eq!(frame_ticks(&[0, 0]), 0);
    }

    #[test]
    fn error_messages_carry_the_variant_data() {
        let rows: [(Mp4Error, &[&str]); 7] = [
            (Mp4Error::Box(BoxError::Truncated("box runs past the buffer")), &["malformed box"]),
            (Mp4Error::Missing("moov"), &["missing", "moov"]),
            (Mp4Error::FragmentTooLarge { limit: 16 }, &["larger than 16 octets"]),
            (Mp4Error::Inconsistent("stsc past stco"), &["inconsistent", "stsc past stco"]),
            (Mp4Error::NoConfigRecord { entry: *b"avc3" }, &["passthrough", "'avc3'"]),
            (Mp4Error::NotPrerolled, &["before preroll"]),
            (
                Mp4Error::SampleDropped { track: 1, cause: ReframeError::Truncated("NAL length") },
                &["track 1", "NAL length"],
            ),
        ];
        for (e, needles) in rows {
            let s = format!("{e}");
            assert!(s.starts_with("mp4demux"), "{s}");
            assert!(!s.contains('\n') && !s.contains('\u{2014}'), "{s}");
            for n in needles {
                assert!(s.contains(n), "{s:?} should mention {n:?}");
            }
        }
    }

    #[test]
    fn the_tick_bound_is_the_stamp_bound() {
        for timescale in [0u32, 1, 24, 600, 1_000, 44_100, 48_000, 90_000, 1_000_000_000, u32::MAX]
        {
            for ticks in [0i64, 1, 2, 999, 1_000, 48_000, 123_456_789, 1 << 40] {
                let ns = ticks_to_ns(ticks, timescale);
                if ns == u64::MAX {
                    continue;
                }
                for bound in [ns.saturating_sub(1), ns, ns.saturating_add(1)] {
                    let at_or_before = ticks_at_or_before(bound, timescale);
                    assert!(
                        ticks_to_ns(at_or_before, timescale) <= bound,
                        "{timescale} {ticks} {bound}"
                    );
                    assert!(
                        ticks_to_ns(at_or_before + 1, timescale) > bound,
                        "{timescale} {ticks} {bound}"
                    );
                }
            }
        }
    }

    #[test]
    fn an_audio_track_with_no_rate_is_primed_as_at_48_khz() {
        assert_eq!(pre_roll_ns("aac", 0, 0), 21_333_334, "not 1024 s");
        assert_eq!(pre_roll_ns("aac", 0, 44_100), 23_219_955, "the media timescale");
        assert_eq!(pre_roll_ns("aac", 48_000, 1_000), 21_333_334, "the sample entry first");
    }

    #[test]
    fn ticks_to_ns_is_i128_safe() {
        assert_eq!(ticks_to_ns(0, 48_000), 0);
        assert_eq!(ticks_to_ns(48_000, 48_000), 1_000_000_000);
        let big = 1i64 << 40;
        let want = (big as i128 * 1_000_000_000 / 90_000) as u64;
        assert_eq!(ticks_to_ns(big, 90_000), want);
        assert_eq!(ticks_to_ns(1234, 0), 1234, "timescale 0 → passthrough");
        assert_eq!(ticks_to_ns(-9000, 90_000), 0, "negative presentation time → 0");
        assert_eq!(ticks_to_ns(-5, 0), 0, "timescale 0 + negative → 0");
    }

    #[test]
    fn sample_sizes_are_summed_in_place() {
        let constant = [0, 0, 0, 0, 0, 0, 0, 5, 0, 0x0F, 0x42, 0x40];
        assert_eq!(sizes_total(&constant, false), Some(5_000_000));
        assert_eq!(
            sizes_stats(&constant, false),
            Some(SizeStats { total: 5_000_000, max: 5, has_zero: false })
        );
        let two = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 7, 0, 1, 0, 9];
        assert_eq!(sizes_total(&two, false), Some(7 + 65_545));
        assert_eq!(
            sizes_stats(&two, false),
            Some(SizeStats { total: 7 + 65_545, max: 65_545, has_zero: false })
        );
        assert_eq!(sizes_total(&two[..19], false), None, "a table cut short");
        assert_eq!(sizes_stats(&two[..19], false), None, "a table cut short");
        let nibbles = [0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0, 3, 0x12, 0x30];
        assert_eq!(sizes_total(&nibbles, true), Some(1 + 2 + 3));
        assert_eq!(
            sizes_stats(&nibbles, true),
            Some(SizeStats { total: 1 + 2 + 3, max: 3, has_zero: false })
        );
        let bytes = [0, 0, 0, 0, 0, 0, 0, 8, 0, 0, 0, 2, 200, 100];
        assert_eq!(sizes_total(&bytes, true), Some(300));
        assert_eq!(
            sizes_stats(&bytes, true),
            Some(SizeStats { total: 300, max: 200, has_zero: false })
        );
        let wide = [0, 0, 0, 0, 0, 0, 0, 16, 0, 0, 0, 1, 1, 0];
        assert_eq!(sizes_total(&wide, true), Some(256));
        assert_eq!(
            sizes_stats(&wide, true),
            Some(SizeStats { total: 256, max: 256, has_zero: false })
        );
        let with_zero = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 9];
        assert_eq!(sizes_total(&with_zero, false), Some(9));
        assert_eq!(
            sizes_stats(&with_zero, false),
            Some(SizeStats { total: 9, max: 9, has_zero: true })
        );
        let odd = [0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, 1, 1, 0];
        assert_eq!(sizes_total(&odd, true), None);
        assert_eq!(sizes_stats(&odd, true), None);
        assert_eq!(sizes_total(&[0; 8], false), None);
        assert_eq!(sizes_stats(&[0; 8], false), None);
        assert_eq!(bits_per_second(1_000, 2, 1), 4_000);
        assert_eq!(bits_per_second(1_000, 0, 1), 0, "no duration, no rate");
        assert_eq!(bits_per_second(u64::MAX, 1, u32::MAX), u64::MAX, "saturates");
    }

    #[test]
    fn declared_counts_trust_only_what_the_box_holds() {
        let constant = [0, 0, 0, 0, 0, 0, 0, 5, 0, 0x0F, 0x42, 0x40];
        assert_eq!(declared_count(&constant, false).unwrap(), 1_000_000);
        let two = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 7, 0, 0, 0, 9];
        assert_eq!(declared_count(&two, false).unwrap(), 2);
        let mut three = two;
        three[11] = 3;
        assert!(declared_count(&three, false).is_err());
        let nibbles = [0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0, 3, 0x12, 0x30];
        assert_eq!(declared_count(&nibbles, true).unwrap(), 3);
        let mut odd = nibbles;
        odd[7] = 3;
        assert!(declared_count(&odd, true).is_err());
        assert!(declared_count(&[0, 0, 0], false).is_err());
    }

    #[test]
    fn sound_of_one_size_for_all_groups_where_an_entry_is_a_frame() {
        let stsz = |size: u32| [&[0; 4][..], &size.to_be_bytes(), &9u32.to_be_bytes()].concat();
        let (tick, two) = (stts(&[(0, 7), (4, 1), (5, 1)]), stts(&[(5, 1), (4, 2)]));
        let mut entry = [0u8; 28];
        entry[17] = 2;
        entry[19] = 16;
        entry[24..26].copy_from_slice(&8000u16.to_be_bytes());
        let sound = |kind: &[u8; 4]| {
            let stsd = [&[0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 36][..], kind, &entry].concat();
            codec::parse_stsd(&stsd).expect("parses")
        };
        let pcm = sound(b"twos");
        let of =
            |size, stts: &[u8], scale| group_of(&stsz(size), false, stts, &pcm, scale, |_| false);
        let frames = Group::of(1, 4);
        for size in 1..=4 {
            assert_eq!(of(size, &two, 1000), frames, "a size of {size} holds no frame");
        }
        assert_eq!(of(8, &tick, 8000), frames, "a tick of the rate is a frame");
        assert_eq!(of(8, &two, 8000), Group::NONE, "several ticks");
        assert_eq!(of(8, &tick, 1000), Group::NONE, "a tick is no frame");
        assert_eq!(of(0, &tick, 8000), Group::NONE, "a table of sizes");
        let over = group_of(&stsz(8), false, &two, &pcm, 8000, |size| size == 8);
        assert_eq!(over, frames, "larger than its chunks have room for");
        let table = group_of(&stsz(1), true, &tick, &pcm, 8000, |_| true);
        assert_eq!(table, Group::NONE, "stz2 holds a table");
        let ima = sound(b"ima4");
        let of = |size, stts: &[u8]| group_of(&stsz(size), false, stts, &ima, 8000, |_| true);
        assert_eq!([of(1, &tick), of(68, &tick)], [Group::of(64, 68); 2], "a tick is a frame");
        assert_eq!(of(1, &two), Group::NONE);
        let named = sound(b"mp4a");
        let of = |size, stts: &[u8]| group_of(&stsz(size), false, stts, &named, 8000, |_| true);
        assert_eq!(of(1, &tick), Group::NONE, "no packet known");
    }

    /// Every field a packed sample is made of reads back, at the ends of what it holds too.
    #[test]
    fn a_packed_sample_reads_back_what_it_was_made_of() {
        let tracks = [0u16, 1, 7, (MAX_TRACKS - 1) as u16];
        let offsets = [0u64, 1, 4096, u64::from(u32::MAX) + 9, Sample::MAX_OFFSET];
        let sizes = [0u32, 1, 1500, Sample::MAX_SIZE];
        let times = [i64::MIN + (1 << 32), -3, 0, 90_000, i64::MAX - (1 << 32)];
        let offs = [i64::from(i32::MIN), -1001, 0, 2, i64::from(i32::MAX)];
        let mut n = 0u32;
        for (&track, &offset) in tracks.iter().flat_map(|t| offsets.iter().map(move |o| (t, o))) {
            for (&size, &dts) in sizes.iter().flat_map(|s| times.iter().map(move |t| (s, t))) {
                for &cts in &offs {
                    n += 1;
                    let (pts, sync) = (dts + cts, n.is_multiple_of(3));
                    let mut s = Sample::new(track, offset, size, dts, pts, sync).expect("held");
                    let read = |s: &Sample| {
                        (s.track_index(), s.track(), s.offset(), s.size(), s.dts(), s.pts())
                    };
                    assert_eq!(read(&s), (track, usize::from(track), offset, size, dts, pts));
                    assert_eq!((s.sync(), s.hidden()), (sync, false));
                    s.hide();
                    assert_eq!((read(&s), s.sync(), s.hidden()), (read(&s), sync, true));
                    s.present_at(pts - 40);
                    assert_eq!((s.dts(), s.pts(), s.size()), (dts - 40, pts - 40, size));
                    assert!(s.hidden() && s.sync() == sync && s.offset() == offset);
                }
            }
        }
    }

    /// H.264 tracks at 25 fps in chunks of four samples taken in turn, and `captions` empty
    /// tx3g samples spread over a last track where there are any. Video track `t` lists every
    /// `video[t].0`th sample in its stss and every `video[t].1`th is an IDR, its other sync
    /// samples are I slices of trailing pictures.
    #[cfg(feature = "mp4_mux")]
    // Test code.
    #[allow(clippy::disallowed_methods)]
    fn false_keyed_movie(frames: usize, video: &[(usize, usize)], captions: usize) -> Vec<u8> {
        use crate::mp4::writer::{self, Entry, Handler, Table, TrackHead, TrackMoov};
        const AVCC: [u8; 39] = [
            0x01, 0x42, 0xC0, 0x0A, 0xFF, 0xE1, 0x00, 0x17, 0x67, 0x42, 0xC0, 0x0A, 0xD9, 0x02,
            0x0D, 0xB0, 0x11, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00, 0x1E, 0x0F,
            0x12, 0x26, 0x48, 0x01, 0x00, 0x05, 0x68, 0xCB, 0x83, 0xCB, 0x20,
        ];
        let id = |track: usize| track as u32 + 1;
        let mut heads: Vec<TrackHead> = (0..video.len())
            .map(|track| writer::video_head(id(track), Entry::Avc(AVCC.to_vec()), 128, 96))
            .collect();
        if captions > 0 {
            let text = writer::video_head(id(video.len()), Entry::Tx3g, 0, 0);
            heads.push(TrackHead { handler: Handler::Text, timescale: 1000, ..text });
        }
        let mut tables: Vec<Table> =
            (0..heads.len()).map(|track| Table::new(id(track)).unwrap()).collect();
        let mut file = Vec::new();
        writer::ftyp(&mut file, false);
        let patch = writer::mdat_head(&mut file);
        let (idr_nal, slice_nal) = ([0x65, 0x88, 0x84], [0x41, 0x9a, 0]);
        for first in (0..frames).step_by(4) {
            for (track, &(sync, idr)) in video.iter().enumerate() {
                for frame in first..(first + 4).min(frames) {
                    let pts = frame as i64 * 3600;
                    let row =
                        writer::Sample { size: 7, pts, hint: 0, sync: frame.is_multiple_of(sync) };
                    let chunk = (frame == first).then_some(file.len() as u64);
                    tables[track].push(id(track), row, chunk).unwrap();
                    file.extend_from_slice(&[0, 0, 0, 3]);
                    let nal = if frame.is_multiple_of(idr) { idr_nal } else { slice_nal };
                    file.extend_from_slice(&nal);
                }
            }
            let (from, to) =
                (first * captions / frames, ((first + 4) * captions / frames).min(captions));
            for caption in from..to {
                let pts = (caption * frames * 40 / captions) as i64;
                let row = writer::Sample { size: 2, pts, hint: 0, sync: true };
                let chunk = (caption == from).then_some(file.len() as u64);
                tables[video.len()].push(id(video.len()), row, chunk).unwrap();
                file.extend_from_slice(&[0, 0]);
            }
        }
        let mdat_len = file.len() as u64 - (patch as u64 - 8);
        file[patch..patch + 8].copy_from_slice(&mdat_len.to_be_bytes());
        let mut dts: Vec<Vec<i64>> = tables.iter().map(|table| vec![0i64; table.len()]).collect();
        let mut moovs = Vec::new();
        for ((head, table), dts) in heads.iter().zip(&tables).zip(dts.iter_mut()) {
            let (pts, hints) = (&table.pts, &table.hints);
            writer::decode_times(head.handler, head.timescale, pts, hints, None, None, dts);
            moovs.push(writer::progressive_edit(head, table, dts, 0, 0));
        }
        let tracks: Vec<TrackMoov<'_>> = (0..heads.len())
            .map(|track| TrackMoov {
                head: &heads[track],
                edit: moovs[track].0,
                table: Some(&tables[track]),
                dts: &dts[track],
                media_duration: moovs[track].1,
            })
            .collect();
        writer::moov(&mut file, &tracks, false);
        file
    }

    /// A movie of one H.264 track of 8 samples and `flood` empty `trak` boxes in its `moov`,
    /// the good one before them or after.
    #[cfg(feature = "mp4_mux")]
    // Test code.
    #[allow(clippy::disallowed_methods)]
    fn flooded_movie(flood: usize, good_first: bool) -> Vec<u8> {
        let file = false_keyed_movie(8, &[(1, 1)], 0);
        let moov = find_moov(&file).unwrap().unwrap();
        let moov_at = moov.body_start - 8;
        assert_eq!((&file[moov_at + 4..moov.body_start], moov.end), (&b"moov"[..], file.len()));
        let body = moov.body(&file);
        let (mut rest, mut good) = (Vec::new(), Vec::new());
        let mut at = 0;
        while at < body.len() {
            let child = boxes::read_box_header(body, at).unwrap();
            let out = if child.kind == boxes::boxtype::TRAK { &mut good } else { &mut rest };
            out.extend_from_slice(&body[at..child.end]);
            at = child.end;
        }
        let empty = [0, 0, 0, 8, b't', b'r', b'a', b'k'].repeat(flood);
        let traks = if good_first { [good, empty] } else { [empty, good] }.concat();
        rest.extend_from_slice(&traks);
        let mut out = file[..moov_at].to_vec();
        out.extend_from_slice(&(rest.len() as u32 + 8).to_be_bytes());
        out.extend_from_slice(b"moov");
        out.extend_from_slice(&rest);
        out
    }

    /// A `moov` of 300000 empty `trak` boxes, 2.4 MB, is looked at only up to a bound and holds
    /// nothing per box. The good track before them plays, one behind them is not reached and
    /// the open fails as for too many tracks.
    #[cfg(feature = "mp4_mux")]
    #[test]
    fn a_flood_of_empty_traks_is_looked_at_up_to_a_bound() {
        const FLOOD: usize = 300_000;
        for good_first in [true, false] {
            let file = flooded_movie(FLOOD, good_first);
            let moov = find_moov(&file).unwrap().unwrap();
            TRAKS_SEEN.with(|count| count.set(0));
            let traks = resolve_traks(moov.body(&file), false, false);
            let seen = TRAKS_SEEN.with(std::cell::Cell::get);
            assert!(seen <= MAX_TRAKS as u64, "{seen} traks looked at, good first {good_first}");
            if !good_first {
                assert_eq!(traks.err(), Some(Mp4Error::TooManyTracks { limit: MAX_TRAKS }));
                continue;
            }
            let traks = traks.unwrap();
            assert_eq!((traks.tracks.len(), traks.skipped), (1, MAX_TRAKS as u32 - 1));
            assert!(traks.unread, "the traks past the bound are said to be unread");
            assert!(traks.tracks.capacity() <= MAX_TRACKS && traks.stbls.capacity() <= MAX_TRACKS);
        }
        let file = flooded_movie(FLOOD, true);
        let mut reader = Mp4Reader::new(&file).unwrap();
        let tables = reader.tables();
        assert_eq!((tables.tracks().len(), tables.skipped_tracks()), (1, MAX_TRAKS as u32 - 1));
        assert!(tables.traks_unread());
        reader.push_bytes(&file);
        let mut samples = 0;
        while reader.next_sample().is_some() {
            samples += 1;
        }
        assert_eq!(samples, 8, "the good track plays");
    }

    /// Each false key found leaves the published index at a cost of what it changes, not a
    /// rebuild of the index. The lead track's leaves its entry, the other video track's moves
    /// the restarts behind it back to its sync sample before, as a rebuild would.
    #[cfg(feature = "mp4_mux")]
    #[test]
    fn a_false_key_found_costs_what_it_changes_in_the_index() {
        let file = false_keyed_movie(2400, &[(8, 64), (12, 48)], 0);
        let mut reader = Mp4Reader::new(&file).unwrap();
        let on = |_: usize| true;
        let mut index = reader.seek_index(&on, false);
        assert_eq!(index.entries.len(), 300, "every sync sample of the lead track");
        reader.push_bytes(&file);
        let (mut found, mut steps) = (0u64, 0u64);
        while let Some(sample) = reader.next_sample() {
            let id = reader.last_index();
            let data = sample.payload.data();
            let keyed = reader.keyed(sample.track_index, id, sample.sync, data, false);
            let before = INDEX_STEPS.with(std::cell::Cell::get);
            reader.drop_false_keys(&mut index);
            steps += INDEX_STEPS.with(std::cell::Cell::get) - before;
            if sample.sync && keyed == (Keyed::Put { key: false }) {
                found += 1;
                assert_eq!(index, reader.seek_index(&on, false), "as a rebuild, {found} found");
            }
        }
        assert_eq!(found, 262 + 150, "the sync samples that are no IDR");
        assert_eq!(index.entries.len(), 38, "the IDRs of the lead track");
        // a rebuild for each walks every lead sync sample again, 138870 steps here
        assert!(steps <= 4 * found, "{steps} steps for {found} false keys");
        // 3 s is inside the group of the false key at 2.88 s, the IDR before is at 2.56 s and
        // the other track's at 1.92 s
        let key = index.keyframe(Timestamp(3_000_000_000)).unwrap();
        assert_eq!((key.time_ns, key.restart_ns), (2_560_000_000, 1_920_000_000));
    }

    /// A lead track of more sync samples than the index holds is indexed every few. Its false
    /// keys found leave their entries with none in their place, so the index is built again
    /// once a quarter of its keys or entries are gone, a few times over the whole file, and
    /// ends holding every true key as a rebuild does.
    #[cfg(feature = "mp4_mux")]
    #[test]
    fn a_thinned_index_is_built_again_a_few_times_and_keeps_the_true_keys() {
        let file = false_keyed_movie(40_000, &[(1, 48)], 0);
        let mut reader = Mp4Reader::new(&file).unwrap();
        let on = |_: usize| true;
        let mut index = reader.seek_index(&on, false);
        assert_eq!(index.entries.len(), 8000, "every fifth of the sync samples");
        reader.push_bytes(&file);
        let mut rebuilds = 0u32;
        while let Some(sample) = reader.next_sample() {
            let id = reader.last_index();
            reader.keyed(sample.track_index, id, sample.sync, sample.payload.data(), false);
            if reader.drop_false_keys(&mut index) == IndexDrop::Rebuild {
                index = reader.seek_index(&on, false);
                rebuilds += 1;
            }
        }
        assert_eq!(index.entries.len(), 834, "every IDR");
        assert_eq!(index, reader.seek_index(&on, false), "as a rebuild");
        // a quarter of the keys gone each time from 40000 to 8192, log 4/3 of 4.9 is 5.5
        assert_eq!(rebuilds, 6);
    }

    /// False keys found in the order that takes an entry out each time, as seeks to them would,
    /// build the index again at most once per 1024 of them beside the log 4/3 of its keys.
    #[cfg(feature = "mp4_mux")]
    // Test code.
    #[allow(clippy::disallowed_methods)]
    #[test]
    fn false_keys_that_are_each_an_entry_build_a_thinned_index_a_bounded_number_of_times() {
        let (frames, gop) = (40_000usize, 48usize);
        let file = false_keyed_movie(frames, &[(1, gop)], 0);
        let mut read = Mp4Reader::new(&file).unwrap();
        read.push_bytes(&file);
        let mut samples = Vec::new();
        while let Some(sample) = read.next_sample() {
            samples.push((read.last_index(), sample.payload.data().to_vec()));
        }
        let mut reader = Mp4Reader::new(&file).unwrap();
        let on = |_: usize| true;
        let mut index = reader.seek_index(&on, false);
        let (mut rebuilds, mut found) = (0u64, 0u64);
        let frame_of = |entry: &IndexEntry| (entry.time_ns / 40_000_000) as usize;
        while let Some(frame) =
            index.entries.iter().map(frame_of).find(|frame| !frame.is_multiple_of(gop))
        {
            let (id, data) = &samples[frame];
            reader.keyed(0, *id, true, data, false);
            found += 1;
            if reader.drop_false_keys(&mut index) == IndexDrop::Rebuild {
                index = reader.seek_index(&on, false);
                rebuilds += 1;
            }
        }
        assert_eq!(found, (frames - frames.div_ceil(gop)) as u64, "every false key");
        assert_eq!(index, reader.seek_index(&on, false), "as a rebuild");
        assert!(rebuilds <= 6 + found / 1024, "{rebuilds} rebuilds for {found} false keys");
    }

    /// A source that pushes the bytes it holds, `chunk` at a time.
    #[cfg(feature = "mp4_mux")]
    struct PushSrc(Vec<u8>, usize);

    /// A sink that takes what it is given and keeps none of it.
    #[cfg(feature = "mp4_mux")]
    struct Drain;

    #[cfg(feature = "mp4_mux")]
    static SRC_OFFERS: [profluens_core::format::OfferDesc; 1] =
        [profluens_core::format::OfferDesc::any("bytes")];
    #[cfg(feature = "mp4_mux")]
    static ANY: [profluens_core::format::OfferDesc; 1] =
        [profluens_core::format::OfferDesc::wildcard()];
    #[cfg(feature = "mp4_mux")]
    static SRC_PADS: [profluens_core::element::PadDesc; 1] =
        [profluens_core::element::PadDesc { name: "src", offers: &SRC_OFFERS }];
    #[cfg(feature = "mp4_mux")]
    static SINK_PADS: [profluens_core::element::PadDesc; 1] =
        [profluens_core::element::PadDesc { name: "sink", offers: &ANY }];

    #[cfg(feature = "mp4_mux")]
    const fn test_desc(
        name: &'static str,
        sinks: &'static [profluens_core::element::PadDesc],
        srcs: &'static [profluens_core::element::PadDesc],
        inputs: profluens_core::element::InputPolicy,
    ) -> profluens_core::element::ElementDesc {
        profluens_core::element::ElementDesc {
            name,
            sinks,
            srcs,
            props: &[],
            sched: profluens_core::element::SchedHint::Active,
            inputs,
            latency: profluens_core::element::LatencyDesc::NONE,
            make_default: None,
            io: false,
            couplings: &[],
        }
    }

    #[cfg(feature = "mp4_mux")]
    static PUSH_DESC: profluens_core::element::ElementDesc =
        test_desc("pushsrc", &[], &SRC_PADS, profluens_core::element::InputPolicy::None);
    #[cfg(feature = "mp4_mux")]
    static DRAIN_DESC: profluens_core::element::ElementDesc =
        test_desc("drain", &SINK_PADS, &[], profluens_core::element::InputPolicy::Any);

    #[cfg(feature = "mp4_mux")]
    impl profluens_core::element::Element for PushSrc {
        fn desc(&self) -> &'static profluens_core::element::ElementDesc {
            &PUSH_DESC
        }

        fn process(
            &mut self,
            ctx: &mut profluens_core::ctx::Ctx,
            _inputs: profluens_core::batch::Inputs<'_>,
        ) -> Result<profluens_core::element::Flow, profluens_core::error::Error> {
            if self.1 >= self.0.len() {
                return Ok(profluens_core::element::Flow::Eos);
            }
            let Some(mut buf) = ctx.try_alloc() else {
                return Ok(profluens_core::element::Flow::Ok);
            };
            let len = buf.memory.capacity().min(self.0.len() - self.1).min(512);
            buf.memory.as_mut_full()[..len].copy_from_slice(&self.0[self.1..self.1 + len]);
            buf.memory.set_len(len);
            ctx.out(profluens_core::id::SrcPad(0)).push(buf);
            self.1 += len;
            Ok(profluens_core::element::Flow::Ok)
        }
    }

    #[cfg(feature = "mp4_mux")]
    impl profluens_core::element::Element for Drain {
        fn desc(&self) -> &'static profluens_core::element::ElementDesc {
            &DRAIN_DESC
        }

        fn process(
            &mut self,
            _ctx: &mut profluens_core::ctx::Ctx,
            mut inputs: profluens_core::batch::Inputs<'_>,
        ) -> Result<profluens_core::element::Flow, profluens_core::error::Error> {
            while inputs.pop().is_some() {}
            Ok(profluens_core::element::Flow::Ok)
        }
    }

    /// A pushed run of `captions` over 2400 frames, 262 of its sync samples false keys. The
    /// index it published last, the entries and captions copied to publish false keys, and the
    /// times it left them out of the published index for now.
    #[cfg(feature = "mp4_mux")]
    fn pushed_run(captions: usize) -> (std::sync::Arc<Index>, u64, u64) {
        use profluens_core::id::{SinkPad, SrcPad};
        use std::sync::atomic::Ordering;
        let file = false_keyed_movie(2400, &[(8, 64)], captions);
        let mut pipeline = profluens_core::pipeline::Pipeline::new();
        let src = pipeline.add(PushSrc(file.clone(), 0));
        let demux = crate::mp4::element::Mp4Demux::new(file);
        let (copied, deferred) =
            (std::sync::Arc::clone(&demux.copied), std::sync::Arc::clone(&demux.deferred));
        let demux = pipeline.add(demux);
        pipeline.link(src.src(SrcPad(0)), demux.sink(crate::mp4::element::Mp4Demux::IN)).unwrap();
        for pad in pipeline.preroll().unwrap().srcs {
            let sink = pipeline.add(Drain);
            pipeline.link(pad.element.src(pad.pad), sink.sink(SinkPad(0))).unwrap();
        }
        pipeline.run().unwrap();
        let index = pipeline.index(demux).unwrap();
        assert_eq!(index.entries.len(), 38, "the IDRs, the false keys left");
        assert_eq!(index.captions.len(), captions);
        (index, copied.load(Ordering::Relaxed), deferred.load(Ordering::Relaxed))
    }

    /// A pushed run whose index and captions are many publishes the false keys it found once
    /// the samples read since pay for the copy, not each time it finds one.
    #[cfg(feature = "mp4_mux")]
    #[test]
    fn a_pushed_run_copies_the_index_by_the_samples_it_reads() {
        let captions = 20_000;
        let (_, copied, deferred) = pushed_run(captions);
        let (read, size) = ((2400 + captions) as u64, (38 + captions) as u64);
        // a copy for each false key found is 262 of up to 20038
        assert!(copied <= 4 * read + size, "{copied} copied for {read} samples read");
        assert!(deferred > 0, "the copy waited");
    }

    /// A pushed run of few captions publishes each false key it found at once, so a seek
    /// planned next lands on the true key before it.
    #[cfg(feature = "mp4_mux")]
    #[test]
    fn a_pushed_run_of_a_small_index_publishes_its_false_keys_at_once() {
        let (index, copied, deferred) = pushed_run(100);
        assert_eq!(deferred, 0, "never left out of the published index");
        assert!(copied > 0, "the false keys were published");
        // 2.96 s is inside the group of the false key at 2.88 s, the IDR before is at 2.56 s
        let key = index.keyframe(Timestamp(2_960_000_000)).unwrap();
        assert_eq!(key.time_ns, 2_560_000_000);
    }

    /// False keys found in any order, as seeks back find them, leave the index as a rebuild
    /// would.
    #[cfg(feature = "mp4_mux")]
    // Test code.
    #[allow(clippy::disallowed_methods)]
    #[test]
    fn false_keys_found_out_of_order_leave_the_index_as_a_rebuild() {
        let file = false_keyed_movie(960, &[(8, 64), (12, 48)], 0);
        let mut read = Mp4Reader::new(&file).unwrap();
        read.push_bytes(&file);
        let mut syncs = Vec::new();
        while let Some(sample) = read.next_sample() {
            if sample.sync {
                syncs.push((sample.track_index, read.last_index(), sample.payload.data().to_vec()));
            }
        }
        let mut reader = Mp4Reader::new(&file).unwrap();
        let on = |_: usize| true;
        let mut index = reader.seek_index(&on, false);
        let mut state = 0x9e37_79b9_u32;
        for round in 0..syncs.len() {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let at = (state >> 8) as usize % syncs.len();
            let (track, id, data) = syncs.swap_remove(at);
            reader.keyed(track, id, true, &data, false);
            reader.drop_false_keys(&mut index);
            assert_eq!(index, reader.seek_index(&on, false), "as a rebuild, round {round}");
        }
    }

    /// A fragmented fixture, three groups of pictures in a fragment each and an `mfra` at the end.
    // Test code.
    #[allow(clippy::disallowed_methods)]
    fn frag_av() -> Vec<u8> {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        std::fs::read(root.join("tests/fixtures/mp4/frag/frag_av.mp4")).unwrap()
    }

    fn walk_all(reader: &mut Mp4Reader, bytes: &[u8]) {
        for piece in bytes.chunks(4096) {
            reader.push_bytes(piece);
            while reader.next_sample().is_some() {}
        }
    }

    /// With neither a `sidx` nor an `mfra` the index holds the first fragment and states the
    /// stretch past it unread. Each fragment the walk reads on from the start joins it as the
    /// `mfra` lists it, the stretch past the last stays unread.
    #[test]
    fn a_fragment_list_unknown_grows_by_the_fragments_walked_from_the_start() {
        let file = frag_av();
        let on = |_: usize| true;
        let mfra = &file[file.len() - frag::mfra_size(&file).unwrap() as usize..];
        let listed = Mp4Reader::indexed(&file, mfra).unwrap().seek_index(&on, false);
        assert_eq!((listed.complete, listed.entries.len()), (true, 3), "the mfra lists them");
        let mut reader = Mp4Reader::new(&file).unwrap();
        let first = reader.seek_index(&on, false);
        assert_eq!((first.complete, first.entries.len()), (false, 1));
        assert_eq!(first.keyframe(Timestamp(2_500_000_000)), None, "past the first unknown");
        walk_all(&mut reader, &file);
        let walked = reader.seek_index(&on, false);
        assert_eq!((walked.complete, &walked.entries), (false, &listed.entries));
        assert_eq!(walked.keyframe(Timestamp(1_500_000_000)), listed.entries.get(1));
    }

    /// A walk that starts past the last fragment listed reads on behind a stretch not read, the
    /// fragments it reads stay out of the index until a walk reaches them from the list.
    #[test]
    fn fragments_walked_behind_a_stretch_not_read_stay_out_of_the_index() {
        let file = frag_av();
        let on = |_: usize| true;
        let mfra = &file[file.len() - frag::mfra_size(&file).unwrap() as usize..];
        let listed = Mp4Reader::indexed(&file, mfra).unwrap().seek_index(&on, false);
        let second = listed.entries[1];
        let mut reader = Mp4Reader::new(&file).unwrap();
        reader.seek_stream(second.byte, Some(second.time_ns), second.time_ns);
        walk_all(&mut reader, &file[second.byte as usize..]);
        assert_eq!(reader.seek_index(&on, false).entries.len(), 1, "behind a gap");
        reader.reset_stream();
        walk_all(&mut reader, &file);
        assert_eq!(reader.seek_index(&on, false).entries, listed.entries, "from the start");
    }

    /// An `mdat` ahead of the first `moof` may be its data until that is read. One without an octet
    /// is not, and none is behind a walk that found the data of the first behind it.
    // Test code.
    #[allow(clippy::disallowed_methods)]
    #[test]
    fn an_mdat_no_fragment_has_costs_a_restart_nothing_once_the_first_is_read() {
        let file = frag_av();
        let on = |_: usize| true;
        let size = frag::mfra_size(&file).unwrap() as usize;
        let mfra = &file[file.len() - size..];
        let listed = Mp4Reader::indexed(&file, mfra).unwrap().seek_index(&on, false);
        let first = listed.entries[0].byte as usize;
        for stray in [0usize, 5000] {
            let mdat =
                [&(8 + stray as u32).to_be_bytes()[..], b"mdat", &vec![0x5A; stray]].concat();
            let mut behind = file[first..].to_vec();
            for entry in &listed.entries {
                let place = (entry.byte as u32).to_be_bytes();
                let moved = (entry.byte as u32 + mdat.len() as u32).to_be_bytes();
                // each track lists it, and each run counts from it
                while let Some(at) = behind.windows(4).position(|word| word == place) {
                    behind[at..at + 4].copy_from_slice(&moved);
                }
            }
            let (head, mfra) = (&file[..first], &behind[behind.len() - size..]);
            let whole = [head, &mdat[..], &behind[..]].concat();
            let mut reader = Mp4Reader::indexed(head, mfra).unwrap();
            // how far past the first `moof` each restarts, the first may from the `moov` on
            let restarts = |index: &Index, first: usize| -> Vec<u64> {
                let past = |entry: &IndexEntry| entry.restart.saturating_sub(first as u64);
                index.entries.iter().map(past).collect()
            };
            let (want, first_at) = (restarts(&listed, first), first + mdat.len());
            let before = restarts(&reader.seek_index(&on, false), first_at);
            assert_eq!(before == want, stray == 0, "{stray} octets, {before:?} {want:?}");
            walk_all(&mut reader, &whole[..first_at + 40_000]);
            assert_eq!(
                restarts(&reader.seek_index(&on, false), first_at),
                want,
                "{stray} octets, read"
            );
        }
    }

    /// Two `mdat` ahead of their `moof` are kept as one up to the bound, past it the last alone,
    /// and none that is larger itself. The sizes are only stated here.
    #[test]
    fn an_mdat_past_the_bound_with_the_one_before_is_kept_alone() {
        const HALF: u64 = KEPT_MAX / 2;
        // the header of each counts, the walk is past the head
        for (sizes, want) in [
            ([HALF, HALF], Some(0)),
            ([HALF, HALF + 1], Some(1)),
            ([HALF, KEPT_MAX], Some(1)),
            ([HALF, KEPT_MAX + 1], None),
        ] {
            let mut reader = Mp4Reader::new(&frag_av()).unwrap();
            let first = 1 << 20;
            let places = [first, first + sizes[0]];
            for (at, size) in places.into_iter().zip(sizes) {
                reader.enter_mdat(at, (at + 8, at + size));
            }
            let kept = reader.walk.as_ref().unwrap().kept.as_ref();
            let held = kept.map(|kept| (kept.at, kept.mdat));
            let end = places[1] + sizes[1];
            let want = want.map(|nth: usize| (places[nth], (places[nth] + 8, end)));
            assert_eq!(held, want, "{sizes:?}");
            assert_eq!(reader.floor, want.map_or(SHUT, |(_, mdat)| mdat.0), "{sizes:?}");
        }
    }

    /// What is copied out of small chunks lies in pieces that double up to 1 MiB, full but the
    /// last.
    // Test code.
    #[allow(clippy::disallowed_methods)]
    #[test]
    fn small_chunks_are_gathered_in_full_pieces() {
        const PUSHED: usize = RETAIN_MIN;
        const MIB: usize = 1 << 20;
        let mut reader = Mp4Reader::new(&frag_av()).unwrap();
        reader.floor = 0;
        let mut expected = Vec::new();
        for n in 0..7 * MIB / 2 / PUSHED {
            let data = vec![n as u8; PUSHED];
            reader.push(profluens_sim::corrupt::harness::input_buffer(&data).memory);
            reader.gather_from(0);
            expected.extend(data);
        }
        let sizes: Vec<usize> = reader.chunks.iter().map(Chunk::len).collect();
        // the first is of two chunks
        let doubled = [2, 3, 6, 12, 24, 48, 96, 192].map(|chunks| chunks * PUSHED);
        assert_eq!(sizes, [&doubled[..], &[MIB, MIB, PUSHED]].concat());
        let room = |chunk: &Chunk| match chunk {
            Chunk::Owned(piece) => piece.capacity(),
            Chunk::Retained(_) => 0,
        };
        let held: usize = reader.chunks.iter().map(room).sum();
        assert!(held <= expected.len() + MIB, "{held} octets for {}", expected.len());
        let whole: Vec<u8> = reader.chunks.iter().flat_map(|chunk| chunk.data().to_vec()).collect();
        assert!(whole == expected, "the octets in turn");
    }

    /// The walk from the start knows the decode times its fragments leave out, one behind a
    /// restart in the middle does not.
    #[test]
    fn a_fragment_without_a_decode_time_restarts_a_walk_that_came_by_it_from_the_start() {
        let mut file = frag_av();
        let on = |_: usize| true;
        let mut timed = Mp4Reader::new(&file).unwrap();
        walk_all(&mut timed, &file);
        let second = timed.seek_index(&on, false).entries[1];
        while let Some(at) = file.windows(4).position(|w| w == b"tfdt") {
            file[at..at + 4].copy_from_slice(b"free");
        }
        let mut reader = Mp4Reader::new(&file).unwrap();
        let first = reader.seek_index(&on, false);
        reader.seek_stream(second.byte, Some(second.time_ns), second.time_ns);
        walk_all(&mut reader, &file[second.byte as usize..]);
        assert_eq!(reader.seek_index(&on, false), first, "behind a gap");
        reader.reset_stream();
        walk_all(&mut reader, &file);
        assert_eq!(reader.seek_index(&on, false), timed.seek_index(&on, false));
    }

    /// The word before the count is of the version, a box of another group or cut short is none.
    #[test]
    fn a_rap_group_is_read_in_each_version_of_its_boxes() {
        let boxed = |kind: &[u8; 4], version: u8, words: &[u32]| {
            let words: Vec<u8> = words.iter().flat_map(|word| word.to_be_bytes()).collect();
            let size = (12 + words.len()) as u32;
            [&size.to_be_bytes()[..], kind, &[version, 0, 0, 0], &words].concat()
        };
        let (rap, roll) = (u32::from_be_bytes(*b"rap "), u32::from_be_bytes(*b"roll"));
        let read = |boxes: &[Vec<u8>]| {
            let stbl = boxes.concat();
            rap_group(&stbl).map(|group| (group.rows == [[0, 0, 0, 5, 0, 0, 0, 1]], group.entries))
        };
        let descriptions = [
            boxed(b"sgpd", 0, &[rap, 3]),
            boxed(b"sgpd", 1, &[rap, 1, 3]),
            boxed(b"sgpd", 2, &[rap, 1, 0, 3]),
        ];
        let other = boxed(b"sbgp", 0, &[roll, 1, 9, 9]);
        for description in descriptions {
            for rows in [boxed(b"sbgp", 0, &[rap, 1, 5, 1]), boxed(b"sbgp", 1, &[rap, 7, 1, 5, 1])]
            {
                let found = read(&[other.clone(), description.clone(), rows]);
                assert_eq!(found, Some((true, 3)));
            }
        }
        let description = boxed(b"sgpd", 1, &[rap, 1, 3]);
        let hostile = boxed(b"sbgp", 0, &[rap, u32::MAX, 5, 1, 6]);
        assert_eq!(read(&[description.clone(), hostile]), Some((true, 3)), "the rows it holds");
        assert_eq!(read(&[description.clone(), other]), None);
        assert_eq!(read(&[description.clone(), boxed(b"sbgp", 0, &[])]), None);
        assert_eq!(read(&[description, vec![0, 0, 0, 3, 1, 1, 1, 1]]), None, "malformed behind");
    }

    /// `iTunSMPB` gapless end applies only when at most one edit presents media, not when an edit
    /// list inserts an empty gap between presenting segments.
    #[test]
    fn gapless_end_skips_tracks_with_multiple_presenting_edits() {
        let box_bytes = |kind: &[u8; 4], body: &[u8]| {
            let mut out = Vec::with_capacity(body.len() + 8);
            out.extend_from_slice(&((body.len() as u32) + 8).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(body);
            out
        };
        let full_box = |kind: &[u8; 4], version: u8, flags: u32, body: &[u8]| {
            let mut full = Vec::with_capacity(body.len() + 4);
            full.push(version);
            full.extend_from_slice(&flags.to_be_bytes()[1..]);
            full.extend_from_slice(body);
            box_bytes(kind, &full)
        };
        let put_matrix = |out: &mut Vec<u8>| {
            for value in [0x0001_0000_u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
                out.extend_from_slice(&value.to_be_bytes());
            }
        };
        let build_head = |edits: &[(u32, i32)]| {
            let mut mvhd_body = Vec::new();
            for value in [0_u32, 0, 1000, 15_000, 0x0001_0000] {
                mvhd_body.extend_from_slice(&value.to_be_bytes());
            }
            mvhd_body.extend_from_slice(&0x0100_u16.to_be_bytes());
            mvhd_body.extend_from_slice(&[0_u8; 10]);
            put_matrix(&mut mvhd_body);
            mvhd_body.extend_from_slice(&[0_u8; 24]);
            mvhd_body.extend_from_slice(&2_u32.to_be_bytes());
            let mvhd = full_box(b"mvhd", 0, 0, &mvhd_body);

            let mut tkhd_body = Vec::new();
            for value in [0_u32, 0, 1, 0, 15_000] {
                tkhd_body.extend_from_slice(&value.to_be_bytes());
            }
            tkhd_body.extend_from_slice(&[0_u8; 8]);
            tkhd_body.extend_from_slice(&[0_u8; 4]);
            tkhd_body.extend_from_slice(&0x0100_u16.to_be_bytes());
            tkhd_body.extend_from_slice(&0_u16.to_be_bytes());
            put_matrix(&mut tkhd_body);
            tkhd_body.extend_from_slice(&[0_u8; 8]);
            let tkhd = full_box(b"tkhd", 0, 1, &tkhd_body);

            let mut mdhd_body = Vec::new();
            for value in [0_u32, 0, 48_000, 480_000] {
                mdhd_body.extend_from_slice(&value.to_be_bytes());
            }
            mdhd_body.extend_from_slice(&0x55C4_u16.to_be_bytes());
            mdhd_body.extend_from_slice(&0_u16.to_be_bytes());
            let mdhd = full_box(b"mdhd", 0, 0, &mdhd_body);

            let mut hdlr_body = vec![0_u8; 4];
            hdlr_body.extend_from_slice(b"soun");
            hdlr_body.extend_from_slice(&[0_u8; 12]);
            hdlr_body.extend_from_slice(b"SoundHandler\0");
            let hdlr = full_box(b"hdlr", 0, 0, &hdlr_body);

            let mut dec_cfg = vec![0x40, 0x15, 0, 0, 0];
            dec_cfg.extend_from_slice(&[0_u8; 8]);
            dec_cfg.extend_from_slice(&[0x05, 0x02, 0x11, 0x90]);
            let mut esds_desc = vec![0x03, (3 + 2 + dec_cfg.len() + 3) as u8, 0, 0, 0];
            esds_desc.extend_from_slice(&[0x04, dec_cfg.len() as u8]);
            esds_desc.extend_from_slice(&dec_cfg);
            esds_desc.extend_from_slice(&[0x06, 0x01, 0x02]);
            let esds = full_box(b"esds", 0, 0, &esds_desc);

            let mut mp4a_body = vec![0_u8; 6];
            mp4a_body.extend_from_slice(&1_u16.to_be_bytes());
            mp4a_body.extend_from_slice(&[0_u8; 8]);
            mp4a_body.extend_from_slice(&2_u16.to_be_bytes());
            mp4a_body.extend_from_slice(&16_u16.to_be_bytes());
            mp4a_body.extend_from_slice(&[0_u8; 4]);
            mp4a_body.extend_from_slice(&(48_000_u32 << 16).to_be_bytes());
            mp4a_body.extend_from_slice(&esds);
            let mp4a = box_bytes(b"mp4a", &mp4a_body);
            let mut stsd_body = 1_u32.to_be_bytes().to_vec();
            stsd_body.extend_from_slice(&mp4a);
            let stsd = full_box(b"stsd", 0, 0, &stsd_body);

            let mut stts_body = Vec::new();
            for value in [1_u32, 10, 48_000] {
                stts_body.extend_from_slice(&value.to_be_bytes());
            }
            let stts = full_box(b"stts", 0, 0, &stts_body);
            let mut stsz_body = Vec::new();
            for value in [4_u32, 10] {
                stsz_body.extend_from_slice(&value.to_be_bytes());
            }
            let stsz = full_box(b"stsz", 0, 0, &stsz_body);
            let mut stsc_body = Vec::new();
            for value in [1_u32, 1, 10, 1] {
                stsc_body.extend_from_slice(&value.to_be_bytes());
            }
            let stsc = full_box(b"stsc", 0, 0, &stsc_body);
            let stco_at = |offset: u32| {
                let mut stco_body = 1_u32.to_be_bytes().to_vec();
                stco_body.extend_from_slice(&offset.to_be_bytes());
                full_box(b"stco", 0, 0, &stco_body)
            };

            let mut elst_body = (edits.len() as u32).to_be_bytes().to_vec();
            for &(seg_dur, media_time) in edits {
                elst_body.extend_from_slice(&seg_dur.to_be_bytes());
                elst_body.extend_from_slice(&media_time.to_be_bytes());
                elst_body.extend_from_slice(&0x0001_0000_i32.to_be_bytes());
            }
            let edts = if edits.is_empty() {
                Vec::new()
            } else {
                box_bytes(b"edts", &full_box(b"elst", 0, 0, &elst_body))
            };

            let build_moov = |offset: u32| {
                let stco = stco_at(offset);
                let stbl = box_bytes(
                    b"stbl",
                    &[stsd.clone(), stts.clone(), stsz.clone(), stsc.clone(), stco].concat(),
                );
                let minf = box_bytes(b"minf", &stbl);
                let mdia = box_bytes(b"mdia", &[mdhd.clone(), hdlr.clone(), minf].concat());
                let trak = box_bytes(b"trak", &[tkhd.clone(), edts.clone(), mdia].concat());
                box_bytes(b"moov", &[mvhd.clone(), trak].concat())
            };

            let mut ftyp_body = b"isom".to_vec();
            ftyp_body.extend_from_slice(&0_u32.to_be_bytes());
            ftyp_body.extend_from_slice(b"isomiso2mp41");
            let ftyp = box_bytes(b"ftyp", &ftyp_body);
            let chunk_offset = (ftyp.len() + build_moov(0).len() + 8) as u32;
            let moov = build_moov(chunk_offset);
            let mdat = box_bytes(b"mdat", &[0_u8; 40]);
            [ftyp, moov, mdat].concat()
        };

        // Multiple presenting edits with an empty edit in the middle must not take iTunSMPB end.
        let edited = build_head(&[(1000, 0), (5000, -1), (0, 48_000)]);
        let mut tracks = Tables::tracks_of(&edited).expect("edited tracks");
        gapless_end(&mut tracks, 0, 480_000);
        assert_eq!(tracks[0].audio_end_ns, 0);

        // A single open edit starting at media 0 (with a leading empty edit) still applies
        // iTunSMPB.
        let single = build_head(&[(2000, -1), (0, 0)]);
        let mut tracks = Tables::tracks_of(&single).expect("single edit tracks");
        gapless_end(&mut tracks, 0, 480_000);
        assert_eq!(tracks[0].audio_end_ns, 12_000_000_000);
    }

    /// Repeating an identical init segment leaves `next_dts` untouched so a later fragment
    /// without `tfdt` continues the timeline; a changed init segment still resets `next_dts`.
    #[test]
    fn identical_init_segment_preserves_next_dts() {
        let box_bytes = |kind: &[u8; 4], body: &[u8]| {
            let mut out = Vec::with_capacity(body.len() + 8);
            out.extend_from_slice(&((body.len() + 8) as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(body);
            out
        };
        let full_box = |kind: &[u8; 4], version: u8, flags: u32, body: &[u8]| {
            let mut full = Vec::with_capacity(body.len() + 4);
            full.push(version);
            full.extend_from_slice(&flags.to_be_bytes()[1..]);
            full.extend_from_slice(body);
            box_bytes(kind, &full)
        };
        let build_init = |timescale: u32| {
            let sps = [
                0x67, 0x42, 0xC0, 0x1F, 0xD9, 0x00, 0xA0, 0x2F, 0x96, 0x10, 0x00, 0x00, 0x03, 0x00,
                0x10, 0x00, 0x00, 0x03, 0x03, 0x20, 0xF1, 0x22, 0x6A,
            ];
            let pps = [0x68, 0xCE, 0x06, 0xE2];
            let mut avcc_body = vec![1, 0x42, 0xC0, 0x1F, 0xFF, 0xE1];
            avcc_body.extend_from_slice(&(sps.len() as u16).to_be_bytes());
            avcc_body.extend_from_slice(&sps);
            avcc_body.push(1);
            avcc_body.extend_from_slice(&(pps.len() as u16).to_be_bytes());
            avcc_body.extend_from_slice(&pps);
            let avcc = box_bytes(b"avcC", &avcc_body);

            let mut avc1_body = vec![0u8; 78];
            avc1_body[6..8].copy_from_slice(&1u16.to_be_bytes());
            avc1_body[24..26].copy_from_slice(&16u16.to_be_bytes());
            avc1_body[26..28].copy_from_slice(&16u16.to_be_bytes());
            avc1_body[28..32].copy_from_slice(&0x0048_0000u32.to_be_bytes());
            avc1_body[32..36].copy_from_slice(&0x0048_0000u32.to_be_bytes());
            avc1_body[40..42].copy_from_slice(&1u16.to_be_bytes());
            avc1_body[74..76].copy_from_slice(&0x0018u16.to_be_bytes());
            avc1_body[76..78].copy_from_slice(&0xFFFFu16.to_be_bytes());
            avc1_body.extend_from_slice(&avcc);
            let avc1 = box_bytes(b"avc1", &avc1_body);

            let mut stsd_body = 1u32.to_be_bytes().to_vec();
            stsd_body.extend_from_slice(&avc1);
            let stsd = full_box(b"stsd", 0, 0, &stsd_body);
            let minf = box_bytes(b"minf", &box_bytes(b"stbl", &stsd));

            let mut mdhd_body = Vec::new();
            for value in [0u32, 0, timescale, 0] {
                mdhd_body.extend_from_slice(&value.to_be_bytes());
            }
            mdhd_body.extend_from_slice(&[0u8; 4]);
            let mdhd = full_box(b"mdhd", 0, 0, &mdhd_body);
            let trak = box_bytes(b"trak", &box_bytes(b"mdia", &[mdhd, minf].concat()));

            let mut trex_body = Vec::new();
            for value in [1u32, 1, 100, 1, 0] {
                trex_body.extend_from_slice(&value.to_be_bytes());
            }
            let mvex = box_bytes(b"mvex", &full_box(b"trex", 0, 0, &trex_body));
            let moov = box_bytes(b"moov", &[trak, mvex].concat());

            let mut ftyp_body = b"isom".to_vec();
            ftyp_body.extend_from_slice(&0u32.to_be_bytes());
            ftyp_body.extend_from_slice(b"isomiso2avc1");
            [box_bytes(b"ftyp", &ftyp_body), moov].concat()
        };
        let build_fragment = |sequence: u32, decode_time: Option<u64>| {
            let build_moof = |data_offset: i32| {
                let mfhd = full_box(b"mfhd", 0, 0, &sequence.to_be_bytes());
                let tfhd = full_box(b"tfhd", 0, 0x02_0000, &1u32.to_be_bytes());
                let mut traf_body = tfhd;
                if let Some(time) = decode_time {
                    traf_body.extend_from_slice(&full_box(b"tfdt", 1, 0, &time.to_be_bytes()));
                }
                let mut trun_body = Vec::new();
                trun_body.extend_from_slice(&1u32.to_be_bytes());
                trun_body.extend_from_slice(&data_offset.to_be_bytes());
                trun_body.extend_from_slice(&100u32.to_be_bytes());
                trun_body.extend_from_slice(&1u32.to_be_bytes());
                traf_body.extend_from_slice(&full_box(b"trun", 0, 0x00_0301, &trun_body));
                box_bytes(b"moof", &[mfhd, box_bytes(b"traf", &traf_body)].concat())
            };
            let offset = (build_moof(0).len() + 8) as i32;
            [build_moof(offset), box_bytes(b"mdat", &[0u8])].concat()
        };

        let init = build_init(1000);
        let mut reader = Mp4Reader::new(&init).expect("init resolves");
        reader.push_bytes(&init);
        reader.push_bytes(&build_fragment(1, Some(1000)));
        assert_eq!(reader.next_sample().expect("first sample").dts, 1000);

        // Identical init keeps next_dts = 1100.
        reader.push_bytes(&init);
        reader.push_bytes(&build_fragment(2, None));
        assert_eq!(reader.next_sample().expect("second sample").dts, 1100);
        assert_eq!(reader.init_epoch(), 0);

        // A changed init (new timescale) resets next_dts to 0.
        reader.push_bytes(&build_init(2000));
        reader.push_bytes(&build_fragment(3, None));
        assert_eq!(reader.next_sample().expect("third sample").dts, 0);
        assert_eq!(reader.init_epoch(), 1);
    }
}
