mod at;
mod avi;
mod bare;
mod batch;
mod es;
mod flv;
mod layout;
mod mkv;
mod mp4;
mod ogg;
#[doc(hidden)]
pub mod parts;
#[cfg(feature = "pipeline")]
pub mod pipeline;
mod plus;
mod ps;
pub mod sniff;
mod sps;
mod ts;
mod unnamed;
mod wav;

use std::fmt;
use std::ops::Range;
use std::sync::Arc;

pub use at::OpenAt;
pub use batch::{BatchError, OpenBatch, Reads};
pub use profluens_video::Crop;
use profluens_video::color::{HdrStatic, StreamColor};
pub use sniff::Kind;
use sniff::{AviHeadError, MkvHeadError, Mp4HeadError};

/// What an open reads past the tracks. A Matroska VP9 track whose CodecPrivate leaves out its depth
/// or chroma has its first block read for them whatever is asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Want {
    /// The Matroska Cues, the AVI idx1 and the MP4 sample tables, for demuxers that then read
    /// or fold none.
    pub index: bool,
    /// The tags, pictures and chapters, for `profluens_tags::of` and
    /// `profluens_tags::item::chapters`. An MP4's QuickTime chapter track, up to a read a title,
    /// only with [`Want::chapters`] too.
    pub meta: bool,
    /// Chapters alone when [`Want::meta`] is false. Matroska reads Chapters (and Tags when
    /// Chapters exist, for UID-targeted chapter titles) without Attachments, MP4 reads any
    /// QuickTime chapter track and retains the `moov` span, and Ogg/FLAC keep Vorbis comments
    /// for `profluens_tags::chapters`. Ordinary tags and cover art stay out of the open's
    /// [`Meta`].
    pub chapters: bool,
    /// The first key unit of each video track, for [`TrackDesc::hdr10plus`]. Tracks that
    /// explicitly declare non-PQ transfer or non-BT.2020 primaries are skipped without reading
    /// media bytes.
    pub hdr10plus: bool,
}

impl Want {
    pub const ALL: Want = Want { index: true, meta: true, chapters: true, hdr10plus: true };
    pub const TRACKS: Want = Want { index: false, meta: false, chapters: false, hdr10plus: false };
    /// Everything playback needs (index, chapters, HDR10+ on HDR tracks) without tags or cover art.
    pub const PLAYBACK: Want = Want { index: true, meta: false, chapters: true, hdr10plus: true };
}

/// The most an open reads of each part.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caps {
    /// The first read, the sniff and every head that fits in it come from it.
    pub window: usize,
    /// A Matroska head past it once Tracks is read ends before the element that crosses it, as it
    /// ends before the Attachments however large, an AVI head is refused.
    pub max_head: u64,
    /// Matroska Cues past it are not read.
    pub max_cues: u64,
    /// A Matroska Tags element past it is left out, an Ogg comment packet grows the head to it,
    /// the chunks behind a WAV file's data are read to it.
    pub max_tags: u64,
    /// A larger attached picture is left out.
    pub max_picture: u64,
    /// The bytes of all Matroska attached pictures together, the covers kept first and the
    /// others past it left out. The image data read stays within twice it. Only the Matroska
    /// Attachments walk reads it, MP4, FLAC and ID3 pictures are not counted against it.
    pub max_picture_total: u64,
    /// Matroska Cues and Tags in the last this many bytes of the file come in one read.
    pub max_tail: u64,
    /// An MP4 opened for its tracks alone ([`Want::TRACKS`]) is read without its sample tables.
    /// [`Opened::head`] is then a `moov` rebuilt for describing, not one a demuxer starts from, a
    /// track's bitrate is known only where its entry or a constant sample size states it, and its
    /// frame duration is that of the first `stts` runs. The delay of audio without priming behind
    /// an edit is 0, unknown, where its tables were not held, and a video without an edit list
    /// lasts what its `mdhd` states, up to its first composition offsets short.
    pub sparse_moov: bool,
}

impl Default for Caps {
    fn default() -> Self {
        Caps {
            window: 256 << 10,
            max_head: 64 << 20,
            max_cues: 32 << 20,
            max_tags: 4 << 20,
            max_picture: 16 << 20,
            max_picture_total: 32 << 20,
            max_tail: 4 << 20,
            sparse_moov: false,
        }
    }
}

/// Bytes of [`Opened::arena`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Span {
    pub at: u32,
    pub len: u32,
}

impl Span {
    pub fn range(self) -> Range<usize> {
        self.at as usize..self.at as usize + self.len as usize
    }

