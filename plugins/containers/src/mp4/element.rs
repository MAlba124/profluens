//! `Mp4Demux`, the ISO-BMFF demuxer element. Tracks resolve from a head given at
//! construction, since a mid-pipeline element gets no input during preroll.

use profluens_codec_parsers::ac3;
use profluens_core::batch::Inputs;
use profluens_core::buffer::{Buffer, BufferFlags};
use profluens_core::bus::BusMessage;
use profluens_core::ctx::{Ctx, SeekTarget, Stream, StreamKind};
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::format::{ConstraintDesc, FieldDesc, OfferDesc, ValueDesc};
use profluens_core::id::{FormatId, SinkPad, SrcPad};
use profluens_core::log;
use profluens_core::log::Level;
use profluens_core::memory::{EXACT_MAX, Memory};
use profluens_core::pull::{Ask, Fed, Feed};
use profluens_core::rate;
use profluens_core::time::Timestamp;
use profluens_video::color::{COLOR_OFFER_FIELDS, StreamColor};

use crate::mp4::boxes::FourCc;
use crate::mp4::codec::{self, Reframer, SampleEntry};
use crate::mp4::edit::EditRefusal;
use crate::mp4::look::Look;
use crate::mp4::pull::{AHEAD, End, GAP, Plan, RUN, SMALL, State, VIEW_MIN};
use crate::mp4::reader::{
    IndexDrop, Keyed, Limits, MAX_TRACKS, Mp4Error, Mp4Reader, ResolvedSample, SampleId,
    SamplePayload,
};
use crate::mp4::stbl::leg_of;
use crate::retime::{Order, Reorder, Retime};

static SINK_OFFERS: [OfferDesc; 1] = [OfferDesc::any("bytes")];

const FAMILY_BYTES: &str = "bytes";

/// What an audio pad names to declare a track's delay, `crate::mkv::codec::FIELD_DELAY` in ns.
static DELAY_FIELDS: [FieldDesc; 1] = [FieldDesc {
    field: crate::mkv::codec::FIELD_DELAY,
    allowed: ConstraintDesc::Any,
    preferred: None,
}];

static RAW_SAMPLES: [ValueDesc; 5] = [
    ValueDesc::Id("u8"),
    ValueDesc::Id("s16"),
    ValueDesc::Id("s24"),
    ValueDesc::Id("s32"),
    ValueDesc::Id("f32"),
];
static RAW_FIELDS: [FieldDesc; 3] = [
    FieldDesc { field: profluens_audio::FIELD_RATE, allowed: ConstraintDesc::Any, preferred: None },
    FieldDesc {
        field: profluens_audio::FIELD_CHANNELS,
        allowed: ConstraintDesc::Any,
        preferred: None,
    },
    FieldDesc {
        field: profluens_audio::FIELD_SAMPLE,
        allowed: ConstraintDesc::Set(&RAW_SAMPLES),
        preferred: None,
    },
];

pub(crate) static DEMUX_SRC_OFFERS: [OfferDesc; 33] = [
    OfferDesc::any(FAMILY_BYTES),
    OfferDesc::any("h264/annexb"),
    OfferDesc::any("h265/annexb"),
    OfferDesc { family: "h264/annexb", fields: &COLOR_OFFER_FIELDS },
    OfferDesc { family: "h265/annexb", fields: &COLOR_OFFER_FIELDS },
    OfferDesc { family: "vp8", fields: &COLOR_OFFER_FIELDS },
    OfferDesc { family: "vp9", fields: &COLOR_OFFER_FIELDS },
    OfferDesc { family: "av1", fields: &COLOR_OFFER_FIELDS },
    // `mp4v` by its esds, led in band by the DecoderSpecificInfo.
    OfferDesc { family: "mpeg4/asp", fields: &COLOR_OFFER_FIELDS },
    OfferDesc { family: "mpeg2", fields: &COLOR_OFFER_FIELDS },
    OfferDesc { family: "mpeg1", fields: &COLOR_OFFER_FIELDS },
    // Remux framings. Samples stay length-prefixed, led by the raw record (RFC 9559 12).
    OfferDesc::any("h264/avcc"),
    OfferDesc::any("h265/hvcc"),
    OfferDesc::any("vp8"),
    OfferDesc::any("vp9"),
    OfferDesc::any("av1"),
    OfferDesc::any("mpeg4/asp"),
    OfferDesc::any("mpeg2"),
    OfferDesc::any("mpeg1"),
    OfferDesc { family: "opus", fields: &DELAY_FIELDS },
    // Raw AAC access units led in-band by the ASC, no ADTS (RFC 9559 12).
    OfferDesc { family: "aac", fields: &DELAY_FIELDS },
    OfferDesc { family: "ac3", fields: &DELAY_FIELDS },
    OfferDesc { family: "eac3", fields: &DELAY_FIELDS },
    OfferDesc { family: "dts", fields: &DELAY_FIELDS },
    OfferDesc { family: "truehd", fields: &DELAY_FIELDS },
    // Led in band by its three headers, Xiph laced (RFC 9559 12).
    OfferDesc { family: "vorbis", fields: &DELAY_FIELDS },
    OfferDesc { family: "flac", fields: &DELAY_FIELDS },
    OfferDesc { family: "mp3", fields: &DELAY_FIELDS },
    OfferDesc::any("alac"),
    OfferDesc { family: "audio/raw", fields: &RAW_FIELDS },
    OfferDesc::any("subtitle/srt"),
    OfferDesc::any("subtitle/vtt"),
    OfferDesc::any("subtitle/ttml"),
];

/// Every family the src pads offer, `bytes` aside.
pub static EMITS: &[&str] = &[
    "h264/annexb",
    "h265/annexb",
    "vp8",
    "vp9",
    "av1",
    "mpeg4/asp",
    "mpeg2",
    "mpeg1",
    "h264/avcc",
    "h265/hvcc",
    "opus",
    "aac",
    "ac3",
    "eac3",
    "dts",
    "truehd",
    "vorbis",
    "flac",
    "mp3",
    "alac",
    "audio/raw",
    "subtitle/srt",
    "subtitle/vtt",
    "subtitle/ttml",
];

static DEMUX_PADS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &SINK_OFFERS }];

pub(crate) static DEMUX_DESC: ElementDesc = ElementDesc {
    name: "mp4demux",
    sinks: &DEMUX_PADS,
    srcs: &[],
    props: &[],
    sched: SchedHint::Passive,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    // Not name-constructible: needs the file head at construction (see `register`).
    make_default: None,
    io: false,
    couplings: &[],
};

struct PadTrack {
    stream: u32,
    pad: SrcPad,
    /// Cached so pts can be stamped while a sample still borrows the reader.
    timescale: u32,
    family: &'static str,
    codec_head: Vec<u8>,
    reframer: Reframer,
    announce: Announce,
    started: bool,
    delay_ticks: i64,
    /// See [`crate::mp4::reader::Track::cut_from`].
    cut_from: i64,
    /// Of PCM the octets of a frame and its rate, which an edit cuts to the frame.
    pcm: Option<(u32, u32)>,
    text: Option<FourCc>,
    duration_ns: u64,
    /// An AVC or HEVC track with its record, its units can leave as stored.
    can_store: bool,
    /// The place of the sample entry it is wired by, see [`crate::mp4::reader::Track::entry_at`].
    entry: u16,
    /// Samples of another codec were left out and told.
    refused: bool,
    /// Its units leave as stored, wired as in remux mode, as `h264/avcc` or `h265/hvcc`. Read
    /// off the pad's consumers each time the pad starts.
    stored: bool,
    /// A sample of the track was dropped, the next one out is marked a discontinuity.
    discont: bool,
    video: bool,
    nal_rap: bool,
    linked: bool,
    /// Of a track [`crate::mp4::reader::Track::decode_timed`], its units on their way out.
    reorder: Option<Box<Reorder>>,
}

/// Whether every consumer of `pad`, the track's, names the track's stored family ahead of its
/// Annex B one. Then the samples go out untouched, neither rewritten here nor scanned for start
/// codes there. A consumer that takes any family is one of Annex B, as it always was.
fn takes_stored(ctx: &Ctx, pad: SrcPad, track: &crate::mp4::reader::Track) -> bool {
    let Some(stored) = crate::mkv::stored_family(track.family()) else {
        return false;
    };
    ctx.src_peers_prefer(pad, &[track.family(), stored]) == Some(stored)
}

/// The fields the pipeline can name. An announcement with a name nothing declared is dropped
/// whole, which a change of family must not be.
fn nameable(ctx: &Ctx, fields: &mut Vec<(&'static str, ValueDesc)>) {
    let known = |v: &ValueDesc| match v {
        ValueDesc::Id(name) => ctx.value_id(name).is_some(),
        _ => true,
    };
    fields.retain(|(name, v)| ctx.field_id(name).is_some() && known(v));
}

/// What a seek decodes ahead of its target for Opus at 48 kHz, 80 ms (RFC 7845 4.6).
const OPUS_ROLL: u64 = 3840;

/// The length of the Opus `packet` the tables state as `ns`. The decoder cuts a packet to what is
/// stated, so one less than a tick shorter than its frames is theirs, rounded and not cut.
fn opus_span(ns: u64, packet: &[u8], timescale: u32) -> u64 {
    let tick = 1_000_000_000 / u64::from(timescale.max(1));
    let samples = profluens_codec_parsers::opus::packet_samples(packet).map(u64::from);
    let frames = samples.map(|samples| samples * 1_000_000_000 / 48_000);
    frames.filter(|frames| (ns..ns.saturating_add(tick)).contains(frames)).unwrap_or(ns)
}

/// The octets of a frame of `entry` and its rate where it is PCM.
fn pcm_of(entry: &SampleEntry) -> Option<(u32, u32)> {
    entry.pcm.map(|pcm| (pcm.frame, entry.sample_rate))
}

/// The octets of the PCM `s` ahead of the stamp `at`, all of them where it ends sooner.
fn octets_to(s: &ResolvedSample, at: i64, (frame, rate): (u32, u32), timescale: u32) -> usize {
    let ahead = u128::try_from(at.saturating_sub(s.pts)).unwrap_or(0);
    let scale = u128::from(timescale.max(1));
    let frames = match rate {
        0 => ahead,
        rate => (ahead * u128::from(rate) + scale / 2) / scale,
    };
    let len = s.payload.data().len();
    usize::try_from(frames * u128::from(frame)).unwrap_or(len).min(len)
}

/// Takes the frames ahead of the edit shown at `from` off the PCM sample `s` that it splits
/// (14496-12 8.6.6).
fn cut_ahead(s: ResolvedSample, from: i64, pcm: (u32, u32), timescale: u32) -> ResolvedSample {
    let off = from.saturating_sub(s.pts);
    let (len, cut) = (s.payload.data().len(), octets_to(&s, from, pcm, timescale));
    let payload = match s.payload {
        SamplePayload::Slice(mem) => SamplePayload::Slice(mem.slice(cut, len - cut).unwrap_or(mem)),
        SamplePayload::Copied(mut owned) => {
            owned.drain(..cut);
            SamplePayload::Copied(owned)
        }
    };
    let (dts, span) = (s.dts.saturating_add(off), s.span.map(|span| (span - off).max(0)));
    ResolvedSample { pts: from, dts, span, payload, ..s }
}

/// Takes the frames from the stamp `until` on, which the next edit shows its own at, off the PCM
/// sample `s`.
fn cut_behind(s: ResolvedSample, until: i64, pcm: (u32, u32), timescale: u32) -> ResolvedSample {
    let (len, keep) = (s.payload.data().len(), octets_to(&s, until, pcm, timescale));
    if keep == len {
        return s;
    }
    let payload = match s.payload {
        SamplePayload::Slice(mem) => SamplePayload::Slice(mem.slice(0, keep).unwrap_or(mem)),
        SamplePayload::Copied(mut owned) => {
            owned.truncate(keep);
            SamplePayload::Copied(owned)
        }
    };
    let span = s.span.map(|span| span.min(until.saturating_sub(s.pts)).max(0));
    ResolvedSample { span, payload, ..s }
}

/// Cuts the sample `id`, where it is PCM, to what is heard of it between two edits that go back.
#[cold]
fn cut_pcm(mut s: ResolvedSample, reader: &Mp4Reader, id: SampleId) -> ResolvedSample {
    let Some(track) = reader.tracks().get(s.track_index) else { return s };
    // the pad turns to the sample's entry behind this
    let Some(pcm) = pcm_of(track.entry_at(s.entry)) else { return s };
    let (from, until) = reader.heard(id);
    if let Some(until) = until {
        s = cut_behind(s, until, pcm, track.timescale);
    }
    if let Some(from) = from {
        s = cut_ahead(s, from, pcm, track.timescale);
    }
    s
}

/// Puts what the edit list cuts at the start in the pre-skip of the OpusHead `head`. A decoder
/// cuts that much behind a head, where in a `dOps` it is for information alone and the edit list
/// does the cutting (Opus in ISOBMFF 4.3.2). A longer cut is by the stamps, so a head sent again
/// at a seek costs nothing of what is to be heard.
fn skip_the_edit(head: &mut [u8], delay_ns: u64) {
    let samples = (u128::from(delay_ns) * 48_000 + 500_000_000) / 1_000_000_000;
    let skip = samples.min(u128::from(OPUS_ROLL)) as u16;
    if let Some(field) = head.get_mut(10..12) {
        field.copy_from_slice(&skip.to_le_bytes());
    }
}

fn text_of(entry: &SampleEntry) -> Option<FourCc> {
    // the titles of chapters are no cues
    let cues = entry.family != "bytes" && matches!(&entry.kind, b"tx3g" | b"text" | b"wvtt");
    cues.then_some(entry.kind)
}

#[derive(Clone, Copy)]
enum Announce {
    /// `duration_ns` is set only in passthrough. A decode pipeline never interns the field
    /// and an announcement with an un-interned name is dropped whole.
    Video {
        width: u32,
        height: u32,
        duration_ns: u64,
        colour: StreamColor,
        rotation: u16,
    },
    Audio {
        rate: u32,
        channels: u32,
        duration_ns: u64,
        delay_ns: u64,
        sample: Option<&'static str>,
    },
    Bare,
}

/// The times a buffer is stamped with in ns, None where unstated.
#[derive(Clone, Copy, Default)]
struct Stamps {
    pts: Option<u64>,
    /// The sample's decode time, None where it falls before 0.
    dts: Option<u64>,
    dur: Option<u64>,
}

impl Stamps {
    fn at(pts: Option<u64>) -> Stamps {
        Stamps { pts, ..Stamps::default() }
    }
}

struct Carry {
    pad: SrcPad,
    stamps: Stamps,
    flags: BufferFlags,
    payload: CarryPayload,
    off: usize,
}

enum CarryPayload {
    Owned(Vec<u8>),
    Slice(Memory),
}

/// How bytes copied out went.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sent {
    /// In a pooled buffer, or there were none.
    Out,
    /// The pool is short, the bytes wait.
    Wait,
    /// Past the pool's sized budget, in an exact buffer. The pass ends.
    Exact,
    /// Past what an exact buffer holds, dropped with a warning.
    Dropped,
}