    pub fn is_empty(self) -> bool {
        self.len == 0
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TrackKind {
    Video,
    Audio,
    Text,
    #[default]
    Other,
}

/// How a video track's pictures sample chroma, H.264 and H.265 `chroma_format_idc`, AV1's
/// subsampling.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Chroma {
    #[default]
    Unknown,
    /// Luma alone, 4:0:0.
    Mono,
    C420,
    C422,
    C444,
}

impl Chroma {
    /// From an H.264 or H.265 `chroma_format_idc`.
    pub fn from_idc(idc: u32) -> Chroma {
        match idc {
            0 => Chroma::Mono,
            1 => Chroma::C420,
            2 => Chroma::C422,
            3 => Chroma::C444,
            _ => Chroma::Unknown,
        }
    }
}

/// A track as its container states it, the bitstream filling in what the container leaves out.
/// Zero is unknown for every number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrackDesc {
    /// The container's number, the Matroska TrackNumber, the MP4 track_ID, the AVI stream
    /// ordinal plus one, the Ogg bos ordinal plus one, FLV 1 for video and 2 for audio, 1 for a
    /// bare file.
    pub id: u32,
    /// What the demuxer names it by, the Ogg serial, the AVI stream ordinal, else the id.
    pub stream: u32,
    pub kind: TrackKind,
    /// The family the demuxer sends it as.
    pub family: &'static str,
    /// The codec head, Annex B parameter sets for H.264 and H.265, OpusHead for Opus.
    pub head: Span,
    pub language: Span,
    pub title: Span,
    pub default: bool,
    pub forced: bool,
    pub channels: u16,
    /// A Matroska track's that states 0 from its first block, 0 where that tells none.
    pub rate: u32,
    /// Bits a sample. A Matroska VP9 track's from its first block where its CodecPrivate states
    /// none, 0 where that is no plain keyframe.
    pub depth: u8,
    pub width: u32,
    pub height: u32,
    /// What Matroska has cut off the `width` by `height` picture before it is shown, bars as a
    /// rule. The demuxer and the decoder leave it on, who shows the picture cuts it.
    pub crop: Crop,
    /// Pixel aspect ratio, 1 to 1 where the container states none.
    pub par: (u32, u32),
    /// Degrees clockwise the picture turns to stand upright.
    pub rotation: u16,
    /// A frame's duration, the Matroska DefaultDuration or the AVI sample duration.
    pub frame_ns: u64,
    /// Bits a second the container states or its sizes tell.
    pub bitrate: u64,
    /// The stamps run this far ahead of presentation, CodecDelay, pre-skip or the edit's priming.
    pub delay_ns: u64,
    /// Decode this much before a seek target.
    pub seek_preroll_ns: u64,
    pub colour: StreamColor,
    /// What the head's SPS, AV1 config or VP9 stream header states.
    pub chroma: Chroma,
    /// The speakers of an audio track as its head or a FLAC's comment states them, a WAVE
    /// `dwChannelMask` bit each (`profluens_audio::layout`), as many as its channels.
    pub layout: u64,
    /// The layer of an `mp3` track, 1 to 3, by its frames where the container leaves that to them.
    /// 0 where none is stated, as an MP4 `esds` names MPEG audio alone.
    pub mpeg_layer: u8,
    /// The times in the text of its cues count from the start of the cue, as a Matroska
    /// `S_TEXT/WEBVTT` track has them. False for any other, WebM's `D_WEBVTT` too.
    pub cue_relative: bool,
    /// The NAL length prefix size of the stored units, 0 for Annex B or codecs without NALs.
    pub nal_length: u8,
    /// Its units are PES payloads a frame may lie across, a parser frames them. The program
    /// stream and transport stream demuxers hand every audio stream so but ADTS AAC and PCM.
    pub unframed: bool,
    pub duration_ns: u64,
    /// Where an audio track's real audio ends on the clock of its unit stamps less `delay_ns`,
    /// the decoded frames past it padding. An MP4's last edit, else its iTunSMPB, an MP3's LAME
    /// tag, an Ogg Opus or Vorbis stream's last granule. 0 where the container states none.
    pub audio_end_ns: u64,
    /// Where the track's first unit carries an HDR10+ T.35 message, an MP4's first sync sample,
    /// a Matroska track's first block, HDR10+ riding every picture. None unless
    /// [`Want::hdr10plus`] asks, and for AVI, FLV, Ogg, program streams, bare files and
    /// fragmented MP4.
    pub hdr10plus: Hdr10Plus,
}

/// Where a track's HDR10+ rides, the stream itself first when both carry it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Hdr10Plus {
    #[default]
    None,
    /// In the coded units, an SEI or an AV1 metadata OBU, so a copy of the units keeps it.
    Stream,
    /// In a Matroska BlockAdditional alone, the demuxer hands it on as the unit's side data.
    Addition,
}

impl Hdr10Plus {
    pub fn present(self) -> bool {
        self != Hdr10Plus::None
    }
}

impl TrackDesc {
    /// A track of a transport or program stream, its units as the demuxer hands them.
    fn of_pes(id: u32, kind: TrackKind, family: &'static str) -> TrackDesc {
        let mut t = TrackDesc::new(id, kind, family);
        t.unframed = kind == TrackKind::Audio
            && family != "aac"
            && family != profluens_audio::format::FAMILY;
        t
    }

    fn new(id: u32, kind: TrackKind, family: &'static str) -> TrackDesc {
        TrackDesc {
            id,
            stream: id,
            kind,
            family,
            head: Span::default(),
            language: Span::default(),
            title: Span::default(),
            default: false,
            forced: false,
            channels: 0,
            rate: 0,
            depth: 0,
            width: 0,
            height: 0,
            crop: Crop::default(),
            // nothing stated yet, `Desc::push` makes it square when nothing does
            par: (0, 0),
            rotation: 0,
            frame_ns: 0,
            bitrate: 0,
            delay_ns: 0,
            seek_preroll_ns: 0,
            colour: StreamColor::default(),
            chroma: Chroma::Unknown,
            layout: 0,
            mpeg_layer: 0,
            cue_relative: false,
            nal_length: 0,
            unframed: false,
            duration_ns: 0,
            audio_end_ns: 0,
            hdr10plus: Hdr10Plus::None,
        }
    }
}

/// Why a track has no [`TrackDesc`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkipWhy {
    /// Its codec head does not parse.
    BadHead,
    /// Its number is past `u32`.
    TooLarge,
    /// The container names a codec no demuxer sends.
    NoFamily,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Skipped {
    pub id: u64,
    pub family: &'static str,
    pub why: SkipWhy,
}

/// What each run's demuxer takes instead of reading it again, the parsed Matroska head with its
/// Cues, the AVI index, a bare file's head or the MP4 sample tables. `pipeline::demuxer` reads it.
#[derive(Clone, Debug, Default)]
pub struct Index(pub(crate) parts::Index);

impl Index {
    /// Outside semver, for profluens-tags and the tests. profluens-tags pins profluens-probe
    /// exactly.
    #[doc(hidden)]
    pub fn parts(&self) -> &parts::Index {
        &self.0
    }
}

/// The tag bytes an open read, for `profluens_tags::item`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Meta(pub(crate) parts::Meta);

impl Meta {
    /// Outside semver, for profluens-tags and the tests. profluens-tags pins profluens-probe
    /// exactly.
    #[doc(hidden)]
    pub fn parts(&self) -> &parts::Meta {
        &self.0
    }

    /// Outside semver, for profluens-tags, which pins profluens-probe exactly.
    #[doc(hidden)]
    pub fn into_parts(self) -> parts::Meta {
        self.0
    }
}

/// Chapter-only bytes read when [`Want::chapters`] is set without [`Want::meta`], for
/// `profluens_tags::item::chapters`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Chapters(pub(crate) parts::Chapters);

impl Chapters {
    /// Outside semver, for profluens-tags and the tests. profluens-tags pins profluens-probe
    /// exactly.
    #[doc(hidden)]
    pub fn parts(&self) -> &parts::Chapters {
        &self.0
    }
}

/// A file opened, its tracks and what every run over it shares.
#[derive(Clone, Debug)]
pub struct Opened {
    pub kind: Kind,
    pub len: u64,
    pub duration_ns: u64,
    /// No sound or picture is shown before this time, on the clock of the unit stamps with a
    /// sound track's `delay_ns` taken off. A lower bound and mostly the time of the first one, 0
    /// for unknown. Stated for Ogg and FLV, and for Matroska and MP4 where [`Want::index`] asks,
    /// at the price of one small read where a Matroska file's first Cluster is not in the bytes
    /// read.
    pub start_ns: u64,
    /// The bytes the demuxer starts from, empty for a bare file. A Matroska demuxer starts from
    /// the head parsed in the [`Index`], the head ending before any Attachments behind Tracks.
    /// An MP4 demuxer starts from the tables in the [`Index`], see [`Opened::shed_head`].
    pub head: Arc<[u8]>,
    pub tracks: Vec<TrackDesc>,
    /// The codec heads, languages and titles the spans of the tracks name.
    pub arena: Vec<u8>,
    pub(crate) index: Index,
    pub(crate) meta: Meta,
    /// Chapter-only bytes when [`Want::chapters`] was set without [`Want::meta`].
    pub(crate) chapters: Chapters,
    /// An MP4's QuickTime chapter track with its samples read, when [`Want::chapters`] asks for
    /// it, else empty.
    pub(crate) chapter_track: profluens_containers::mp4::chapters::ChapterTrack,
    pub skipped: Vec<Skipped>,
}

impl Opened {
    /// Where the real sound of `track` ends on the stamps of what a decoder puts out behind
    /// [`pipeline::demuxer`], 0 for a track that states no end. The demuxer of a bare MP3 has the
    /// decoder's own delay cut too, which [`TrackDesc::audio_end_ns`] counts in.
    pub fn sound_end_ns(&self, track: &TrackDesc) -> u64 {
        let ahead = match self.kind {
            Kind::Mp3 => profluens_containers::mp3::index::DECODER_DELAY,
            _ => 0,
        };
        let ahead_ns = ahead * 1_000_000_000 / u64::from(track.rate.max(1));
        track.audio_end_ns.saturating_sub(ahead_ns)
    }

    /// Whether no [`TrackDesc`] is audio and a stream without one is, or cannot be told from it, so
    /// a player can say the sound is missing and not that there is none. Reads the head, so call it
    /// ahead of [`Opened::shed_head`]. False for Matroska, whose tracks of unknown codecs are
    /// named.
    pub fn only_audio_is_unnamed(&self) -> bool {
        let is_audio = |track: &TrackDesc| match track.kind {
            TrackKind::Audio => true,
            TrackKind::Other => track.channels > 0,
            TrackKind::Video | TrackKind::Text => false,
        };
        !self.tracks.iter().any(is_audio) && unnamed::may_be_audio(self)
    }

    /// [`Brand::of`] its head.
    pub fn brand(&self) -> Brand {
        Brand::of(self.kind, &self.head)
    }

    /// Lets go of the head bytes no run reads again and says how many. Those are an MP4's
    /// behind its `ftyp` once the [`Index`] holds its tables, every run starts from the
    /// tables. The tags and chapters are read from the `moov`, so call it after them. The
    /// meta and chapter spans that name the `moov` go with it.
    pub fn shed_head(&mut self) -> usize {
        if self.kind != Kind::Mp4 || !matches!(self.index.0, parts::Index::Mp4(_)) {
            return 0;
        }
        let keep = mp4::ftyp_len(&self.head);
        let shed = self.head.len() - keep;
        if shed > 0 {
            self.head = Arc::from(&self.head[..keep]);
        }
        if matches!(self.meta.0, parts::Meta::Moov(_)) {
            self.meta = Meta::default();
        }
        if matches!(self.chapters.0, parts::Chapters::Moov(_)) {
            self.chapters = Chapters::default();
        }
        shed
    }

    /// Whether the open read the region tags would be in, for `profluens_tags::item` to read. The
    /// region may hold no tag. True under [`Want::meta`] for every Matroska and bare file, an MP4
    /// whose `moov` is in the head and an Ogg file with a Vorbis comment. False when [`Want::meta`]
    /// was not asked, for AVI, FLV, TS and PS files, once the meta was taken and once
    /// [`Opened::shed_head`] let go of the `moov`.
    pub fn has_meta(&self) -> bool {
        !matches!(self.meta.0, parts::Meta::None)
    }