/// Bytes to put out, kept as they are when they wait.
enum Bytes<'a> {
    Lent(&'a [u8]),
    Owned(Vec<u8>),
}

impl Bytes<'_> {
    fn data(&self) -> &[u8] {
        match self {
            Bytes::Lent(data) => data,
            Bytes::Owned(data) => data,
        }
    }

    fn owned(self) -> Vec<u8> {
        match self {
            Bytes::Lent(data) => own_remainder(data, 0),
            Bytes::Owned(data) => data,
        }
    }
}

/// What the samples of a pass go out through, the bytes parked on a short pool and whether an
/// exact buffer ended the pass.
struct Outbox<'a> {
    pending: &'a mut std::collections::VecDeque<Carry>,
    ended: &'a mut bool,
    exact_max: usize,
}

impl Outbox<'_> {
    /// Nothing waits and the pass goes on.
    fn free(&self) -> bool {
        self.pending.is_empty() && !*self.ended
    }

    /// `bytes` out on `pad`, parked while anything waits before them or the pass ended. One past
    /// the pool's sized budget goes out in an exact buffer and ends the pass.
    fn send(
        &mut self,
        ctx: &mut Ctx,
        (pad, stamps, flags): (SrcPad, Stamps, BufferFlags),
        bytes: Bytes<'_>,
    ) -> Sent {
        let sent = match self.free() {
            true => {
                Mp4Demux::emit_bounded(ctx, pad, stamps, flags, bytes.data(), 0, self.exact_max)
            }
            false => Sent::Wait,
        };
        match sent {
            Sent::Wait => {
                let payload = CarryPayload::Owned(bytes.owned());
                self.pending.push_back(Carry { pad, stamps, flags, payload, off: 0 });
            }
            Sent::Exact => *self.ended = true,
            Sent::Out | Sent::Dropped => {}
        }
        sent
    }

    fn send_slice(
        &mut self,
        ctx: &mut Ctx,
        (pad, stamps, flags): (SrcPad, Stamps, BufferFlags),
        mem: Memory,
        (format, how): (FormatId, Emit),
    ) {
        if how == Emit::Exact || self.free() {
            return Mp4Demux::emit_slice(ctx, pad, stamps, flags, mem, format);
        }
        let payload = CarryPayload::Slice(mem);
        self.pending.push_back(Carry { pad, stamps, flags, payload, off: 0 });
    }
}

/// An exact buffer of `len` bytes for one past the pool's sized budget. None past `exact_max` or
/// when the heap refuses it, told as a buffer's failure.
fn exact_for(ctx: &mut Ctx, len: usize, exact_max: usize) -> Option<Buffer> {
    let buf = (len <= exact_max).then(|| ctx.alloc_exact(len)).flatten();
    match buf.is_some() {
        true => log!(&*ctx, Level::Debug, "unpooled", bytes = len),
        false => {
            let (element, error) = (ctx.element(), ctx.exact_refused(len));
            ctx.post(BusMessage::Warning { element, error });
        }
    }
    buf
}

/// The most buffers the pool grows to for a track starving behind another in a far-apart file.
const GROWN_SLOTS: u64 = 1024;

fn grow(ctx: &mut Ctx) -> Option<u32> {
    let stats = ctx.pool_stats();
    let more = (stats.max_slots + stats.max_slots / 2).min(GROWN_SLOTS) as u32;
    (ctx.behind() && ctx.grow_slot_cap(more)).then_some(more)
}

/// The most slots beside those of the start for windows the samples put out keep, as many as a
/// pushed run has in its source's pool.
const VIEW_SLOTS: u32 = 64;

/// What of the links the seek index depends on, beside the samples read.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct IndexShape {
    /// The caption tracks linked, no other track's link moves a restart.
    captions: [u64; MAX_TRACKS / 64],
    /// It names no captions.
    aside: bool,
    /// It names what the edits show again.
    back: bool,
}