    /// Outside semver, for profluens-tags and the tests. profluens-tags pins profluens-probe
    /// exactly.
    #[doc(hidden)]
    pub fn index(&self) -> &Index {
        &self.index
    }

    /// Outside semver, for profluens-tags and the tests. profluens-tags pins profluens-probe
    /// exactly.
    #[doc(hidden)]
    pub fn meta(&self) -> &Meta {
        &self.meta
    }

    /// The meta moved out, none left behind. Outside semver, for profluens-tags, which pins
    /// profluens-probe exactly.
    #[doc(hidden)]
    pub fn take_meta(&mut self) -> Meta {
        std::mem::take(&mut self.meta)
    }

    /// Outside semver, for profluens-tags and the tests. profluens-tags pins profluens-probe
    /// exactly.
    #[doc(hidden)]
    pub fn chapters(&self) -> &Chapters {
        &self.chapters
    }

    /// Outside semver, for profluens-tags, which pins profluens-probe exactly.
    #[doc(hidden)]
    pub fn chapter_track(&self) -> &profluens_containers::mp4::chapters::ChapterTrack {
        &self.chapter_track
    }

    pub fn bytes(&self, s: Span) -> &[u8] {
        self.arena.get(s.range()).unwrap_or_default()
    }

    /// Spans of strings are copied from strings, a span that is none reads empty.
    pub fn text(&self, s: Span) -> &str {
        std::str::from_utf8(self.bytes(s)).unwrap_or_default()
    }

    pub fn codec_head(&self, t: &TrackDesc) -> &[u8] {
        self.bytes(t.head)
    }

    pub fn language(&self, t: &TrackDesc) -> &str {
        self.text(t.language)
    }

    pub fn title(&self, t: &TrackDesc) -> &str {
        self.text(t.title)
    }

    pub fn track(&self, id: u32) -> Option<&TrackDesc> {
        self.tracks.iter().find(|t| t.id == id)
    }

    /// The Cluster a frame of Matroska `track` at `t_ns` is read from, the last of its cues at or
    /// before it, the first Cluster before any. Cues of every track when `track` has none. None
    /// for other containers.
    pub fn cue_before(&self, track: u64, t_ns: u64) -> Option<u64> {
        let parts::Index::Mkv(p) = &self.index.0 else { return None };
        // a track's latest cue at or before the time, the lowest Cluster of those at one time
        let last = |v: profluens_containers::mkv::TrackView<'_>| {
            let time = v.times()[v.floor(t_ns)?];
            let from = v.times().partition_point(|&t| t < time);
            let same = v.times()[from..].iter().take_while(|&&t| t == time).count();
            let byte = v.clusters()[from..from + same].iter().copied().min()?;
            Some((time, std::cmp::Reverse(byte)))
        };
        let at = match p.cues.track(track) {
            Some(own) => last(own),
            None => p.cues.tracks().filter_map(last).max(),
        };
        Some(at.map_or(p.first_cluster, |c| c.1.0))
    }
}

/// The flavour a container states of itself, by the Matroska DocType or the MP4 `ftyp` brands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Brand {
    /// A container without flavours.
    #[default]
    None,
    Matroska,
    WebM,
    /// ISO base media, `isom`, `mp41`, `mp42` and the rest.
    Mp4,
    /// Apple QuickTime, `qt  `.
    QuickTime,
    /// MPEG-4 audio, `M4A `, `M4B ` or `M4P `.
    M4a,
}

impl Brand {
    /// The flavour of a file of `kind` whose first bytes are `head`. A Matroska DocType other
    /// than `webm` is Matroska, an MP4 whose brands name no class is Mp4.
    pub fn of(kind: Kind, head: &[u8]) -> Brand {
        match kind {
            Kind::Mkv => match mkv::doc_type(head) {
                Some(b"webm") => Brand::WebM,
                _ => Brand::Matroska,
            },
            Kind::Mp4 => mp4::brand(head),
            _ => Brand::None,
        }
    }
}

/// What [`OpenAt`] refuses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenError {
    /// No supported container or codec leads the file.
    Unknown(sniff::ProbeError),
    /// A container profluens-probe does not open.
    Unsupported(Kind),
    /// No track in the head, or a program stream with neither audio nor video.
    NoStreams,
    /// A Matroska head without Tracks, and none where its SeekHead puts them.
    NoTracks,
    TooLarge,
    Malformed {
        at: u64,
    },
    MkvHead(MkvHeadError),
    Mp4Head(Mp4HeadError),
    AviHead(AviHeadError),
    /// The MP4 boxes or sample tables are refused, the cause is the `source()`.
    Mp4(ContainerError),
    /// The head of a bare audio file is refused, the cause is the `source()`.
    Bare(ContainerError),
}

impl OpenError {
    pub(crate) fn mp4(cause: profluens_containers::mp4::Mp4Error) -> OpenError {
        OpenError::Mp4(ContainerError(Container::Mp4(cause)))
    }

    pub(crate) fn bare(cause: profluens_containers::bare::BareError) -> OpenError {
        OpenError::Bare(ContainerError(Container::Bare(cause)))
    }
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OpenError::Unknown(e) => e.fmt(f),
            OpenError::Unsupported(k) => write!(f, "{} files are not opened here", k.label()),
            OpenError::NoStreams => f.write_str("no tracks"),
            OpenError::NoTracks => f.write_str(
                "no Tracks before the first Cluster nor whole where a SeekHead before it puts them",
            ),
            OpenError::TooLarge => f.write_str("too large"),
            OpenError::Malformed { at } => write!(f, "malformed at byte {at}"),
            OpenError::MkvHead(e) => e.fmt(f),
            OpenError::Mp4Head(e) => e.fmt(f),
            OpenError::AviHead(e) => e.fmt(f),
            OpenError::Mp4(_) => f.write_str("the MP4 boxes or sample tables are refused"),
            OpenError::Bare(_) => f.write_str("the bare audio head is refused"),
        }
    }
}

impl std::error::Error for OpenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            OpenError::Mp4(e) | OpenError::Bare(e) => Some(e.cause()),
            _ => None,
        }
    }
}

/// A container crate's error behind an [`OpenError`], its message the cause's. The cause itself
/// is reached as the `source()` of the [`OpenError`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerError(Container);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Container {
    Mp4(profluens_containers::mp4::Mp4Error),
    Bare(profluens_containers::bare::BareError),
}

impl ContainerError {
    fn cause(&self) -> &(dyn std::error::Error + 'static) {
        match &self.0 {
            Container::Mp4(cause) => cause,
            Container::Bare(cause) => cause,
        }
    }
}

impl fmt::Display for ContainerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.cause(), f)
    }
}

/// `c` as H.273 code points, matrix, primaries and transfer, and the Matroska range, 2 and 0
/// where it states none.
pub fn codes(c: &StreamColor) -> [u8; 4] {
    [
        c.matrix.map_or(2, |m| m.to_h273()),
        c.primaries.map_or(2, |p| p.to_h273()),
        c.transfer.map_or(2, |t| t.to_h273()),
        c.range.map_or(0, |r| r.to_mkv()),
    ]
}

/// The mastering display colour volume SEI payload of H.265 D.2.28 then the content light level
/// payload of D.2.35, big endian, None when nothing is stated.
pub fn hdr_meta(h: &HdrStatic) -> Option<[u8; 28]> {
    if h.is_empty() {
        return None;
    }
    let m = &h.mastering;
    let mut out = [0u8; 28];
    let mut at = 0;
    let mut put = |b: &[u8]| {
        out[at..at + b.len()].copy_from_slice(b);
        at += b.len();
    };
    // green, blue, red on the wire, red, green, blue in the struct
    for c in [1, 2, 0] {
        put(&m.primaries[c][0].to_be_bytes());
        put(&m.primaries[c][1].to_be_bytes());
    }
    put(&m.white[0].to_be_bytes());
    put(&m.white[1].to_be_bytes());
    put(&m.max_luminance.to_be_bytes());
    put(&m.min_luminance.to_be_bytes());
    put(&h.light.max_cll.to_be_bytes());
    put(&h.light.max_fall.to_be_bytes());
    Some(out)
}

/// Tracks, their bytes and what was left out, as each container's description fills them.
#[derive(Debug, Default)]
pub(crate) struct Desc {
    pub tracks: Vec<TrackDesc>,
    pub arena: Vec<u8>,
    pub skipped: Vec<Skipped>,
}

impl Desc {
    /// `b` appended to the arena.
    pub fn put(&mut self, b: &[u8]) -> Span {
        let at = self.arena.len();
        self.arena.extend_from_slice(b);
        Span { at: at as u32, len: b.len() as u32 }
    }

    pub fn skip(&mut self, id: u64, family: &'static str, why: SkipWhy) {
        self.skipped.push(Skipped { id, family, why });
    }

    /// The track with the colour, size, depth, chroma and pixel aspect its first SPS states
    /// where the container leaves them out, and the speakers its audio head states.
    pub fn push(&mut self, mut t: TrackDesc) {
        let head = self.arena.get(t.head.range()).unwrap_or_default();
        sps::fill(&mut t, head);
        if t.kind == TrackKind::Audio {
            t.layout = layout::of(t.family, head, u32::from(t.channels));
        }
        if t.par.0 == 0 || t.par.1 == 0 {
            t.par = (1, 1);
        }
        self.tracks.push(t);
    }
}

/// `id` as a track id, None past `u32`.
pub(crate) fn id_of(id: u64) -> Option<u32> {
    u32::try_from(id).ok()
}

/// The ratio `a` to `b` in lowest terms, 1 to 1 for a zero.
pub(crate) fn ratio(a: u64, b: u64) -> (u32, u32) {
    if a == 0 || b == 0 {
        return (1, 1);
    }
    let (mut x, mut y) = (a, b);
    while y != 0 {
        (x, y) = (y, x % y);
    }
    let (a, b) = (a / x, b / x);
    match (u32::try_from(a), u32::try_from(b)) {
        (Ok(a), Ok(b)) => (a, b),
        _ => (1, 1),
    }
}

#[cfg(test)]
// Test fixtures allocate and read the disk freely.
#[allow(clippy::disallowed_methods, clippy::unwrap_used)]
mod tests {
    use super::*;
    use profluens_core::fetch::drive_slice;
    use profluens_video::color::{ContentLight, Mastering};

    /// The VPS, SPS and PPS of a 10 bit PQ BT.2020 HEVC stream whose VUI states its colour.
    const PQ_SETS: [u8; 86] = [
        0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x02, 0x20, 0x00, 0x00, 0x03,
        0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x1e, 0xba, 0x02, 0x40, 0x00, 0x00,
        0x00, 0x01, 0x42, 0x01, 0x01, 0x02, 0x20, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03,
        0x00, 0x00, 0x03, 0x00, 0x1e, 0xa0, 0x10, 0x20, 0x20, 0x4d, 0x96, 0xe9, 0x29, 0x30, 0xbc,
        0x05, 0xa8, 0x48, 0x80, 0x48, 0x20, 0x00, 0x00, 0x03, 0x00, 0x20, 0x00, 0x00, 0x03, 0x03,
        0x21, 0x00, 0x00, 0x00, 0x01, 0x44, 0x01, 0xc0, 0x73, 0xc1, 0x89,
    ];