pub struct Mp4Demux {
    head: Vec<u8>,
    limits: Limits,
    /// Remux mode. NAL tracks keep their stored framing and lead with the raw config record.
    passthrough: bool,
    pad_tracks: Vec<PadTrack>,
    reader: Option<Mp4Reader>,
    /// Emissions stalled on pool exhaustion. While non-empty no input is consumed.
    pending: std::collections::VecDeque<Carry>,
    /// Probed once at `start` so zero-copy slices match pooled buffers.
    out_fmt: FormatId,
    reframe_buf: Vec<u8>,
    epoch: u32,
    plan: Plan,
    ask_caps: AskCaps,
    /// The windows of a fragmented movie with a caption track, read in file order. A movie
    /// without one is pushed, nothing is read aside for it.
    feed: Option<Feed>,
    /// The looks back the windows wait for, see [`Look`], and whether a read of the first is out.
    looks: Vec<Look>,
    looking: bool,
    rated: Option<profluens_core::pipeline::Index>,
    /// What `rated` was built for.
    shape: IndexShape,
    /// The input was pushed. A caption track that joins is then not read from before the
    /// restart, the index names its captions so the restart goes back for them.
    pushed: bool,
    teller: rate::Teller,
    /// Samples dropped as malformed since start.
    dropped: u64,
    /// The most a sample past the pool's sized budget takes in an exact buffer.
    exact_max: usize,
    /// An exact buffer went out this pass, which then ends.
    exact_out: bool,
    /// Samples read since the index was published.
    read_since: u64,
    /// `rated` leaves out false keys the published index names.
    stale: bool,
    /// One video sync sample already emitted for the active `SeekMode::Key` seek.
    still_done: bool,
    /// Initial-start hold state.
    hold: Hold,
    /// Entries and captions copied to publish the false keys found, for a test to bound.
    #[cfg(test)]
    pub(crate) copied: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Times the false keys found were left out of the published index for now.
    #[cfg(test)]
    pub(crate) deferred: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hold {
    Off,
    Armed,
    Holding,
}

#[derive(Clone, Copy, Default)]
struct AskCaps {
    bytes: u64,
    ranges: u32,
    small: u32,
    /// The pool's slots at the start, what the samples put out may hold whatever is read ahead.
    slots: u32,
}

/// The most the pool charges for a buffer of `n` bytes, its size class. Powers of two up
/// to 256, then at most a quarter past `n`.
fn charge_of(n: u32) -> u64 {
    let n = u64::from(n);
    if n <= 256 { n.next_power_of_two().max(64) } else { n + n / 4 }
}

/// An index of more entries and captions than this is copied to publish its false keys at
/// most once per a quarter of their count in samples read.
const READS_PER_COPY: u64 = 4;

/// The units a sample is split into at most, the last one takes the rest. One of six blocks has
/// no more than six.
const UNITS_MAX: usize = 16;

/// Entries and captions an index is copied at once with to publish its false keys, twice
/// what a pulled run's entries reach.
const PUBLISH_AT_ONCE: u64 = 2 * crate::mp4::reader::MAX_INDEX_ENTRIES as u64;

/// The bytes of a window of a fragmented movie, a slot of the pool where that is smaller, the
/// most out at once and the part of the pool's bytes they take at most.
const WINDOW: u32 = 256 << 10;
const WINDOW_DEPTH: u64 = 4;
const WINDOWS_PART: u64 = 4;

fn within(n: u64) -> u32 {
    (n - n / 5).min(u64::from(u32::MAX)) as u32
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Own {
    Pushed,
    Whole,
    Shared,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Emit {
    Bounded,
    Exact,
}

fn shifted(ns: u64, shift: i64) -> u64 {
    (i128::from(ns) - i128::from(shift)).clamp(0, i128::from(u64::MAX)) as u64
}

/// Decode time `ticks` and `delay` at `timescale` in ns less `shift`, on the clock of the pts.
/// None below 0, which an unsigned stamp cannot hold.
fn decode_ns(ticks: i64, delay: i64, timescale: u32, shift: i64) -> Option<u64> {
    let ticks = i128::from(ticks) + i128::from(delay);
    let ns = match timescale {
        0 => ticks,
        scale => (ticks * 1_000_000_000).div_euclid(i128::from(scale)),
    };
    u64::try_from(ns - i128::from(shift)).ok()
}

impl Mp4Demux {
    pub const IN: SinkPad = SinkPad(0);

    /// `head` must hold `ftyp` and the whole `moov`, or for a `moov` after the `mdat` those
    /// bytes with the `moov` appended. A malformed head errors in `preroll`.
    // Cold path, once per element.
    #[allow(clippy::disallowed_methods)]
    pub fn new(head: Vec<u8>) -> Self {
        Self {
            head,
            limits: Limits::default(),
            passthrough: false,
            pad_tracks: Vec::new(),
            reader: None, // resolved in `preroll`
            pending: std::collections::VecDeque::new(),
            out_fmt: FormatId(0), // probed at `start`
            reframe_buf: Vec::new(),
            epoch: 0,
            plan: Plan::default(),
            ask_caps: AskCaps::default(),
            feed: None,
            looks: Vec::new(),
            looking: false,
            rated: None,
            shape: IndexShape::default(),
            pushed: false,
            teller: rate::Teller::default(),
            dropped: 0,
            exact_max: EXACT_MAX,
            exact_out: false,
            read_since: 0,
            stale: false,
            still_done: false,
            hold: Hold::Off,
            #[cfg(test)]
            copied: std::sync::Arc::default(),
            #[cfg(test)]
            deferred: std::sync::Arc::default(),
        }
    }

    // Cold path, once per element.
    #[allow(clippy::disallowed_methods)]
    pub fn resolved(reader: Mp4Reader) -> Self {
        let mut d = Self::new(Vec::new());
        d.reader = Some(reader);
        d
    }

    /// Remux mode. NAL tracks go out length-prefixed as stored, led by the raw `avcC`/`hvcC`
    /// record, the shape Matroska wants (RFC 9559 12).
    pub fn passthrough(head: Vec<u8>) -> Self {
        let mut d = Self::new(head);
        d.passthrough = true;
        d
    }

    /// The sample tables `preroll` resolves are held to `limits`. Pass the file length when known.
    pub fn limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// The most a sample past the pool's sized budget takes in a buffer of its own, [`EXACT_MAX`]
    /// and no more. One past it is dropped with a warning and the track's next buffer is marked a
    /// discontinuity.
    pub fn exact_max(mut self, bytes: usize) -> Self {
        self.exact_max = bytes.min(EXACT_MAX);
        self
    }

    /// Holds reads at start until a seek arrives, avoiding wasted I/O at byte 0 on resume.
    pub fn with_held_start(mut self) -> Self {
        self.hold = Hold::Armed;
        self
    }

    /// The tracks discovered during `preroll`, empty before it.
    pub fn track_count(&self) -> usize {
        self.pad_tracks.len()
    }

    /// The src pad a track (0-based index) routes to, if discovered.
    pub fn pad_for(&self, track_index: usize) -> Option<SrcPad> {
        self.pad_tracks.get(track_index).map(|pt| pt.pad)
    }

    /// `bytes` from `off` out in a pooled buffer, one past the pool's sized budget in an exact
    /// buffer of at most `exact_max`.
    fn emit_bounded(
        ctx: &mut Ctx,
        pad: SrcPad,
        stamps: Stamps,
        flags: BufferFlags,
        bytes: &[u8],
        off: usize,
        exact_max: usize,
    ) -> Sent {
        let rest = &bytes[off..];
        if rest.is_empty() {
            return Sent::Out;
        }
        let (buf, sent) = match ctx.try_alloc_sized(rest.len()) {
            Ok(Some(buf)) => (buf, Sent::Out),
            Ok(None) if grow(ctx).is_some() => match ctx.try_alloc_sized(rest.len()) {
                Ok(Some(buf)) => (buf, Sent::Out),
                _ => return Sent::Wait,
            },
            Ok(None) => return Sent::Wait,
            Err(_) => match exact_for(ctx, rest.len(), exact_max) {
                Some(buf) => (buf, Sent::Exact),
                None => return Sent::Dropped,
            },
        };
        Self::fill(ctx, pad, buf, stamps, flags, rest);
        sent
    }

    /// False when the heap refused the buffer.
    fn emit_exact(
        ctx: &mut Ctx,
        pad: SrcPad,
        stamps: Stamps,
        flags: BufferFlags,
        bytes: &[u8],
        off: usize,
    ) -> bool {
        let rest = &bytes[off..];
        if rest.is_empty() {
            return true;
        }
        let Some(buf) = ctx.alloc_exact(rest.len()) else {
            let (element, error) = (ctx.element(), ctx.exact_refused(rest.len()));
            ctx.post(BusMessage::Warning { element, error });
            return false;
        };
        Self::fill(ctx, pad, buf, stamps, flags, rest);
        true
    }

    fn fill(
        ctx: &mut Ctx,
        pad: SrcPad,
        mut buf: Buffer,
        stamps: Stamps,
        flags: BufferFlags,
        bytes: &[u8],
    ) {
        buf.memory.as_mut_full()[..bytes.len()].copy_from_slice(bytes);
        buf.memory.set_len(bytes.len());
        if let Some(t) = stamps.pts {
            buf.pts = Timestamp::from_nanos(t);
        }
        buf.dts = stamps.dts.map_or(Timestamp::NONE, Timestamp::from_nanos);
        if let Some(d) = stamps.dur {
            buf.duration = Timestamp::from_nanos(d);
        }
        buf.flags = flags;
        ctx.out(pad).push(buf);
    }

    fn emit_slice(
        ctx: &mut Ctx,
        pad: SrcPad,
        stamps: Stamps,
        flags: BufferFlags,
        memory: Memory,
        format: FormatId,
    ) {
        let stamp = |ns: Option<u64>| ns.map_or(Timestamp::NONE, Timestamp::from_nanos);
        ctx.out(pad).push(Buffer {
            memory,
            pts: stamp(stamps.pts),
            dts: stamp(stamps.dts),
            duration: stamp(stamps.dur),
            flags,
            format,
            sync: None,
        });
    }

    /// False while the front waits on the pool or once an exact buffer ended the pass.
    fn drain_pending(&mut self, ctx: &mut Ctx) -> bool {
        while let Some(c) = self.pending.pop_front() {
            match c.payload {
                CarryPayload::Owned(bytes) => {
                    let max = self.exact_max;
                    match Self::emit_bounded(ctx, c.pad, c.stamps, c.flags, &bytes, c.off, max) {
                        Sent::Out => {}
                        Sent::Wait => {
                            self.pending.push_front(Carry {
                                pad: c.pad,
                                stamps: c.stamps,
                                flags: c.flags,
                                payload: CarryPayload::Owned(bytes),
                                off: c.off,
                            });
                            return false;
                        }
                        Sent::Exact => {
                            self.exact_out = true;
                            return false;
                        }
                        Sent::Dropped => self.mark_next(c.pad),
                    }
                }
                CarryPayload::Slice(mem) => {
                    Self::emit_slice(ctx, c.pad, c.stamps, c.flags, mem, self.out_fmt);
                }
            }
        }
        true
    }

    /// Bytes of `pad` were dropped, its next buffer is marked a discontinuity.
    fn mark_next(&mut self, pad: SrcPad) {
        match self.pending.iter_mut().find(|carry| carry.pad == pad) {
            Some(next) => next.flags |= BufferFlags::DISCONT,
            None => {
                let track = self.pad_tracks.iter_mut().find(|pt| pt.pad == pad);
                track.into_iter().for_each(|pt| pt.discont = true);
            }
        }
    }

    // Cold path, once per track.
    #[allow(clippy::disallowed_methods)]
    fn track_wiring(
        track: &crate::mp4::reader::Track,
        entry: &SampleEntry,
        passthrough: bool,
    ) -> Result<(&'static str, Vec<u8>, Reframer), Mp4Error> {
        if passthrough && codec::is_nal_entry(&entry.kind) {
            let k = &entry.kind;
            if entry.config_record.is_empty() {
                return Err(Mp4Error::NoConfigRecord { entry: *k });
            }
            let is_hevc = crate::mp4::codec::is_hevc_entry(k);
            let family = if is_hevc { "h265/hvcc" } else { "h264/avcc" };
            return Ok((family, entry.config_record.clone(), Reframer::Passthrough));
        }
        let mut head = entry.codec_head.clone();
        if entry.family == "opus" {
            let delay_ns = crate::mp4::reader::ticks_to_ns(track.delay_ticks(), track.timescale);
            skip_the_edit(&mut head, delay_ns);
        }
        Ok((entry.family, head, entry.reframer))
    }

    fn announce_of(
        track: &crate::mp4::reader::Track,
        entry: &SampleEntry,
        family: &'static str,
        passthrough: bool,
    ) -> Announce {
        let duration_ns = if passthrough { track.duration_ns } else { 0 };
        let audio = matches!(family, "opus" | "aac" | "ac3" | "eac3" | "flac" | "mp3" | "alac")
            || entry.sample_rate != 0
            || entry.channels != 0;
        if codec::is_video_family(entry.family) {
            Announce::Video {
                width: if entry.width != 0 { entry.width } else { track.width },
                height: if entry.height != 0 { entry.height } else { track.height },
                duration_ns,
                colour: entry.colour,
                rotation: track.rotation,
            }
        } else if audio {
            Announce::Audio {
                rate: entry.sample_rate,
                channels: entry.channels,
                duration_ns,
                delay_ns: crate::mp4::reader::ticks_to_ns(track.delay_ticks(), track.timescale),
                sample: entry.pcm.map(|p| p.sample),
            }
        } else {
            Announce::Bare
        }
    }

    fn can_store_entry(entry: &SampleEntry, passthrough: bool) -> bool {
        if passthrough || !codec::is_nal_entry(&entry.kind) || entry.config_record.is_empty() {
            return false;
        }
        let is_hevc = crate::mp4::codec::is_hevc_entry(&entry.kind);
        matches!(entry.reframer, Reframer::Nal { .. })
            && profluens_codec_parsers::record::nal_head_from_config(&entry.config_record, is_hevc)
                .is_ok()
    }

    fn rewire(
        ctx: &Ctx,
        pad_tracks: &mut [PadTrack],
        tracks: &[crate::mp4::reader::Track],
        passthrough: bool,
    ) {
        for (pt, track) in pad_tracks.iter_mut().zip(tracks) {
            pt.entry = 0;
            pt.can_store = Self::can_store_entry(&track.entry, passthrough);
            let stored = passthrough || (pt.stored && pt.can_store);
            let Ok((family, codec_head, reframer)) =
                Self::track_wiring(track, &track.entry, stored)
            else {
                let (id, fourcc) = (track.track_id, track.entry.kind);
                log!(ctx, Level::Warn, "rewire_failed", track = id, fourcc = fourcc);
                continue;
            };
            (pt.family, pt.codec_head, pt.reframer) = (family, codec_head, reframer);
            pt.announce = Self::announce_of(track, &track.entry, family, passthrough);
            (pt.timescale, pt.delay_ticks, pt.started) =
                (track.timescale, track.delay_ticks(), false);
            (pt.text, pt.duration_ns) = (text_of(&track.entry), track.duration_ns);
            (pt.pcm, pt.cut_from) = (pcm_of(&track.entry), track.cut_from());
        }
    }

    fn check(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        let Some(reader) = self.reader.as_mut() else {
            return Ok(());
        };
        let Some(error) = reader.take_error() else {
            return Ok(());
        };
        let element = ctx.element();
        let error = Error::element_failed(element, error);
        if reader.is_lost() {
            return Err(error);
        }
        ctx.post(BusMessage::Warning { element, error });
        Ok(())
    }

    /// The next sample out, its keyframe flag from its NAL types.
    fn next_sample(
        &mut self,
        ctx: &Ctx,
        pulled: bool,
        back: bool,
    ) -> Option<(ResolvedSample, Own)> {
        loop {
            let (mut s, own, index) = self.read_sample(ctx, pulled)?;
            self.read_since = self.read_since.saturating_add(1);
            let Some(reader) = self.reader.as_mut() else { return Some((s, own)) };
            match reader.keyed(s.track_index, index, s.sync, s.payload.data(), back) {
                Keyed::Put { key } => {
                    s.sync = key;
                    s.hidden |= reader.leads(&s);
                    return Some((s, own));
                }
                Keyed::Skip => log!(ctx, Level::Debug, "key_wait", track = s.track_index),
                Keyed::Back => {
                    let at = index.map_or(u64::MAX, |id| id.offset());
                    log!(ctx, Level::Debug, "key_back", track = s.track_index, at = at);
                    self.unplan_all();
                }
            }
        }
    }

    /// The next sample once the stream is over, those it ended inside passed as a pull drops them.
    /// One with whole samples behind it has a broken size and is said, a stream that just ends is
    /// not.
    fn last_sample(&mut self, ctx: &mut Ctx, pulled: bool) -> Option<(ResolvedSample, Own)> {
        let mut cut = None;
        loop {
            // nothing more is read at the end, a landing cannot go back
            let next = self.next_sample(ctx, pulled, false);
            if let (Some(_), Some(len)) = (&next, cut) {
                self.cut_short(ctx, len);
            }
            if next.is_some() || pulled {
                return next;
            }
            cut = Some(self.reader.as_mut()?.skip_cut()?);
        }
    }

    /// The next sample read and its index in the tables, None for a fragment's.
    fn read_sample(
        &mut self,
        ctx: &Ctx,
        pulled: bool,
    ) -> Option<(ResolvedSample, Own, Option<crate::mp4::reader::SampleId>)> {
        if pulled {
            return loop {
                let p = self.plan.pop_ready()?;
                let s = p.sample;
                let (payload, own) = match p.state {
                    State::Ready(mem, true) => (SamplePayload::Slice(mem), Own::Whole),
                    State::Ready(mem, false) => (SamplePayload::Slice(mem), Own::Shared),
                    State::Empty => (SamplePayload::Copied(empty()), Own::Pushed),
                    State::Dropped => {
                        let track = self.pad_tracks.get_mut(s.track());
                        track.into_iter().for_each(|pt| pt.discont = true);
                        continue;
                    }
                    State::Waiting => continue,
                };
                let (track_index, pts, dts, sync, hidden) =
                    (s.track(), s.pts(), s.dts(), s.sync(), s.hidden());
                let reader = self.reader.as_ref();
                let span = reader.and_then(|r| r.span_at(p.index));
                let entry = reader.map_or(0, |r| r.entry_at(p.index));
                let mut s =
                    ResolvedSample { track_index, pts, dts, sync, hidden, span, entry, payload };
                if let Some(reader) = reader
                    && reader.steps_back(track_index)
                {
                    s = cut_pcm(s, reader, p.index);
                }
                break Some((s, own, Some(p.index)));
            };
        }
        let reader = self.reader.as_mut()?;
        let s = reader.next_sample()?;
        if reader.init_epoch() != self.epoch {
            self.epoch = reader.init_epoch();
            log!(ctx, Level::Debug, "init_changed", epoch = self.epoch);
            Self::rewire(ctx, &mut self.pad_tracks, reader.tracks(), self.passthrough);
        }
        Some((s, Own::Pushed, reader.last_index()))
    }

    /// The track a Key seek shows one picture of, the first video linked.
    fn still_track(&self, ctx: &Ctx) -> Option<usize> {
        self.pad_tracks.iter().position(|pt| pt.linked && pt.video).filter(|_| ctx.still())
    }

    /// False while something waits on the pool or once an exact buffer ended the pass.
    fn drain(&mut self, ctx: &mut Ctx) -> bool {
        self.exact_out = false;
        if !self.drain_pending(ctx) {
            return false;
        }
        if self.still_done {
            return true;
        }
        let pulled = self.planned(ctx);
        let still = self.still_track(ctx);
        while let Some((s, own)) = self.next_sample(ctx, pulled, pulled) {
            if still.is_some_and(|track| track != s.track_index || !s.sync) {
                continue;
            }
            let (free, emitted) = self.put_units(ctx, s, own, Emit::Bounded);
            if still.is_some() && emitted {
                self.still_done = true;
                self.plan.reset().for_each(drop);
                return free;
            }
            if !free {
                return false;
            }
        }
        true
    }

    /// [`Self::put_sample`], an E-AC-3 sample a unit at a time. A sample holds six blocks of every
    /// substream (ETSI TS 102 366 F.2), several units where their frames have fewer. A remux keeps
    /// it whole.
    fn put_units(&mut self, ctx: &mut Ctx, s: ResolvedSample, own: Own, how: Emit) -> (bool, bool) {
        let data = s.payload.data();
        let several = |pt: &&PadTrack| {
            pt.family == "eac3" && ac3::unit(data).is_some_and(|first| first.len < data.len())
        };
        let track = self.pad_tracks.get(s.track_index).filter(|_| !self.passthrough);
        match track.filter(several).map(|pt| pt.timescale) {
            Some(timescale) => self.put_split(ctx, s, own, (how, timescale)),
            None => self.put_sample(ctx, s, own, how),
        }
    }

    // Out of line, few files have such samples.
    #[cold]
    fn put_split(
        &mut self,
        ctx: &mut Ctx,
        s: ResolvedSample,
        own: Own,
        (how, timescale): (Emit, u32),
    ) -> (bool, bool) {
        let own = if own == Own::Whole { Own::Shared } else { own };
        let (mut at, mut samples, mut done) = (0, 0, (true, false));
        for left in (0..UNITS_MAX).rev() {
            let rest = &s.payload.data()[at..];
            let Some(mut unit) = ac3::unit(rest) else { break };
            let ticks = |samples: u32| {
                (u64::from(samples) * u64::from(timescale) / u64::from(unit.rate.max(1))) as i64
            };
            let (from, mut to) = (ticks(samples), ticks(samples + unit.samples));
            if left == 0 && unit.len < rest.len() {
                (unit.len, to) = (rest.len(), to.max(s.span.unwrap_or(0)));
            }
            let payload = match &s.payload {
                SamplePayload::Slice(mem) => mem.slice(at, unit.len).map(SamplePayload::Slice),
                // a pushed one that lay over two buffers
                #[allow(clippy::disallowed_methods)]
                SamplePayload::Copied(data) => {
                    Some(SamplePayload::Copied(data[at..at + unit.len].to_vec()))
                }
            };
            let Some(payload) = payload else { break };
            let (pts, dts) = (s.pts.saturating_add(from), s.dts.saturating_add(from));
            let part = ResolvedSample { pts, dts, span: Some(to - from), payload, ..s };
            let (free, emitted) = self.put_sample(ctx, part, own, how);
            done = (free, done.1 | emitted);
            (at, samples) = (at + unit.len, samples + unit.samples);
        }
        done
    }

    /// While anything is parked a sample parks behind it, so a pad's bytes never leave out of
    /// order. Returns `(free, emitted)` where `free` is false while something waits or once an
    /// exact buffer ended the pass, and `emitted` is true when a non-empty media buffer was
    /// pushed or parked.
    fn put_sample(
        &mut self,
        ctx: &mut Ctx,
        mut s: ResolvedSample,
        own: Own,
        how: Emit,
    ) -> (bool, bool) {
        let fmt = self.out_fmt;
        // nothing to put out, so it starts no pad and leaves a discontinuity to the next. One past
        // the end of a file is not told from one inside
        if s.payload.data().is_empty()
            && self.pad_tracks.get(s.track_index).is_some_and(|pt| pt.text.is_none())
        {
            return (self.pending.is_empty() && !self.exact_out, false);
        }
        if self.pad_tracks.get(s.track_index).is_some_and(|pt| pt.entry != s.entry)
            && !self.turn(ctx, s.track_index, s.entry)
        {
            return (self.pending.is_empty() && !self.exact_out, false);
        }
        let turned = match self.pad_tracks.get(s.track_index) {
            // ahead of the sample the pad starts with, which the answer frames
            Some(pt) if !pt.started => self.wire(ctx, s.track_index),
            _ => false,
        };
        let Self {
            reader,
            pad_tracks,
            pending,
            reframe_buf,
            passthrough,
            dropped,
            exact_out,
            exact_max,
            ..
        } = self;
        let (ended, exact_max) = (exact_out, *exact_max);
        let shift = reader.as_ref().map_or(0, |r| r.shift_ns());
        let (idx, sync) = (s.track_index, s.sync);
        let Some(pt) = pad_tracks.get_mut(idx) else {
            return (true, false);
        };
        if let Some(pcm) = pt.pcm
            && s.pts.saturating_add(pt.delay_ticks) < pt.cut_from
        {
            s = cut_ahead(s, pt.cut_from, pcm, pt.timescale);
        }
        // the tables start a caption up at the first edit there, a fragment states it whole
        if pt.text.is_some() && s.pts < pt.cut_from {
            let rest = s.span.map(|span| span.saturating_sub(pt.cut_from.saturating_sub(s.pts)));
            if rest.is_some_and(|rest| rest <= 0) {
                return (true, false);
            }
            (s.pts, s.dts, s.span) = (pt.cut_from, pt.cut_from, rest);
        }
        let mut out = Outbox { pending, ended, exact_max };
        let pts_ns =
            crate::mp4::reader::ticks_to_ns(s.pts.saturating_add(pt.delay_ticks), pt.timescale);
        let pts_ns = Some(shifted(pts_ns, shift));
        let dts_ns = decode_ns(s.dts, pt.delay_ticks, pt.timescale, shift);
        // an audio sample's span is the ticks its frame decodes to, video states none
        let dur_ns = s.span.map(|ticks| crate::mp4::reader::ticks_to_ns(ticks, pt.timescale));
        let dur_ns = match pt.family {
            "opus" => dur_ns.map(|ns| opus_span(ns, s.payload.data(), pt.timescale)),
            _ => dur_ns,
        };
        let stamps = Stamps { pts: pts_ns, dts: dts_ns, dur: dur_ns };
        // DELTA is explicit. Untagged reads as unknown, which a muxer defaults to keyframe.
        let mut flags = if sync { BufferFlags::KEYFRAME } else { BufferFlags::DELTA };
        if s.hidden {
            flags |= BufferFlags::DECODE_ONLY;
        }
        if std::mem::take(&mut pt.discont) {
            flags |= BufferFlags::DISCONT;
        }
        if !pt.started {
            pt.started = true;
            let (pad, family, ann) = (pt.pad, pt.family, pt.announce);
            let head = std::mem::take(&mut pt.codec_head);
            Self::announce(ctx, pad, family, ann, turned || pt.stored);
            if !head.is_empty() && how == Emit::Exact {
                Self::emit_exact(ctx, pad, Stamps::at(pts_ns), BufferFlags::HEADER, &head, 0);
            } else if !head.is_empty() {
                let header = (pad, Stamps::at(pts_ns), BufferFlags::HEADER);
                out.send(ctx, header, Bytes::Owned(head));
            }
        }
        let (pad, reframer) = (pt.pad, pt.reframer);
        if let Some(kind) = pt.text {
            // A cue shows to the next sample of its track, the last to the track's end.
            let end =
                pts_ns.filter(|_| pt.duration_ns != 0).map(|at| pt.duration_ns.saturating_sub(at));
            let dur_ns = dur_ns.or(end).filter(|d| *d != 0);
            let data = s.payload.data();
            pt.discont |= Self::put_cues(
                ctx,
                &mut out,
                (pad, kind),
                Stamps { dur: dur_ns, ..stamps },
                flags,
                data,
                (how, reframe_buf),
            );
            return (out.free(), false);
        }
        if pt.reorder.is_some() {
            let cause = match reframer.reframe_into(s.payload.data(), reframe_buf) {
                Ok(bytes) => {
                    let emitted = Self::put_timed(ctx, &mut out, pt, (stamps, flags), bytes, how);
                    return (out.free(), emitted);
                }
                Err(cause) => cause,
            };
            pt.discont = true;
            return (Self::reframe_failed(ctx, dropped, idx, cause, how), false);
        }
        let mut payload = s.payload;
        let as_is = match (&payload, own) {
            (SamplePayload::Slice(_), Own::Pushed) => matches!(reframer, Reframer::Passthrough),
            (SamplePayload::Slice(mem), Own::Shared) => {
                (*passthrough || mem.len() >= VIEW_MIN) && matches!(reframer, Reframer::Passthrough)
            }
            (SamplePayload::Copied(_), _) => false,
            (SamplePayload::Slice(_), Own::Whole) => {
                let SamplePayload::Slice(mem) = &mut payload else { unreachable!() };
                let n = mem.len();
                reframer.reframe_in_place(&mut mem.as_mut_full()[..n])
            }
        };
        let copy = !as_is && matches!(payload, SamplePayload::Slice(_));
        let stamp = (pad, stamps, flags);
        if !as_is && (copy || !matches!(reframer, Reframer::Passthrough)) {
            return match reframer.reframe_into(payload.data(), reframe_buf) {
                Ok([]) => {
                    pt.discont |= flags.contains(BufferFlags::DISCONT);
                    (out.free(), false)
                }
                Ok(bytes) if how == Emit::Exact => {
                    let ok = Self::emit_exact(ctx, pad, stamps, flags, bytes, 0);
                    pt.discont |= !ok;
                    (true, ok)
                }
                Ok(bytes) => {
                    let sent = out.send(ctx, stamp, Bytes::Lent(bytes));
                    pt.discont |= sent == Sent::Dropped;
                    (out.free(), sent != Sent::Dropped)
                }
                Err(cause) => {
                    pt.discont = true;
                    (Self::reframe_failed(ctx, dropped, idx, cause, how), false)
                }
            };
        }
        let emitted = match payload {
            SamplePayload::Slice(mem) if mem.is_empty() => false,
            SamplePayload::Slice(mem) => {
                out.send_slice(ctx, stamp, mem, (fmt, how));
                true
            }
            SamplePayload::Copied(owned) if owned.is_empty() => false,
            SamplePayload::Copied(owned) if how == Emit::Exact => {
                let ok = Self::emit_exact(ctx, pad, stamps, flags, &owned, 0);
                pt.discont |= !ok;
                ok
            }
            SamplePayload::Copied(owned) => {
                let sent = out.send(ctx, stamp, Bytes::Owned(owned));
                pt.discont |= sent == Sent::Dropped;
                sent != Sent::Dropped
            }
        };
        (out.free(), emitted)
    }

    /// Holds `bytes` until the time its picture shows at is known, `stamps` has the one it decodes
    /// at, and puts out the units whose time is. A still shows its one picture at once. False when
    /// `bytes` holds no unit.
    // Out of line, few tracks are such.
    #[cold]
    fn put_timed(
        ctx: &mut Ctx,
        out: &mut Outbox<'_>,
        pt: &mut PadTrack,
        (stamps, flags): (Stamps, BufferFlags),
        bytes: &[u8],
        how: Emit,
    ) -> bool {
        let Some(reorder) = pt.reorder.as_mut().filter(|_| !bytes.is_empty()) else {
            pt.discont |= flags.contains(BufferFlags::DISCONT);
            return false;
        };
        let held = reorder.push(bytes, stamps.pts, flags, stamps.dur);
        if ctx.still() {
            reorder.show_front();
        }
        Self::put_shown(ctx, out, pt, how);
        held
    }

    #[cold]
    fn put_shown(ctx: &mut Ctx, out: &mut Outbox<'_>, pt: &mut PadTrack, how: Emit) {
        let Some(reorder) = pt.reorder.as_mut() else { return };
        while let Some((pts, unit)) = reorder.front() {
            let stamps = Stamps { dur: unit.duration_ns, ..Stamps::at(Some(pts)) };
            let lost = match how {
                Emit::Exact => !Self::emit_exact(ctx, pt.pad, stamps, unit.flags, unit.bytes, 0),
                Emit::Bounded => {
                    let stamp = (pt.pad, stamps, unit.flags);
                    out.send(ctx, stamp, Bytes::Lent(unit.bytes)) == Sent::Dropped
                }
            };
            pt.discont |= lost;
            reorder.pop();
        }
    }

    /// The tracks ended, the units still held show in the order known.
    fn finish_shown(&mut self, ctx: &mut Ctx) {
        let Self { pad_tracks, pending, exact_out, exact_max, .. } = self;
        let mut out = Outbox { pending, ended: exact_out, exact_max: *exact_max };
        for pt in pad_tracks.iter_mut().filter(|pt| pt.reorder.is_some()) {
            pt.reorder.iter_mut().for_each(|reorder| reorder.finish());
            Self::put_shown(ctx, &mut out, pt, Emit::Exact);
        }
    }

    /// Emits cues for a text sample. Returns true when a discontinuity still needs marking on the
    /// next emitted cue.
    fn put_cues(
        ctx: &mut Ctx,
        out: &mut Outbox<'_>,
        (pad, kind): (SrcPad, FourCc),
        stamps: Stamps,
        flags: BufferFlags,
        data: &[u8],
        (how, scratch): (Emit, &mut Vec<u8>),
    ) -> bool {
        let mut cues: [core::ops::Range<usize>; codec::MAX_CUES] = Default::default();
        let count = codec::text_cues(kind, data, &mut cues);
        let mut discont = flags.contains(BufferFlags::DISCONT);
        for cue in &cues[..count] {
            let text = match &kind {
                b"wvtt" => {
                    codec::vtt_cue(&data[cue.clone()], scratch);
                    &scratch[..]
                }
                b"text" if core::str::from_utf8(&data[cue.clone()]).is_err() => {
                    crate::mp4::ilst::roman_into(&data[cue.clone()], scratch);
                    &scratch[..]
                }
                _ => &data[cue.clone()],
            };
            let cue_flags = if discont {
                BufferFlags::KEYFRAME | BufferFlags::DISCONT
            } else {
                BufferFlags::KEYFRAME
            };
            let failed = match how {
                Emit::Exact => !Self::emit_exact(ctx, pad, stamps, cue_flags, text, 0),
                Emit::Bounded => {
                    out.send(ctx, (pad, stamps, cue_flags), Bytes::Lent(text)) == Sent::Dropped
                }
            };
            discont = failed;
        }
        discont
    }

    fn reframe_failed(
        ctx: &mut Ctx,
        dropped: &mut u64,
        track: usize,
        cause: crate::mkv::ReframeError,
        how: Emit,
    ) -> bool {
        *dropped += 1;
        if how == Emit::Bounded {
            let element = ctx.element();
            let error = Error::element_failed(element, Mp4Error::SampleDropped { track, cause });
            ctx.post(BusMessage::Warning { element, error });
        }
        true
    }

    fn flush_exact(&mut self, ctx: &mut Ctx) {
        let fmt = self.out_fmt;
        while let Some(c) = self.pending.pop_front() {
            match c.payload {
                CarryPayload::Owned(bytes) => {
                    if !Self::emit_exact(ctx, c.pad, c.stamps, c.flags, &bytes, c.off) {
                        self.mark_next(c.pad);
                    }
                }
                CarryPayload::Slice(mem) => {
                    Self::emit_slice(ctx, c.pad, c.stamps, c.flags, mem, fmt)
                }
            }
        }
        if self.still_done {
            return;
        }
        let pulled = self.planned(ctx);
        let still = self.still_track(ctx);
        while let Some((s, own)) = self.last_sample(ctx, pulled) {
            if still.is_some_and(|track| track != s.track_index || !s.sync) {
                continue;
            }
            let (_, emitted) = self.put_units(ctx, s, own, Emit::Exact);
            if still.is_some() && emitted {
                self.still_done = true;
                self.plan.reset().for_each(drop);
                break;
            }
        }
        self.finish_shown(ctx);
    }

    fn plan_ranges(&mut self, ctx: &mut Ctx) {
        let still = self.still_track(ctx);
        if self.still_done
            || self.plan.probing()
            || (still.is_some() && !self.plan.items.is_empty())
        {
            return;
        }
        let Some(mut reader) = self.reader.as_mut() else {
            return;
        };
        let AskCaps { bytes, ranges, small: most, .. } = self.ask_caps;
        // A source that reads in order is asked few long ranges, the samples of every track put
        // out from them, as views or copies. One that reads them at once keeps a sample that is
        // reframed in a buffer of its own, rewritten where it lies.
        let in_order = ctx.pulls_in_order(Self::IN);
        let (pad_tracks, remux) = (&self.pad_tracks, self.passthrough);
        let small = |s: &crate::mp4::reader::Sample| {
            let as_is = pad_tracks
                .get(s.track())
                .is_some_and(|pt| matches!(pt.reframer, Reframer::Passthrough));
            s.size() <= most && (in_order || as_is)
        };
        let gap = if in_order { GAP } else { 0 };
        // The last range may lie past it. Samples of a megabyte go two or three at once, those
        // past the cap one at a time.
        let ahead = if in_order { bytes } else { bytes.min(AHEAD) };
        while ctx.asks_left(Self::IN) > 0
            && self.plan.held < ahead
            && self.plan.ranges < ranges
            && !self.plan.full()
        {
            let Some(first) = next_wanted_for(reader, pad_tracks, still) else {
                // a landing may go back for an earlier sample while one is planned
                let held = reader.is_landing() && !self.plan.items.is_empty();
                // told where the file is no longer than it was known to be, it may be written yet
                if let Some(len) = self.limits.file_len
                    && !held
                    && !self.plan.warned
                    && reader.past_end()
                {
                    match self.plan.end(len + 1) {
                        End::Unknown => return self.probe(ctx, len + 1),
                        End::Past => self.cut_short(ctx, len),
                        End::Held => {}
                    }
                    let Some(again) = self.reader.as_mut() else { return };
                    reader = again;
                }
                if !self.plan.asked_all && !held {
                    reader.landed();
                    self.plan.asked_all = true;
                    ctx.end_asks(Self::IN);
                }
                return;
            };
            // a remux puts samples out as views of their range, a small pool needs many to one
            let run = if in_order && !remux { self.plan.run() } else { RUN };
            let (offset, room) = (first.1.offset(), run.min(within(bytes - self.plan.held)));
            let next = |from: u64| {
                if still.is_some() {
                    return None;
                }
                let next = reader.next_wanted()?;
                Some((next, reader.clear(from, &next.1)))
            };
            let (len, past) = self.plan.join(first, (room, gap), small, next);
            past.inspect(|at| reader.rewind_to(*at));
            if len == 0 {
                self.plan.asked(0);
                if still.is_some() {
                    return;
                }
                continue;
            }
            // A range past what the plan may hold waits for the plan to empty, so the rest of
            // the pool always holds a codec head or a reframed copy.
            if self.plan.held > 0 && self.plan.held + charge_of(len) > bytes {
                reader.rewind(self.plan.unplan());
                return;
            }
            let buf = match ctx.try_alloc_sized(len as usize) {
                Ok(Some(buf)) => buf,
                Ok(None) => {
                    reader.rewind(self.plan.unplan());
                    let Some(more) = grow(ctx) else { return };
                    log!(&*ctx, Level::Debug, "pool_grown", slots = more);
                    self.ask_caps.ranges = (more - more / 4).max(1);
                    continue;
                }
                // A sample past the pool's sized budget is read into a buffer of its own. It
                // is read alone and its charge is past what the plan holds, so it is the only
                // one planned.
                Err(_) => {
                    let end = offset + u64::from(len);
                    let told = self.limits.file_len.is_some_and(|file_len| end <= file_len);
                    let probed = !told && len as usize <= self.exact_max;
                    match self.plan.end(end) {
                        End::Unknown if probed => {
                            reader.rewind(self.plan.unplan());
                            return self.probe(ctx, end);
                        }
                        End::Past if probed => {
                            self.plan.drop_range();
                            if !std::mem::replace(&mut self.plan.warned, true) {
                                let element = ctx.element();
                                let cut = Mp4Error::SamplePastEnd { offset, size: len };
                                let error = Error::element_failed(element, cut);
                                ctx.post(BusMessage::Warning { element, error });
                            }
                            continue;
                        }
                        _ => {}
                    }
                    match exact_for(ctx, len as usize, self.exact_max) {
                        Some(buf) => buf,
                        None => {
                            self.plan.drop_range();
                            continue;
                        }
                    }
                }
            };
            let charge = buf.memory.capacity().min(u32::MAX as usize) as u32;
            let ask = Ask { offset, len, tag: self.plan.next_tag, buf };
            if ctx.ask(Self::IN, ask).is_err() {
                log!(&*ctx, Level::Debug, "ask_refused", at = offset, bytes = len);
                reader.rewind(self.plan.unplan());
                return;
            }
            self.plan.asked(charge);
            if still.is_some() {
                return;
            }
        }
    }

    /// Says which tracks of a pushed file show samples again that are behind.
    fn warn_backwards(&self, ctx: &mut Ctx) {
        let Some(reader) = self.reader.as_ref() else { return };
        for track in reader.tracks().iter().filter(|track| track.goes_back) {
            let (element, refused) = (ctx.element(), EditRefusal::Backwards);
            let error = Mp4Error::EditList { track: track.track_id, refused };
            let error = Error::element_failed(element, error);
            ctx.post(BusMessage::Warning { element, error });
        }
    }

    /// Says once that the file of `len` octets ends ahead of what it states.
    fn cut_short(&mut self, ctx: &mut Ctx, len: u64) {
        if !std::mem::replace(&mut self.plan.warned, true) {
            let element = ctx.element();
            let error = Error::element_failed(element, Mp4Error::CutShort { len });
            ctx.post(BusMessage::Warning { element, error });
        }
    }

    /// Asks the octet before `end`, the plan goes on once it is served.
    fn probe(&mut self, ctx: &mut Ctx, end: u64) {
        let buf = loop {
            match ctx.try_alloc_sized(1) {
                Ok(Some(buf)) => break buf,
                _ if grow(ctx).is_some() => {}
                _ => return,
            }
        };
        let ask = Ask { offset: end - 1, len: 1, tag: self.plan.next_tag, buf };
        if ctx.ask(Self::IN, ask).is_ok() {
            self.plan.probe(end);
        }
    }

    /// The bytes parked in front wait on the pool, and what the plan and the views parked behind
    /// them hold of it goes only after them. Where they never fit beside those, as a codec head
    /// ahead of a sample that takes the whole budget, they go out in a buffer outside the pool.
    /// True when the drain may go on.
    fn unpark(&mut self, ctx: &mut Ctx) -> bool {
        let views = self.pending.iter().filter_map(|carry| match &carry.payload {
            CarryPayload::Slice(mem) => Some(mem.capacity() as u64),
            CarryPayload::Owned(_) => None,
        });
        let held = self.plan.held + views.sum::<u64>();
        let owned = |carry: &mut Carry| matches!(carry.payload, CarryPayload::Owned(_));
        let Some(front) = self.pending.pop_front_if(owned) else { return false };
        let CarryPayload::Owned(bytes) = &front.payload else { return false };
        let (len, budget) = (bytes.len() - front.off, ctx.pool_stats().bytes_budget);
        // with nothing held the consumer's returns serve it
        if held == 0 || held + charge_of(len.min(u32::MAX as usize) as u32) <= budget {
            self.pending.push_front(front);
            return false;
        }
        log!(&*ctx, Level::Debug, "unpooled", bytes = len, held = held, budget = budget);
        if !Self::emit_exact(ctx, front.pad, front.stamps, front.flags, bytes, front.off) {
            self.mark_next(front.pad);
        }
        true
    }

    /// A sample that waits for a slot while the demuxer holds some itself, ranges or windows read
    /// past it or samples parked behind it, grows the pool by those, to the slots of the start
    /// beside them. What it holds never takes the slots the samples put out need, so a consumer
    /// that holds what it took until its other pad is fed, as a muxer does, gets them as from a
    /// pushed run. Samples of windows put out as views keep those too, by [`VIEW_SLOTS`]. Whether
    /// the pool grew.
    fn make_room(&self, ctx: &mut Ctx) -> bool {
        let slice = |carry: &&Carry| matches!(carry.payload, CarryPayload::Slice(_));
        let parked = self.pending.iter().filter(slice);
        let windows = self.feed.as_ref().map_or(0, |feed| {
            let kept = self.reader.as_ref().map_or(0, |reader| reader.retained());
            feed.held() + kept + u32::from(self.looking)
        });
        let own = self.plan.ranges.saturating_add(windows + parked.count() as u32);
        let stats = ctx.pool_stats();
        let (slots, now) = (self.ask_caps.slots, stats.max_slots as u32);
        let mut want = slots.saturating_add(own);
        if self.feed.is_some() && want <= now {
            want = now.saturating_add(1).min(slots.saturating_add(VIEW_SLOTS));
        }
        let grew = want > slots && stats.outstanding >= stats.max_slots && ctx.grow_slot_cap(want);
        if grew {
            log!(&*ctx, Level::Debug, "pool_room", slots = want, held = own);
        }
        grew
    }

    fn pull(&mut self, ctx: &mut Ctx, inputs: &mut Inputs<'_>) -> Result<Flow, Error> {
        while let Some((tag, buf)) = ctx.next_served(Self::IN, inputs) {
            if let (Err(short), false) = (self.plan.served(tag, buf.memory), self.plan.warned) {
                self.plan.warned = true;
                let element = ctx.element();
                ctx.post(BusMessage::Warning {
                    element,
                    error: Error::element_failed(element, short),
                });
            }
        }
        // A full plan of samples that read nothing waits on no range, so it drains here
        loop {
            if !self.drain(ctx) {
                // a pass an exact buffer ended puts out no more
                if !self.exact_out && (self.unpark(ctx) || self.make_room(ctx)) {
                    continue;
                }
                ctx.hold_end();
                return Ok(Flow::Ok);
            }
            if self.still_done {
                return Ok(Flow::Ok);
            }
            self.plan_ranges(ctx);
            if !self.plan.front_ready() {
                return Ok(Flow::Ok);
            }
        }
    }

    /// Whether the samples are read by the tables, each asked where it lies.
    fn planned(&self, ctx: &Ctx) -> bool {
        ctx.pulls(Self::IN) && self.feed.is_none()
    }

    /// Whether a fragmented movie is read in windows, with looks back.
    fn windowed(&self, ctx: &Ctx) -> bool {
        ctx.pulls(Self::IN) && self.feed.is_some()
    }

    /// Reads a fragmented movie in windows, behind the captions its looks back find.
    fn pull_windows(&mut self, ctx: &mut Ctx, inputs: &mut Inputs<'_>) -> Flow {
        if self.still_track(ctx).is_some() {
            self.looks.clear();
        }
        loop {
            if !self.drain(ctx) {
                if !self.exact_out && (self.unpark(ctx) || self.make_room(ctx)) {
                    continue;
                }
                ctx.hold_end();
                return Flow::Ok;
            }
            if self.still_done {
                return Flow::Ok;
            }
            let looks = self.look(ctx);
            let Some(feed) = self.feed.as_mut() else { return Flow::Ok };
            match feed.take(ctx, Self::IN, inputs) {
                Some(Fed::Window { buf, .. }) => {
                    if let Some(reader) = self.reader.as_mut() {
                        reader.push(buf.memory);
                    }
                }
                Some(Fed::Aside { buf, .. }) => {
                    if !self.looked(ctx, buf.memory) {
                        if !self.exact_out {
                            continue;
                        }
                        ctx.hold_end();
                        return Flow::Ok;
                    }
                }
                None => {
                    if !looks {
                        feed.ask(ctx, Self::IN);
                    }
                    // the samples put out keep their windows and nothing is on its way
                    let stuck = match looks {
                        true => !self.looking,
                        false => feed.held() == 0 && !feed.ended(),
                    };
                    if stuck && self.make_room(ctx) {
                        continue;
                    }
                    return Flow::Ok;
                }
            }
        }
    }

    /// Asks the next read of the looks back, one at a time. False once they are over.
    fn look(&mut self, ctx: &mut Ctx) -> bool {
        let (Some(reader), Some(feed)) = (self.reader.as_ref(), self.feed.as_mut()) else {
            return false;
        };
        while let Some(look) = self.looks.first_mut().filter(|_| !self.looking) {
            let Some((at, len)) = reader.look_wants(look) else {
                self.looks.remove(0);
                continue;
            };
            if !ctx.serves_sized(len as usize) {
                look.refused();
                continue;
            }
            if !feed.aside(ctx, Self::IN, at, len, 0) {
                break;
            }
            log!(&*ctx, Level::Debug, "look_back", at = at, bytes = len);
            self.looking = true;
        }
        !self.looks.is_empty()
    }

    /// The bytes of a look back are in, the caption they are goes out. False once the pass ends.
    fn looked(&mut self, ctx: &mut Ctx, mem: Memory) -> bool {
        self.looking = false;
        let (Some(reader), Some(look)) = (self.reader.as_ref(), self.looks.first_mut()) else {
            return true;
        };
        match reader.look_served(look, mem) {
            Some(caption) => self.put_sample(ctx, caption, Own::Shared, Emit::Bounded).0,
            None => true,
        }
    }

    fn unplan_all(&mut self) {
        let unread = self.plan.reset();
        match self.reader.as_mut() {
            Some(reader) => reader.rewind(unread),
            None => unread.for_each(drop),
        }
    }

    // Cold path, once per pad.
    #[allow(clippy::disallowed_methods)]
    /// `sure` for a family the pad turns to or from, its announcement keeps the fields the
    /// pipeline names and loses the others.
    fn announce(ctx: &mut Ctx, pad: SrcPad, family: &'static str, announce: Announce, sure: bool) {
        match announce {
            Announce::Video { width, height, duration_ns, colour, rotation }
                if width != 0 && height != 0 =>
            {
                let mut fields = vec![
                    ("width", ValueDesc::Int(width as i64)),
                    ("height", ValueDesc::Int(height as i64)),
                ];
                if duration_ns != 0 {
                    // Passthrough only, the muxer writes `Info\Duration` from it.
                    fields.push(("duration", ValueDesc::Int(duration_ns as i64)));
                }
                let mut colour_fields =
                    [("", ValueDesc::Int(0)); profluens_video::color::FIELDS.len()];
                let n = colour.write_fields(&mut colour_fields);
                fields.extend_from_slice(&colour_fields[..n]);
                // only where an element declares it, an un-interned name drops the whole
                // announcement
                let turn = profluens_video::color::FIELD_ROTATION;
                if rotation != 0 && ctx.field_id(turn).is_some() {
                    fields.push((turn, ValueDesc::Int(i64::from(rotation))));
                }
                if sure {
                    nameable(ctx, &mut fields);
                }
                ctx.announce_format(pad, family, &fields);
            }
            Announce::Audio { rate, channels, duration_ns, delay_ns, sample }
                if rate != 0 || channels != 0 =>
            {
                let mut fields = vec![
                    ("rate", ValueDesc::Int(rate as i64)),
                    ("channels", ValueDesc::Int(channels as i64)),
                ];
                fields.extend(sample.map(|s| (profluens_audio::FIELD_SAMPLE, ValueDesc::Id(s))));
                if duration_ns != 0 {
                    fields.push(("duration", ValueDesc::Int(duration_ns as i64)));
                }
                if delay_ns != 0 {
                    let delay = delay_ns.min(i64::MAX as u64) as i64;
                    fields.push((crate::mkv::codec::FIELD_DELAY, ValueDesc::Int(delay)));
                }
                ctx.announce_format(pad, family, &fields);
            }
            _ => ctx.announce_format(pad, family, &[]),
        }
    }

    /// Restarts the walk where the source restarted. Video from the sync sample at or before T,
    /// audio from T less its pre-roll, anything else whole.
    // Cold path, once per start and seek.
    #[allow(clippy::disallowed_methods)]
    fn tell_rate(&mut self, ctx: &mut Ctx) {
        let Some(index) = &self.rated else { return };
        self.teller.tell(ctx, Self::IN, |at| {
            // where media is shown again the places between two entries are no octets
            let leg = |at: Timestamp| {
                let before = index.entries.partition_point(|entry| entry.time_ns <= at.0);
                index.entries.get(before.saturating_sub(1)).map(|entry| leg_of(entry.byte))
            };
            // the last entry is read with those of the window behind it
            let around = (at.saturating_sub(rate::WINDOW), at.saturating_add(rate::WINDOW));
            let apart = self.shape.back && leg(around.0) != leg(around.1);
            rate::of_index(index, at).filter(|_| !apart)
        });
    }

    fn restart(&mut self, ctx: &Ctx, target: Option<SeekTarget>) -> Result<(), Error> {
        let windowed = self.windowed(ctx);
        let Some(reader) = self.reader.as_mut() else {
            return Err(Error::element_failed(ctx.element(), Mp4Error::NotPrerolled));
        };
        let looks = &mut self.looks;
        looks.clear();
        match target {
            None => reader.reset_stream(),
            Some(target) => {
                let point = ctx.presentation_point().and_then(|point| point.nanos());
                // ahead of the first key of one video another may show pictures
                let video_from = target.at.nanos().into_iter().chain(point).min().unwrap_or(0);
                let r = reader.seek_stream(target.to_byte, point, video_from);
                let (at, from) = (target.to_byte, r.to_byte);
                log!(ctx, Level::Debug, "seek", target = target.at, at = at, from = from);
                if windowed {
                    looks.extend(reader.looks(point.unwrap_or(video_from), target.to_byte));
                } else if !ctx.pulls(Self::IN) && !ctx.still() {
                    let before = reader.captions_before(point.unwrap_or(video_from), at);
                    if before > 0 {
                        log!(ctx, Level::Warn, "captions_skipped", tracks = before, at = at);
                    }
                }
            }
        }
        for pt in &mut self.pad_tracks {
            (pt.started, pt.discont) = (false, false);
            pt.reorder.iter_mut().for_each(|reorder| reorder.reset());
        }
        for (pt, t) in self.pad_tracks.iter_mut().zip(reader.tracks()) {
            let entry = t.entry_at(pt.entry);
            let wiring = Self::track_wiring(t, entry, self.passthrough || pt.stored);
            pt.codec_head = wiring.map(|(_, head, _)| head).unwrap_or_default();
        }
        self.pending.clear();
        self.plan.reset().for_each(drop);
        self.still_done = false;
        Ok(())
    }
}

impl Mp4Demux {
    /// A seek index of the tables named by stream, kept for the rate teller. With `aside` a
    /// caption track that joins is read from its sample up wherever that is stored, see
    /// [`Mp4Reader::rejoin_up`], so it restarts at the key and the index names no caption.
    fn indexed(
        &mut self,
        mut index: profluens_core::pipeline::Index,
        aside: bool,
    ) -> profluens_core::pipeline::Index {
        if aside {
            index.captions.clear();
            index.uncued.clear();
        }
        let stream = |track: u32| self.pad_tracks.get(track as usize).map(|pt| pt.stream);
        index.stream = index.stream.and_then(stream);
        index.captions.retain_mut(|c| match stream(c.stream) {
            Some(s) => {
                c.stream = s;
                true
            }
            None => false,
        });
        index.uncued.retain_mut(|track| stream(*track).map(|s| *track = s).is_some());
        self.rated = Some(index.clone());
        index
    }

    /// Publishes the index again with the fragments walked past its list, `now` or once they pay
    /// for the copy.
    fn publish_walked(&mut self, ctx: &Ctx, now: bool) {
        if self.reader.as_ref().is_some_and(|reader| reader.walked_due(now)) {
            self.republish(ctx);
        }
    }

    /// A sync sample read was no random access point, the index published last goes without it
    /// from now on.
    fn keys_found(&mut self, ctx: &Ctx) {
        let (Some(reader), Some(index)) = (self.reader.as_mut(), self.rated.as_mut()) else {
            return;
        };
        match reader.drop_false_keys(index) {
            IndexDrop::Same => {}
            IndexDrop::Patched => self.stale = true,
            IndexDrop::Rebuild => return self.republish(ctx),
        }
        self.publish_stale(ctx, false);
    }

    /// Publishes `rated` where it leaves out false keys the published index names, at once
    /// where the copy of its entries and captions is within [`PUBLISH_AT_ONCE`]. A larger one,
    /// a pushed run's that names its captions, is published once the samples read since pay
    /// for the copy, or `now`. Until then a seek planned on a false key found lands on the
    /// next true key past its target, not on the one before.
    fn publish_stale(&mut self, ctx: &Ctx, now: bool) {
        let Some(index) = self.rated.as_ref().filter(|_| self.stale) else { return };
        let size = (index.entries.len() + index.captions.len()) as u64;
        let paid = self.read_since.saturating_mul(READS_PER_COPY) >= size;
        if now || size <= PUBLISH_AT_ONCE || paid {
            #[cfg(test)]
            self.copied.fetch_add(size, std::sync::atomic::Ordering::Relaxed);
            ctx.publish_index(index.clone());
            (self.stale, self.read_since) = (false, 0);
        } else {
            #[cfg(test)]
            self.deferred.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Publishes the index again after a link change, which builds it over every sample only
    /// where the change moves an entry.
    fn relinked(&mut self, ctx: &Ctx) {
        let shape = self.reader.as_ref().map(|reader| shape_of(reader, !self.pushed));
        if shape.is_none_or(|shape| shape == self.shape) {
            // Samples read since may have moved it all the same.
            self.publish_walked(ctx, true);
            self.keys_found(ctx);
            self.publish_stale(ctx, true);
            return;
        }
        self.republish(ctx);
    }

    /// Publishes the index again for the tracks selected now.
    fn republish(&mut self, ctx: &Ctx) {
        let Some(reader) = self.reader.as_mut() else {
            return;
        };
        let on: Vec<bool> = (0..self.pad_tracks.len()).map(|i| reader.is_on(i)).collect();
        self.shape = shape_of(reader, !self.pushed);
        let aside = self.shape.aside;
        let index = reader.seek_index(&|i| on.get(i).is_some_and(|on| *on), !aside);
        let was_uncued = self.rated.as_ref().is_some_and(|rated| !rated.uncued.is_empty());
        let index = self.indexed(index, aside);
        if !was_uncued && !index.uncued.is_empty() {
            log!(ctx, Level::Warn, "captions_uncued", tracks = index.uncued.len());
        }
        ctx.publish_index(index);
        (self.stale, self.read_since) = (false, 0);
    }

    /// A restart drops what the track parked for a full pool, it was read ahead of the restart
    /// and would go out ahead of the codec head and again when read. The other tracks keep
    /// theirs, their gates resume past them.
    fn relink(&mut self, ctx: &Ctx, pad: SrcPad, on: bool, restart: Option<SeekTarget>) {
        let of = |pt: &PadTrack| ctx.stream_pad(pt.stream) == Some(pad);
        let Some(idx) = self.pad_tracks.iter().position(of) else {
            return;
        };
        self.unplan_all();
        self.looks.iter_mut().filter(|look| look.track == idx).for_each(Look::end);
        let windowed = self.windowed(ctx);
        let Some(reader) = self.reader.as_mut() else {
            return;
        };
        match restart.filter(|_| on) {
            Some(target) => {
                let old = self.pad_tracks[idx].pad;
                self.pending.retain(|c| c.pad != pad && c.pad != old);
                let point = target.at.nanos().unwrap_or(0);
                reader.rejoin(idx, target.to_byte, point);
                if windowed {
                    let looks = reader.looks(point, target.to_byte);
                    self.looks.extend(looks.filter(|look| look.track == idx));
                } else if ctx.pulls(Self::IN) {
                    reader.rejoin_up(idx, point);
                }
            }
            None => reader.select(idx, on),
        }
        let is_video = self.pad_tracks[idx].video;
        // a restart ends the still of a Key seek, whichever track it brings
        if is_video || !ctx.still() {
            self.still_done = false;
        }
        let pt = &mut self.pad_tracks[idx];
        (pt.pad, pt.linked, pt.started) = (pad, on, false);
        pt.reorder.iter_mut().for_each(|reorder| reorder.reset());
    }

    /// Wires track `idx` for the consumers its pad has, at the pad's start. Its units leave as
    /// stored where they name that first, as its entry frames them otherwise. Whether the
    /// family turned.
    fn wire(&mut self, ctx: &Ctx, idx: usize) -> bool {
        let track = self.reader.as_ref().and_then(|reader| reader.tracks().get(idx));
        let (Some(track), Some(pt)) = (track, self.pad_tracks.get_mut(idx)) else {
            return false;
        };
        let (was, entry) = (pt.stored, track.entry_at(pt.entry));
        // pictures are ordered by their Annex B units
        pt.can_store = pt.reorder.is_none() && Self::can_store_entry(entry, self.passthrough);
        pt.stored = pt.can_store && takes_stored(ctx, pt.pad, track);
        pt.text = text_of(entry);
        // a track that does not wire keeps its family and goes without a head
        let wiring = Self::track_wiring(track, entry, self.passthrough || pt.stored);
        let (family, head, reframer) = wiring.unwrap_or((pt.family, empty(), pt.reframer));
        (pt.family, pt.codec_head, pt.reframer) = (family, head, reframer);
        pt.announce = Self::announce_of(track, entry, family, self.passthrough);
        was != pt.stored
    }

    /// Samples of track `idx` are of its entry `place` from here on, the pad starts again with
    /// its codec head. False where that is of another codec than the pad was made for, told once
    /// and its samples left out.
    // Cold path, once per change of the sample entry.
    #[cold]
    fn turn(&mut self, ctx: &mut Ctx, idx: usize, place: u16) -> bool {
        let track = self.reader.as_ref().and_then(|reader| reader.tracks().get(idx));
        let (Some(track), Some(pt)) = (track, self.pad_tracks.get_mut(idx)) else {
            return true;
        };
        let entry = track.entry_at(place);
        if entry.family == track.family() {
            (pt.entry, pt.started, pt.pcm) = (place, false, pcm_of(entry));
            return true;
        }
        pt.discont = true;
        if !std::mem::replace(&mut pt.refused, true) {
            let (track, entry) = (track.track_id, entry.kind);
            let element = ctx.element();
            let error = Error::element_failed(element, Mp4Error::OtherCodec { track, entry });
            ctx.post(BusMessage::Warning { element, error });
        }
        false
    }

    /// A pad that left as stored lost its link. What it told is withdrawn, or the next consumer
    /// were first told the stored one, which it may not take.
    fn untell(&mut self, ctx: &mut Ctx, pad: SrcPad) {
        let of = |pt: &PadTrack| pt.stored && ctx.stream_pad(pt.stream) == Some(pad);
        let Some(idx) = self.pad_tracks.iter().position(of) else {
            return;
        };
        ctx.withdraw_format(pad);
        // told again at the pad's next start, whatever its consumer reads
        self.pad_tracks[idx].stored = false;
    }
}

impl Mp4Demux {
    fn greet(&mut self, ctx: &mut Ctx, pad: SrcPad) {
        let Some(idx) = self.pad_tracks.iter().position(|pt| pt.pad == pad) else {
            return;
        };
        let track = self.reader.as_ref().and_then(|reader| reader.tracks().get(idx));
        let pt = &mut self.pad_tracks[idx];
        if track.is_some_and(|t| (pt.can_store && takes_stored(ctx, pad, t)) != pt.stored) {
            // the one that joined reads the other framing, the pad starts again for all of them
            pt.started = false;
            return;
        }
        let stored = self.passthrough || pt.stored;
        let wiring = track.map(|t| Self::track_wiring(t, t.entry_at(pt.entry), stored));
        if let Some(Ok((_, head, _))) = wiring {
            Self::emit_exact(ctx, pad, Stamps::default(), BufferFlags::HEADER, &head, 0);
        }
    }
}

impl Element for Mp4Demux {
    fn desc(&self) -> &'static ElementDesc {
        &DEMUX_DESC
    }

    fn preroll(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        let mut reader = match self.reader.take() {
            Some(reader) => reader,
            None => {
                let r = Mp4Reader::bounded(&self.head, &[], self.limits)
                    .map_err(|e| Error::element_failed(ctx.element(), e))?;
                // the tables hold all the run needs, a big moov stays only once
                drop(std::mem::take(&mut self.head));
                r
            }
        };
        for (i, track) in reader.tracks().iter().enumerate() {
            let (family, codec_head, reframer) =
                Self::track_wiring(track, &track.entry, self.passthrough)
                    .map_err(|e| Error::element_failed(ctx.element(), e))?;
            let announce = Self::announce_of(track, &track.entry, family, self.passthrough);
            log_track(ctx, track, family, announce);
            // remux mode stores every NAL track already, a track without a valid record falls back
            // to Annex B
            let can_store = Self::can_store_entry(&track.entry, self.passthrough);
            let name = format!("src_track{}", track.track_id);
            let stream = ctx.add_stream(Stream {
                kind: match track.kind() {
                    crate::mp4::reader::TrackKind::Video => StreamKind::Video,
                    crate::mp4::reader::TrackKind::Audio => StreamKind::Audio,
                    _ if family.starts_with("subtitle/") => StreamKind::Text,
                    _ => StreamKind::Other,
                },
                codec: track.family(),
                language: match track.language_tag.is_empty() {
                    true => std::str::from_utf8(&track.language).unwrap_or("und").into(),
                    false => track.language_tag.as_str().into(),
                },
                title: track.title.as_str().into(),
                // ffmpeg marks the default track of each kind enabled and clears the
                // others, so `track_enabled` is the default flag here.
                default: track.enabled,
                forced: track.forced,
                disposition: track.disposition,
                channels: track.entry.channels.min(u32::from(u16::MAX)) as u16,
                duration: if track.duration_ns == 0 {
                    Timestamp::NONE
                } else {
                    Timestamp(track.duration_ns)
                },
                sparse: !matches!(
                    track.kind(),
                    crate::mp4::reader::TrackKind::Video | crate::mp4::reader::TrackKind::Audio
                ),
                name: name.into(),
                offers: &DEMUX_SRC_OFFERS,
            });
            // stored for a muxer a unit keeps the times the file has
            #[allow(clippy::disallowed_methods)] // once per track
            let reorder = (track.decode_timed && !self.passthrough).then(|| {
                let retime = Retime::new(Order::Poc, 0, track.codec_head());
                Box::new(Reorder::new(retime, BufferFlags::DELTA))
            });
            self.pad_tracks.push(PadTrack {
                stream,
                pad: SrcPad(u32::MAX),
                timescale: track.timescale,
                family,
                codec_head,
                reframer,
                announce,
                started: false,
                delay_ticks: track.delay_ticks(),
                cut_from: track.cut_from(),
                pcm: pcm_of(&track.entry),
                text: text_of(&track.entry),
                entry: 0,
                refused: false,
                duration_ns: track.duration_ns,
                can_store,
                stored: false,
                discont: false,
                video: track.kind() == crate::mp4::reader::TrackKind::Video,
                nal_rap: matches!(track.family(), "h264/annexb" | "h265/annexb"),
                linked: false,
                reorder,
            });
            if track.elsewhere {
                let (element, track) = (ctx.element(), track.track_id);
                let error = Error::element_failed(element, Mp4Error::Elsewhere { track });
                ctx.post(BusMessage::Warning { element, error });
            }
            let past = track.ends_early.then_some(EditRefusal::PastEnd);
            for refused in past.into_iter().chain(track.edit_refused) {
                let element = ctx.element();
                let error = Error::element_failed(
                    element,
                    Mp4Error::EditList { track: track.track_id, refused },
                );
                ctx.post(BusMessage::Warning { element, error });
            }
            let _ = i;
        }
        let tables = reader.tables();
        if tables.skipped_tracks() > 0 {
            // Traks are left unread only once MAX_TRACKS of them are skipped, so it rides here.
            let (count, unread) = (tables.skipped_tracks(), tables.traks_unread());
            log!(&*ctx, Level::Warn, "tracks_skipped", count = count, unread = unread);
        }
        if let Some(skipped) = tables.track_skipped() {
            let element = ctx.element();
            let error = Error::element_failed(element, skipped);
            ctx.post(BusMessage::Warning { element, error });
        }
        // No pad is linked at the open, the start publishes again for the caption tracks that are
        let aside = !reader.is_fragmented();
        let index = self.indexed(reader.seek_index(&|_| false, !aside), aside);
        self.shape = IndexShape { aside, ..IndexShape::default() };
        log!(
            &*ctx,
            Level::Info,
            "opened",
            tracks = self.pad_tracks.len(),
            samples = tables.sample_count(),
            fragmented = reader.is_fragmented(),
            duration = index.duration,
        );
        match index.entries.len() {
            0 => log!(&*ctx, Level::Warn, "index_empty", complete = index.complete),
            n => log!(&*ctx, Level::Info, "index", entries = n, complete = index.complete),
        }
        if !index.uncued.is_empty() {
            log!(&*ctx, Level::Warn, "captions_uncued", tracks = index.uncued.len());
        }
        ctx.publish_index(index);
        self.reader = Some(reader);
        Ok(())
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        self.out_fmt = ctx.out_format();
        self.dropped = 0;
        let fragmented = self.reader.as_ref().is_some_and(|r| r.is_fragmented());
        let captions = self.reader.as_ref().is_some_and(|r| r.tables().has_captions());
        if self.reader.is_some() && (!fragmented || captions) {
            ctx.want_ranges(Self::IN);
            let stats = ctx.pool_stats();
            let most = |n: u64| n - n / 4;
            let bytes = most(stats.bytes_budget).clamp(1, profluens_core::memory::IO_DEPTH_BYTES);
            let beside = within(stats.bytes_budget.saturating_sub(bytes));
            let small = if self.passthrough { SMALL } else { SMALL.min(beside) };
            let (ranges, slots) = (most(stats.max_slots).max(1) as u32, stats.max_slots as u32);
            self.ask_caps = AskCaps { bytes, ranges, small, slots };
            self.feed = fragmented.then(|| {
                let fit = bytes / WINDOWS_PART / stats.slot_size.max(1);
                Feed::new(WINDOW, fit.min(u64::from(slots / 4)).min(WINDOW_DEPTH) as u32)
            });
        }
        for (i, pt) in self.pad_tracks.iter_mut().enumerate() {
            let pad = ctx.stream_pad(pt.stream);
            pt.pad = pad.unwrap_or(SrcPad(u32::MAX));
            pt.linked = pad.is_some_and(|pad| ctx.pad_linked(pad));
            if let Some(reader) = self.reader.as_mut() {
                reader.select(i, pt.linked);
            }
        }
        self.still_done = false;
        self.relinked(ctx);
        self.restart(ctx, None)
    }

    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let is_start = |from: &SeekTarget| from.to_byte == 0 && from.at == Timestamp::ZERO;
        let reset = ctx.pull_reset(Self::IN);
        if let Some(from) = reset {
            let start = is_start(&from);
            self.hold = match self.hold {
                Hold::Armed if start => Hold::Holding,
                _ => Hold::Off,
            };
            self.unplan_all();
            self.looking = false;
            if !ctx.pulls(Self::IN) {
                self.restart(ctx, ctx.seek_target())?;
            } else if let Some(feed) = &mut self.feed {
                // the file may have grown past where a read came short
                feed.set_end(None);
                feed.restart(from.to_byte);
            }
        }
        if !ctx.pulls(Self::IN) && self.hold == Hold::Armed {
            self.hold = Hold::Holding;
        }
        if self.hold == Hold::Holding {
            return Ok(Flow::Ok);
        }
        // ranges are read in any order, a pushed file in the order stored
        if let Some(reader) = self.reader.as_mut() {
            reader.pace(ctx.pulls(Self::IN));
            // the index names what is shown again once the source is known to go back for it
            if reader.goes_back() != self.shape.back {
                self.republish(ctx);
                // a seek ahead of this pass landed by the first run alone
                if let Some(from) = reset.filter(|from| ctx.pulls(Self::IN) && !is_start(from)) {
                    let at = ctx.presentation_point().unwrap_or(from.at);
                    self.restart(ctx, Some(SeekTarget { at, ..from }))?;
                }
            }
        }
        if ctx.pulls(Self::IN) {
            let flow = match self.windowed(ctx) {
                true => Ok(self.pull_windows(ctx, &mut inputs)),
                false => self.pull(ctx, &mut inputs),
            };
            self.check(ctx)?;
            self.publish_walked(ctx, false);
            self.keys_found(ctx);
            if self.still_done {
                self.publish_stale(ctx, true);
            }
            self.tell_rate(ctx);
            return flow;
        }
        if !self.pushed {
            self.pushed = true;
            self.warn_backwards(ctx);
            if self.reader.as_ref().is_some_and(|r| !r.is_fragmented() || r.tables().has_captions())
            {
                self.republish(ctx);
            }
        }
        // Backpressure. Consume input only while emission keeps up.
        let drained = self.drain(ctx);
        self.check(ctx)?;
        if !drained {
            ctx.hold_end();
            return Ok(Flow::Ok);
        }
        if self.still_done {
            return Ok(Flow::Ok);
        }
        while let Some(buf) = inputs.pop() {
            // Retaining the chunk keeps its pool slot outstanding, the demuxer's backpressure.
            if let Some(reader) = self.reader.as_mut() {
                if buf.flags.contains(BufferFlags::SEGMENT) {
                    let reset = buf.flags.contains(BufferFlags::DISCONT);
                    log!(&*ctx, Level::Debug, "segment", reset = reset, pts = buf.pts);
                    reader.mark(reset, buf.pts.nanos(), buf.dts.nanos());
                }
                reader.push(buf.memory);
            }
            let drained = self.drain(ctx);
            self.check(ctx)?;
            if !drained {
                ctx.hold_end();
                break;
            }
            if self.still_done {
                break;
            }
        }
        self.publish_walked(ctx, false);
        self.keys_found(ctx);
        if self.still_done {
            self.publish_stale(ctx, true);
        }
        self.tell_rate(ctx);
        Ok(Flow::Ok)
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        match event {
            Event::Eos => {
                if let Some(reader) = self.reader.as_mut() {
                    // a still leaves the rest unread
                    if !self.still_done {
                        reader.finish();
                    }
                }
                self.flush_exact(ctx);
                self.publish_walked(ctx, true);
                self.publish_stale(ctx, true);
                let known = self.limits.file_len.filter(|_| !self.planned(ctx) && !self.still_done);
                if let Some(len) = known
                    && self.reader.as_ref().is_some_and(|reader| reader.cut_at(len))
                {
                    self.cut_short(ctx, len);
                }
                match self.dropped {
                    0 => log!(&*ctx, Level::Info, "eos", tracks = self.pad_tracks.len()),
                    n => {
                        log!(&*ctx, Level::Warn, "eos", tracks = self.pad_tracks.len(), dropped = n)
                    }
                }
            }
            Event::FlushStart => {
                log!(&*ctx, Level::Debug, "flush", seek = ctx.seek_target().is_some());
                self.hold = Hold::Off;
                self.publish_walked(ctx, true);
                self.publish_stale(ctx, true);
                self.teller.restart();
                self.restart(ctx, ctx.seek_target())?;
            }
            Event::SrcLinked { pad, on, restart } => {
                if !*on {
                    self.untell(ctx, *pad);
                }
                self.relink(ctx, *pad, *on, *restart);
                self.relinked(ctx);
            }
            Event::SrcJoined { pad } => self.greet(ctx, *pad),
            _ => {}
        }
        Ok(())
    }

    fn stop(&mut self, ctx: &mut Ctx) {
        self.flush_exact(ctx);
        if let Some(reader) = self.reader.as_mut() {
            reader.reset_stream();
        }
        self.pending.clear();
        self.plan.reset().for_each(drop);
        self.still_done = false;
        self.hold = Hold::Off;
    }
}

fn shape_of(reader: &Mp4Reader, aside: bool) -> IndexShape {
    let mut captions = [0; MAX_TRACKS / 64];
    for track in reader.captions_on() {
        captions[track / 64] |= 1 << (track % 64);
    }
    IndexShape { captions, aside, back: reader.goes_back() }
}

fn next_wanted_for(
    reader: &mut Mp4Reader,
    pad_tracks: &[PadTrack],
    still: Option<usize>,
) -> Option<(crate::mp4::reader::SampleId, crate::mp4::reader::Sample)> {
    loop {
        let candidate = reader.next_wanted()?;
        let Some(track) = still else { return Some(candidate) };
        let sample = &candidate.1;
        if sample.track() != track {
            continue;
        }
        let Some(pt) = pad_tracks.get(sample.track()) else {
            continue;
        };
        if sample.size() > 0 && (sample.sync() || pt.nal_rap) {
            return Some(candidate);
        }
    }
}

fn log_track(ctx: &Ctx, track: &crate::mp4::reader::Track, family: &'static str, ann: Announce) {
    let (id, fourcc) = (track.track_id, track.entry.kind);
    if family == FAMILY_BYTES {
        log!(ctx, Level::Warn, "track_unknown", track = id, fourcc = fourcc);
        return;
    }
    match ann {
        Announce::Video { width, height, .. } => {
            log!(
                ctx,
                Level::Info,
                "track",
                track = id,
                fourcc = fourcc,
                width = width,
                height = height
            )
        }
        Announce::Audio { rate, channels, .. } => {
            log!(
                ctx,
                Level::Info,
                "track",
                track = id,
                fourcc = fourcc,
                rate = rate,
                channels = channels
            )
        }
        Announce::Bare => {
            log!(ctx, Level::Info, "track", track = id, family = family, fourcc = fourcc)
        }
    }
}

// Cold path, only on pool exhaustion.
#[allow(clippy::disallowed_methods)]
fn own_remainder(bytes: &[u8], off: usize) -> Vec<u8> {
    bytes[off..].to_vec()
}

/// The payload of a sample of no bytes. `Vec::new` allocates nothing.
#[allow(clippy::disallowed_methods)]
fn empty() -> Vec<u8> {
    Vec::new()
}