    fn ftyp(major: &[u8; 4], compatible: &[&[u8; 4]]) -> Vec<u8> {
        let mut b = ((16 + 4 * compatible.len()) as u32).to_be_bytes().to_vec();
        b.extend_from_slice(b"ftyp");
        b.extend_from_slice(major);
        b.extend_from_slice(&[0, 0, 2, 0]);
        compatible.iter().for_each(|c| b.extend_from_slice(*c));
        b.extend_from_slice(b"\0\0\0\x08qt  ");
        b
    }

    fn ebml(doc_type: Option<&[u8]>) -> Vec<u8> {
        let mut body = vec![0x42, 0x86, 0x81, 0x01];
        if let Some(d) = doc_type {
            body.extend_from_slice(&[0x42, 0x82, 0x80 | d.len() as u8]);
            body.extend_from_slice(d);
        }
        body.extend_from_slice(&[0x42, 0x87, 0x81, 0x04]);
        let mut b = vec![0x1A, 0x45, 0xDF, 0xA3, 0x80 | body.len() as u8];
        b.extend_from_slice(&body);
        b.extend_from_slice(&[0x18, 0x53, 0x80, 0x67]);
        b
    }

    #[test]
    fn the_brand_is_the_doctype_or_the_ftyp_class() {
        assert_eq!(Brand::of(Kind::Mkv, &ebml(Some(b"webm"))), Brand::WebM);
        assert_eq!(Brand::of(Kind::Mkv, &ebml(Some(b"webm\0\0"))), Brand::WebM, "NUL padded");
        assert_eq!(Brand::of(Kind::Mkv, &ebml(Some(b"matroska"))), Brand::Matroska);
        assert_eq!(Brand::of(Kind::Mkv, &ebml(None)), Brand::Matroska, "none stated");
        assert_eq!(Brand::of(Kind::Mkv, &ebml(Some(b"webm"))[..12]), Brand::Matroska, "cut");
        assert_eq!(Brand::of(Kind::Mp4, &ftyp(b"qt  ", &[b"qt  "])), Brand::QuickTime);
        assert_eq!(Brand::of(Kind::Mp4, &ftyp(b"M4A ", &[b"M4A ", b"mp42", b"isom"])), Brand::M4a);
        assert_eq!(Brand::of(Kind::Mp4, &ftyp(b"isom", &[b"isom", b"iso2", b"avc1"])), Brand::Mp4);
        assert_eq!(
            Brand::of(Kind::Mp4, &ftyp(b"CAEP", &[b"CAEP", b"qt  "])),
            Brand::QuickTime,
            "a compatible one"
        );
        assert_eq!(Brand::of(Kind::Mp4, &ftyp(b"qt  ", &[])[..10]), Brand::Mp4, "cut");
        // the box that follows is no compatible brand
        assert_eq!(Brand::of(Kind::Mp4, &ftyp(b"XYZW", &[])), Brand::Mp4);
        assert_eq!(Brand::of(Kind::Ogg, b"OggS"), Brand::None);
        assert_eq!(Brand::of(Kind::Mp4, b""), Brand::Mp4);
    }

    /// A track that leaves its colour to the bitstream is PQ by its SPS. A VP9 track keeps the
    /// container's.
    #[test]
    fn the_sps_fills_what_the_container_leaves_out() {
        let mut d = Desc::default();
        let mut t = TrackDesc::new(1, TrackKind::Video, "h265/annexb");
        t.head = d.put(&PQ_SETS);
        d.push(t);
        let t = d.tracks[0];
        assert_eq!(codes(&t.colour), [9, 9, 16, 1]);
        assert_eq!((t.width, t.height, t.depth), (128, 128, 10));
        let mut vp9 = TrackDesc::new(2, TrackKind::Video, "vp9");
        vp9.head = d.put(&PQ_SETS);
        vp9.colour.matrix = profluens_video::color::Matrix::from_h273(1);
        d.push(vp9);
        assert_eq!(codes(&d.tracks[1].colour), [1, 2, 2, 0]);
        assert_eq!(d.tracks[1].depth, 0);
        assert_eq!(codes(&StreamColor::default()), [2, 2, 2, 0]);
    }

    /// An HEVC head's prefix SEI states the mastering display and light level, the bitstream's
    /// over the container's. Its SPS states 4:2:0.
    #[test]
    fn the_heads_sei_and_sps_fill_the_hdr_and_the_chroma() {
        let m = Mastering {
            primaries: [[35400, 14600], [8500, 39850], [6550, 2300]],
            white: [15635, 16450],
            max_luminance: 10_000_000,
            min_luminance: 50,
        };
        let light = ContentLight { max_cll: 1000, max_fall: 400 };
        let payloads = hdr_meta(&HdrStatic { mastering: m, light }).unwrap();
        let mut rbsp = vec![137, 24];
        rbsp.extend_from_slice(&payloads[..24]);
        rbsp.extend_from_slice(&[144, 4]);
        rbsp.extend_from_slice(&payloads[24..]);
        rbsp.push(0x80);
        let mut head = PQ_SETS.to_vec();
        head.extend_from_slice(&[0, 0, 0, 1, 0x4E, 0x01]);
        profluens_codec_parsers::bits::push_ebsp(&rbsp, &mut head);
        // the luminance's zeros take emulation prevention bytes
        assert!(head.len() > PQ_SETS.len() + 6 + rbsp.len());
        let mut d = Desc::default();
        let mut t = TrackDesc::new(1, TrackKind::Video, "h265/annexb");
        t.head = d.put(&head);
        t.colour.hdr.light = ContentLight { max_cll: 4000, max_fall: 0 };
        d.push(t);
        let t = d.tracks[0];
        assert_eq!(t.colour.hdr.mastering, m);
        assert_eq!(t.colour.hdr.light, light);
        assert_eq!(t.chroma, Chroma::C420);
        let mut d = Desc::default();
        let mut t = TrackDesc::new(1, TrackKind::Video, "h265/annexb");
        t.head = d.put(&PQ_SETS);
        t.colour.hdr.light = light;
        d.push(t);
        assert_eq!(d.tracks[0].colour.hdr.light, light, "the container's without an SEI");
    }

    /// An H.264 High 4:2:2 SPS states its chroma, an AV1 config record its subsampling.
    #[test]
    fn the_chroma_is_what_the_sps_or_the_av1_record_states() {
        let mut w = profluens_codec_parsers::bits::BitWriter::new();
        w.u(122, 8);
        w.u(0, 8);
        w.u(40, 8);
        // sps id, chroma_format_idc 2, both depths 8, no transform bypass, no scaling matrix
        for v in [0, 2, 0, 0] {
            w.ue(v);
        }
        w.flag(false);
        w.flag(false);
        // log2_max_frame_num 4, poc type 2, one reference, 1920 x 1088 frames
        for v in [0, 2, 1] {
            w.ue(v);
        }
        w.flag(false);
        w.ue(119);
        w.ue(67);
        for b in [true, true, false, false] {
            w.flag(b);
        }
        w.rbsp_trailing_bits();
        let mut head = vec![0, 0, 0, 1, 0x67];
        profluens_codec_parsers::bits::push_ebsp(w.as_bytes(), &mut head);
        let mut d = Desc::default();
        let mut t = TrackDesc::new(1, TrackKind::Video, "h264/annexb");
        t.head = d.put(&head);
        d.push(t);
        assert_eq!((d.tracks[0].chroma, d.tracks[0].width), (Chroma::C422, 1920));
        for (b, want) in [
            (0b0000_1100, Chroma::C420),
            (0b0000_1000, Chroma::C422),
            (0, Chroma::C444),
            (0b0001_1100, Chroma::Mono),
            (0b0000_0100, Chroma::Unknown),
        ] {
            assert_eq!(sps::av1c_chroma(&[0x81, 0, b, 0]), want, "{b:#b}");
        }
        assert_eq!(sps::av1c_chroma(&[0x12, 0, 0, 0]), Chroma::Unknown, "not a record");
        let mut t = TrackDesc::new(2, TrackKind::Video, "av1");
        t.head = d.put(&[0x81, 0, 0b0000_1100, 0]);
        d.push(t);
        assert_eq!(d.tracks[1].chroma, Chroma::C420);
        // an MP4's record set it, the empty head leaves it
        let mut t = TrackDesc::new(3, TrackKind::Video, "av1");
        t.chroma = Chroma::C444;
        d.push(t);
        assert_eq!(d.tracks[2].chroma, Chroma::C444);
        assert_eq!((Chroma::from_idc(0), Chroma::from_idc(4)), (Chroma::Mono, Chroma::Unknown));
    }

    /// An H.264 High 10 SPS states 10 bits over the 8 a Matroska avcC is read as.
    #[test]
    fn the_depth_is_what_the_sps_states_over_the_containers() {
        let mut w = profluens_codec_parsers::bits::BitWriter::new();
        w.u(110, 8);
        w.u(0, 8);
        w.u(30, 8);
        // sps id, chroma_format_idc 1, both depths 10, no transform bypass, no scaling matrix
        for v in [0, 1, 2, 2] {
            w.ue(v);
        }
        w.flag(false);
        w.flag(false);
        // log2_max_frame_num 4, poc type 2, one reference, 320 x 192 frames
        for v in [0, 2, 1] {
            w.ue(v);
        }
        w.flag(false);
        w.ue(19);
        w.ue(11);
        for b in [true, true, false, false] {
            w.flag(b);
        }
        w.rbsp_trailing_bits();
        let mut head = vec![0, 0, 0, 1, 0x67];
        profluens_codec_parsers::bits::push_ebsp(w.as_bytes(), &mut head);
        let mut d = Desc::default();
        let mut t = TrackDesc::new(1, TrackKind::Video, "h264/annexb");
        t.head = d.put(&head);
        t.depth = 8;
        d.push(t);
        assert_eq!((d.tracks[0].depth, d.tracks[0].width), (10, 320));
    }

    /// A PES demuxer frames ADTS AAC and PCM, any other audio goes as PES payloads.
    #[test]
    fn pes_audio_is_unframed_but_adts_aac_and_pcm() {
        let of = |kind, family| TrackDesc::of_pes(1, kind, family).unframed;
        assert!(of(TrackKind::Audio, "ac3"));
        assert!(of(TrackKind::Audio, "mp3"));
        assert!(!of(TrackKind::Audio, "aac"));
        assert!(!of(TrackKind::Audio, profluens_audio::format::FAMILY));
        assert!(!of(TrackKind::Video, "h264/annexb"));
        assert!(!TrackDesc::new(1, TrackKind::Audio, "ac3").unframed, "another container frames");
    }

    /// An audio track's layout is its head's, a video track has none.
    #[test]
    fn an_audio_track_takes_its_heads_layout() {
        let mut d = Desc::default();
        let mut t = TrackDesc::new(1, TrackKind::Audio, "aac");
        t.channels = 6;
        t.head = d.put(&[0x11, 0xB0]);
        d.push(t);
        let mut v = TrackDesc::new(2, TrackKind::Video, "aac");
        v.channels = 6;
        v.head = d.put(&[0x11, 0xB0]);
        d.push(v);
        assert_eq!(d.tracks[0].layout, 0x3F);
        assert_eq!(d.tracks[1].layout, 0);
    }

    #[test]
    fn hdr_meta_is_the_two_sei_payloads_or_nothing() {
        assert_eq!(hdr_meta(&HdrStatic::default()), None);
        let m = Mastering {
            primaries: [[35400, 14600], [8500, 39850], [6550, 2300]],
            white: [15635, 16450],
            max_luminance: 10_000_000,
            min_luminance: 50,
        };
        let h = HdrStatic { mastering: m, light: ContentLight { max_cll: 1000, max_fall: 400 } };
        let b = hdr_meta(&h).unwrap();
        // green first on the wire, red in the struct
        assert_eq!(&b[..4], &[0x21, 0x34, 0x9b, 0xaa]);
        assert_eq!(Mastering::from_st2086(&b[..24]), Some(m), "the mastering payload reads back");
        assert_eq!(&b[24..], &[0x03, 0xe8, 0x01, 0x90]);
    }

    #[test]
    fn ratios_are_in_lowest_terms() {
        assert_eq!(ratio(1280 * 9, 720 * 16), (1, 1));
        assert_eq!(ratio(16 * 480, 9 * 720), (32, 27));
        assert_eq!((ratio(0, 5), ratio(5, 0)), ((1, 1), (1, 1)));
        assert_eq!(ratio(u64::MAX, 1), (1, 1), "past u32");
        assert_eq!((id_of(7), id_of(1 << 40)), (Some(7), None));
    }

    fn fixture(rel: &str) -> Vec<u8> {
        std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").join(rel))
            .unwrap()
    }

    /// The heads found in a window are the ones the head machines read.
    #[test]
    fn a_head_in_the_window_is_the_machines() {
        for rel in [
            "plugins/containers/tests/fixtures/mp4/cues_last.mkv",
            "lib/probe/tests/fixtures/tagged.mkv",
        ] {
            let b = fixture(rel);
            let want = drive_slice(&mut sniff::head::MkvHeadAt::new(64 << 20), &b).unwrap();
            let passed = mkv::Passed {
                tags: want.tags,
                attachments: want.attachments,
                chapters: want.chapters,
                damaged: want.damaged,
            };
            let at = (want.head.len(), want.first_cluster, passed);
            assert_eq!(mkv::head_in(&b, 64 << 20), Some(at), "{rel}");
            match want.attachments {
                Some(a) => assert_eq!(a, want.head.len() as u64, "{rel} ends at the Attachments"),
                None => assert_eq!(want.first_cluster, want.head.len() as u64, "{rel}"),
            }
            assert_eq!(mkv::head_in(&b, 10), None, "past the cap");
            assert_eq!(mkv::head_in(&b[..want.head.len()], 64 << 20), None, "the Cluster unseen");
        }
        let b = fixture("plugins/containers/tests/fixtures/mp4/tiny_av.mp4");
        let want = drive_slice(&mut sniff::head::Mp4HeadAt::new(&b, b.len() as u64), &b).unwrap();
        assert_eq!(mp4::head_in(&b, b.len() as u64), Some(want.len()));
        let last = fixture("plugins/containers/tests/fixtures/mp4/moov_last.mp4");
        assert_eq!(mp4::head_in(&last, last.len() as u64), None, "the moov behind the mdat");
        assert_eq!(mp4::head_in(&b[..100], b.len() as u64), None, "the moov cut");
        let avi = fixture("plugins/containers/tests/fixtures/avi/tiny.avi");
        let want = drive_slice(&mut sniff::head::AviHeadAt::new(16 << 20), &avi).unwrap();
        assert_eq!(avi::movi_in(&avi, 16 << 20), Some(want.len()));
        assert_eq!(avi::movi_in(&avi, 100), None);
    }

    #[test]
    fn spans_read_back_and_a_bad_one_is_empty() {
        let mut d = Desc::default();
        let s = d.put(b"eng");
        let o = Opened {
            kind: Kind::Mkv,
            len: 0,
            duration_ns: 0,
            start_ns: 0,
            head: Arc::from(&[][..]),
            tracks: Vec::new(),
            arena: d.arena,
            index: Index::default(),
            meta: Meta::default(),
            chapters: Chapters::default(),
            chapter_track: Default::default(),
            skipped: Vec::new(),
        };
        assert_eq!((o.text(s), o.bytes(s)), ("eng", &b"eng"[..]));
        assert_eq!(o.text(Span { at: 2, len: 9 }), "");
        assert_eq!(o.cue_before(1, 0), None, "no Cues outside Matroska");
        assert!(Span::default().is_empty());
    }

    #[test]
    fn an_mp4_error_states_its_own_text_and_the_cause_as_source() {
        let e = OpenError::mp4(profluens_containers::mp4::Mp4Error::Missing("stsz"));
        let cause = std::error::Error::source(&e).unwrap();
        assert_eq!(e.to_string(), "the MP4 boxes or sample tables are refused");
        assert_eq!(cause.to_string(), "mp4demux: required box/table missing, stsz");
        assert!(cause.downcast_ref::<profluens_containers::mp4::Mp4Error>().is_some());
    }
}
