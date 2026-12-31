//! `MkvMux` and `MkvDemux`, the Matroska elements around the writer and the reader.

use profluens_core::batch::Inputs;
#[cfg(feature = "mkv_demux")]
use profluens_core::buffer::Buffer;
use profluens_core::buffer::BufferFlags;
#[cfg(feature = "mkv_demux")]
use profluens_core::bus::BusMessage;
use profluens_core::ctx::Ctx;
#[cfg(feature = "mkv_demux")]
use profluens_core::ctx::{SeekTarget, Stream, StreamKind};
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
#[cfg(feature = "mkv_mux")]
use profluens_core::format::{ConstraintDesc, FieldDesc, FixedFormat, Value};
use profluens_core::format::{OfferDesc, ValueDesc};
#[cfg(feature = "mkv_mux")]
use profluens_core::id::FormatId;
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::log;
use profluens_core::log::Level;
use profluens_core::memory::Memory;
#[cfg(feature = "mkv_demux")]
use profluens_core::memory::{EXACT_MAX, RESERVE_FLOOR, SIZED_TOP};
#[cfg(feature = "mkv_demux")]
use profluens_core::pipeline::{Caption, Index, IndexEntry};
#[cfg(feature = "mkv_demux")]
use profluens_core::pull::Ask;
#[cfg(feature = "mkv_demux")]
use profluens_core::rate;
#[cfg(feature = "mkv_demux")]
use profluens_core::time::Timestamp;

#[cfg(feature = "mkv_demux")]
use profluens_codec_parsers::rap::{NalSyntax, length_size, random_access};

#[cfg(feature = "mkv_demux")]
use crate::mkv::codec::{self, NalFraming, Reframer, Unstated};
#[cfg(feature = "mkv_mux")]
use crate::mkv::config::{self, SampleError};
#[cfg(feature = "mkv_demux")]
use crate::mkv::cued::{BLOCK_FIRST, Below, Cued, CuedFrame, Passed, Place, Ref};
#[cfg(feature = "mkv_demux")]
use crate::mkv::cues::Cues;
#[cfg(feature = "mkv_demux")]
use crate::mkv::error::DemuxError;
use crate::mkv::error::MkvError;
#[cfg(feature = "mkv_mux")]
use crate::mkv::error::MuxError;
#[cfg(feature = "mkv_demux")]
use crate::mkv::extras::{Extras, MkvExtras, parse_attachments, parse_chapters};
#[cfg(feature = "mkv_demux")]
use crate::mkv::false_keys::{FalseCues, near};
#[cfg(feature = "mkv_demux")]
use crate::mkv::index::{
    BACK_FAR, CAPTION_BYTES, CAPTION_REACH, CaptionSpan, CueEnd, Grown, UP_MAX, audio_lead,
    builds_on, cue_end, cue_ends, cue_entries_of, is_caption, key_track, overlaps, placed, up_at,
    warm_up,
};
#[cfg(feature = "mkv_demux")]
use crate::mkv::lasts::Lasts;
#[cfg(feature = "mkv_mux")]
use crate::mkv::mux_multi::{HeldPools, HeldWaits};
#[cfg(feature = "mkv_demux")]
use crate::mkv::parsed::Parsed;
#[cfg(feature = "mkv_demux")]
use crate::mkv::pull::{Need, PROBE, Plan, Planned, Room, Span, State, Step, Walk, Window};
#[cfg(feature = "mkv_demux")]
use crate::mkv::reader::{
    Frame, MatroskaReader, PTS_NONE, Track, block_addition, block_pts_ns, cues_typical,
    parse_block_header, seek_head_pos,
};
#[cfg(feature = "mkv_mux")]
use crate::mkv::restate::{Guard, Restated, Stated};
#[cfg(feature = "mkv_demux")]
use crate::mkv::sought::Sought;
#[cfg(feature = "mkv_mux")]
use crate::mkv::writer::{MatroskaWriter, MuxOut, TrackConfig};
#[cfg(feature = "mkv_demux")]
use crate::retime::{Order, Reorder, Retime};
#[cfg(any(feature = "mkv_demux", feature = "mkv_mux"))]
use profluens_codec_parsers::config::NalCodec;
#[cfg(feature = "mkv_demux")]
use profluens_codec_parsers::config::annexb_param_sets;
#[cfg(feature = "mkv_mux")]
use profluens_codec_parsers::config::{ConfigError, ParamSets};

#[cfg(feature = "mkv_mux")]
const TRACK: u64 = 1;

/// Largest FLAC head absorbed as CodecPrivate. A block is at most 16 MiB (RFC 9639 section 8.1) and
/// their count is open.
#[cfg(feature = "mkv_mux")]
pub(crate) const MAX_FLAC_HEAD: usize = 64 << 20;

static OFFERS: [OfferDesc; 1] = [OfferDesc::any("bytes")];
/// The sink declares every field and value name its announcements carry, since declaring is what
/// interns them.
#[cfg(feature = "mkv_mux")]
static MUX_SAMPLE_VALUES: [ValueDesc; 6] = [
    ValueDesc::Id("u8"),
    ValueDesc::Id("s8"),
    ValueDesc::Id("s16"),
    ValueDesc::Id("s24"),
    ValueDesc::Id("s32"),
    ValueDesc::Id("f32"),
];
#[cfg(feature = "mkv_mux")]
static MUX_AUDIO_FIELDS: [FieldDesc; 3] = [
    FieldDesc { field: "rate", allowed: ConstraintDesc::Any, preferred: None },
    FieldDesc { field: "channels", allowed: ConstraintDesc::Any, preferred: None },
    FieldDesc {
        field: "sample",
        allowed: ConstraintDesc::Set(&MUX_SAMPLE_VALUES),
        preferred: None,
    },
];
#[cfg(feature = "mkv_mux")]
static MUX_VIDEO_FIELDS: [FieldDesc; 13] = {
    let c = profluens_video::color::COLOR_OFFER_FIELDS;
    [
        FieldDesc { field: "width", allowed: ConstraintDesc::Any, preferred: None },
        FieldDesc { field: "height", allowed: ConstraintDesc::Any, preferred: None },
        FieldDesc { field: "duration", allowed: ConstraintDesc::Any, preferred: None },
        c[0],
        c[1],
        c[2],
        c[3],
        c[4],
        c[5],
        c[6],
        c[7],
        c[8],
        c[9],
    ]
};
#[cfg(feature = "mkv_mux")]
static MUX_SINK_OFFERS: [OfferDesc; 9] = [
    OfferDesc { family: "flac", fields: &MUX_AUDIO_FIELDS },
    OfferDesc { family: "vp8", fields: &MUX_VIDEO_FIELDS },
    OfferDesc { family: "vp9", fields: &MUX_VIDEO_FIELDS },
    OfferDesc { family: "h264/annexb", fields: &MUX_VIDEO_FIELDS },
    OfferDesc { family: "h265/annexb", fields: &MUX_VIDEO_FIELDS },
    OfferDesc { family: "av1", fields: &MUX_VIDEO_FIELDS },
    // Length-prefixed samples led by the raw config record (RFC 9559 section 12).
    OfferDesc { family: "h264/avcc", fields: &MUX_VIDEO_FIELDS },
    OfferDesc { family: "h265/hvcc", fields: &MUX_VIDEO_FIELDS },
    OfferDesc::any("bytes"),
];

#[cfg(feature = "mkv_mux")]
static MUX_SINKS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &MUX_SINK_OFFERS }];
#[cfg(feature = "mkv_mux")]
static MUX_SRCS: [PadDesc; 1] = [PadDesc { name: "src", offers: &OFFERS }];

// Cold path, once at construction.
#[cfg(feature = "mkv_mux")]
#[allow(clippy::disallowed_methods)]
pub(crate) static MUX_DESC: ElementDesc = ElementDesc {
    name: "mkvmux",
    sinks: &MUX_SINKS,
    srcs: &MUX_SRCS,
    props: &[],
    sched: SchedHint::Passive,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: Some(|| Box::new(MkvMux::from_caps())),
    io: false,
    couplings: &[],
};

#[cfg(feature = "mkv_mux")]
enum Setup {
    Fixed,
    AwaitCaps,
    FlacHead {
        head: Vec<u8>,
        scanned: usize,
    },
    NalHead {
        codec_id: &'static str,
        width: u32,
        height: u32,
        duration_ns: Option<u64>,
        colour: Option<crate::mkv::writer::ColourConfig>,
    },
    Built {
        video: BuiltVideo,
        sets: Option<ParamSets>,
    },
}

#[cfg(feature = "mkv_mux")]
#[derive(Clone, Copy)]
pub(crate) struct BuiltVideo {
    pub(crate) framing: Framing,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) duration_ns: Option<u64>,
    pub(crate) colour: Option<crate::mkv::writer::ColourConfig>,
}

#[cfg(all(test, feature = "mkv_mux"))]
thread_local! {
    /// Makes `sample_copy` refuse, as a heap out of memory or a length past the exact cap does.
    pub(crate) static REFUSE_SAMPLE_COPY: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// An exact buffer for a block's length-prefixed copy, refused on demand under test.
#[cfg(feature = "mkv_mux")]
fn sample_copy(ctx: &mut Ctx, len: usize) -> Option<Memory> {
    #[cfg(test)]
    if REFUSE_SAMPLE_COPY.get() {
        return None;
    }
    ctx.alloc_exact(len).map(|buffer| buffer.memory)
}

#[cfg(feature = "mkv_mux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Framing {
    Verbatim,
    AnnexB(NalCodec),
    Av1,
}

#[cfg(feature = "mkv_mux")]
impl Framing {
    /// A frame as its block, `NoPicture` for one with nothing to store.
    pub(crate) fn block(self, ctx: &mut Ctx, mem: Memory) -> Result<Memory, SampleError> {
        match self {
            Framing::Verbatim => Ok(mem),
            Framing::AnnexB(codec) => {
                config::annexb_sample(codec, mem, |len| sample_copy(ctx, len))
            }
            Framing::Av1 => config::av1_sample(mem).ok_or(SampleError::NoPicture),
        }
    }

    pub(crate) fn of(family: &str) -> Option<Framing> {
        match family {
            "h264/annexb" => Some(Framing::AnnexB(NalCodec::H264)),
            "h265/annexb" => Some(Framing::AnnexB(NalCodec::H265)),
            "av1" => Some(Framing::Av1),
            _ => None,
        }
    }
}

#[cfg(feature = "mkv_mux")]
impl BuiltVideo {
    // Cold path, once per track.
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn absorb(
        &self,
        sets: &mut Option<ParamSets>,
        track: u64,
        data: &[u8],
    ) -> Result<Option<TrackConfig>, MuxError> {
        let (codec_id, record, size) = match self.framing {
            Framing::AnnexB(codec) => {
                let sets = sets.get_or_insert_with(|| ParamSets::new(codec));
                sets.absorb(data).map_err(MuxError::Config)?;
                if !profluens_codec_parsers::config::scan(codec, data).vcl {
                    return Ok(None);
                }
                let id =
                    if codec == NalCodec::H264 { "V_MPEG4/ISO/AVC" } else { "V_MPEGH/ISO/HEVC" };
                let record = match sets.record() {
                    // A capture that starts mid-GOP, pictures before the sets cannot be decoded.
                    Err(ConfigError::NoSps | ConfigError::NoPps) => return Ok(None),
                    record => record.map_err(MuxError::Config)?,
                };
                (id, record, sets.size())
            }
            Framing::Av1 => {
                let (record, seq) =
                    profluens_codec_parsers::config::av1c(data).map_err(MuxError::Config)?;
                ("V_AV1", record, Some((seq.max_frame_width, seq.max_frame_height)))
            }
            Framing::Verbatim => return Ok(None),
        };
        let (w, h) = match (self.width, self.height, size) {
            (0, _, Some(wh)) | (_, 0, Some(wh)) => wh,
            (w, h, _) => (w, h),
        };
        if w == 0 || h == 0 {
            // PixelWidth 0 is no Matroska, the caps or the stream must say the size.
            return Err(MuxError::VideoSizeMissing);
        }
        let mut tc = TrackConfig::video(track, codec_id, record, w, h);
        if let Some(v) = tc.video.as_mut() {
            v.colour = self.colour;
        }
        Ok(Some(tc))
    }
}

/// Muxes one track into Matroska, one encoded frame per input buffer.
#[cfg(feature = "mkv_mux")]
pub struct MkvMux {
    track: Option<TrackConfig>,
    setup: Setup,
    writer: Option<MatroskaWriter>,
    done: bool,
    header_done: bool,
    next_ts_ns: u64,
    frame_dur_ns: u64,
    /// The end of the last frame, what the reserved Duration is patched to.
    end_ns: u64,
    out: MuxOut,
    out_off: usize,
    out_fmt: FormatId,
    framing: Framing,
    /// What the TrackEntry was built from, a later announcement is weighed against it.
    guard: Guard,
    /// Frames the writer refused, lost from the file.
    lost: u64,
    waits: HeldWaits,
}

#[cfg(feature = "mkv_mux")]
impl MkvMux {
    pub const IN: SinkPad = SinkPad(0);
    pub const OUT: SrcPad = SrcPad(0);

    /// One `A_FLAC` track from its native FLAC head (`fLaC` + STREAMINFO).
    pub fn flac(
        codec_private: Vec<u8>,
        sampling_frequency: f64,
        channels: u32,
        bit_depth: u32,
    ) -> Self {
        Self::with_track(TrackConfig::flac(
            TRACK,
            codec_private,
            sampling_frequency,
            channels,
            bit_depth,
        ))
    }

    /// An explicit single-track config. The track number is forced to `TRACK`.
    pub fn with_track(mut track: TrackConfig) -> Self {
        track.track_number = TRACK;
        let frame_dur_ns = Self::frame_duration_ns(&track);
        Self {
            track: Some(track),
            setup: Setup::Fixed,
            writer: None,
            done: false,
            header_done: false,
            next_ts_ns: 0,
            frame_dur_ns,
            end_ns: 0,
            out: MuxOut::new(),
            out_off: 0,
            out_fmt: FormatId(0), // probed at `start`
            framing: Framing::Verbatim,
            guard: Guard::default(),
            lost: 0,
            waits: HeldWaits::default(),
        }
    }

    /// A caps-driven muxer, the track built from the upstream announcement.
    pub fn from_caps() -> Self {
        Self {
            track: None,
            setup: Setup::AwaitCaps,
            writer: None,
            done: false,
            header_done: false,
            next_ts_ns: 0,
            frame_dur_ns: 0,
            end_ns: 0,
            out: MuxOut::new(),
            out_off: 0,
            out_fmt: FormatId(0), // probed at `start`
            framing: Framing::Verbatim,
            guard: Guard::default(),
            lost: 0,
            waits: HeldWaits::default(),
        }
    }

    pub fn track(&self) -> Option<&TrackConfig> {
        self.track.as_ref()
    }

    fn configure(&mut self, mut track: TrackConfig, duration_ns: Option<u64>) {
        track.track_number = TRACK;
        self.frame_dur_ns = Self::frame_duration_ns(&track);
        let mut writer = Self::writer_for(&track);
        if let Some(ns) = duration_ns {
            writer.set_duration_ns(ns);
        }
        self.writer = Some(writer);
        self.track = Some(track);
        self.setup = Setup::Fixed;
    }

    /// Cues always on, without them players bisect the Clusters to seek, and a Duration to
    /// patch at the end unless the caps said one.
    // Cold path, once per stream.
    #[allow(clippy::disallowed_methods)]
    fn writer_for(track: &TrackConfig) -> MatroskaWriter {
        let mut writer = MatroskaWriter::new(vec![track.clone()]);
        writer.enable_cues();
        writer.reserve_duration();
        writer
    }

    /// Length of a complete native FLAC head (RFC 9639 section 8), `None` while `b` is a prefix of
    /// one. `scanned` is the resume cursor, zero for a fresh head.
    pub(crate) fn flac_head_len(b: &[u8], scanned: &mut usize) -> Result<Option<usize>, MuxError> {
        if b.len() >= 4 && &b[..4] != b"fLaC" {
            return Err(MuxError::FlacMagic);
        }
        if b.len() > MAX_FLAC_HEAD {
            return Err(MuxError::FlacHeadTooLarge { len: b.len() });
        }
        if b.len() < 4 {
            return Ok(None);
        }
        let mut off = (*scanned).max(4);
        loop {
            if b.len() < off.saturating_add(4) {
                *scanned = off;
                return Ok(None);
            }
            let last = b[off] & 0x80 != 0;
            let len = u32::from_be_bytes([0, b[off + 1], b[off + 2], b[off + 3]]) as usize;
            let next = off + 4 + len;
            if last {
                *scanned = off;
                return Ok(if b.len() >= next { Some(next) } else { None });
            }
            off = next;
        }
    }

    /// Audio params from the STREAMINFO of a native FLAC head (RFC 9639 section 8.2).
    pub(crate) fn flac_streaminfo_params(head: &[u8]) -> Result<(f64, u32, u32), MuxError> {
        let body = head.get(8..).and_then(profluens_codec_parsers::flac::StreamInfo::read);
        let info = body.ok_or(MuxError::FlacHeadShort { len: head.len() })?;
        if head[4] & 0x7f != 0 {
            return Err(MuxError::FlacNotStreamInfo { block_type: head[4] & 0x7f });
        }
        if info.rate == 0 {
            return Err(MuxError::FlacZeroRate);
        }
        Ok((f64::from(info.rate), u32::from(info.channels), u32::from(info.bits)))
    }

    /// The spacing of buffers that carry no PTS, one frame of the codec at the track rate. Video
    /// stays at 0, its frames are stamped upstream.
    pub(crate) fn frame_duration_ns(track: &TrackConfig) -> u64 {
        let samples = match track.codec_id.as_str() {
            CODEC_A_FLAC => 4096.0,
            "A_AAC" => 1024.0,
            "A_OPUS" => 960.0,
            _ => return 0,
        };
        let rate = track.audio.sampling_frequency;
        if rate > 0.0 { (samples * 1_000_000_000.0 / rate) as u64 } else { 0 }
    }

    /// Coalescing, a block header and its payload share a slot where they fit.
    fn drain_out(&mut self, ctx: &mut Ctx) -> bool {
        crate::mkv::drain::drain(&mut self.out, &mut self.out_off, ctx, Self::OUT, self.out_fmt)
    }

    /// Configures the track from an announcement.
    // Cold path, once per stream.
    #[allow(clippy::disallowed_methods)]
    fn on_caps(&mut self, ctx: &Ctx, f: &FixedFormat) -> Result<(), Error> {
        let family = ctx.family_name(f.family).unwrap_or("?").to_owned();
        let dim = |name: &str| {
            ctx.field_id(name).and_then(|id| f.get(id)).and_then(|v| match v {
                Value::Int(n) if n > 0 => Some(n as u32),
                _ => None,
            })
        };
        let duration_ns = ctx.field_id("duration").and_then(|id| f.get(id)).and_then(|v| match v {
            Value::Int(n) if n > 0 => Some(n as u64),
            _ => None,
        });
        let colour = crate::mkv::color_map::colour_from_format(ctx, f);
        match family.as_str() {
            "flac" => self.setup = Setup::FlacHead { head: Vec::new(), scanned: 0 },
            "vp8" | "vp9" => {
                let (Some(w), Some(h)) = (dim("width"), dim("height")) else {
                    return Err(mux_failed(ctx, MuxError::VideoSizeMissing));
                };
                let id = if family == "vp8" { "V_VP8" } else { "V_VP9" };
                let mut tc = TrackConfig::video(TRACK, id, Vec::new(), w, h);
                if let Some(v) = tc.video.as_mut() {
                    v.colour = colour;
                }
                self.configure(tc, duration_ns);
            }
            "h264/avcc" | "h265/hvcc" => {
                let (Some(w), Some(h)) = (dim("width"), dim("height")) else {
                    return Err(mux_failed(ctx, MuxError::VideoSizeMissing));
                };
                let codec_id =
                    if family == "h264/avcc" { "V_MPEG4/ISO/AVC" } else { "V_MPEGH/ISO/HEVC" };
                self.setup = Setup::NalHead { codec_id, width: w, height: h, duration_ns, colour };
            }
            fam if Framing::of(fam).is_some() => {
                let framing = Framing::of(fam).expect("matched");
                let (width, height) = (dim("width").unwrap_or(0), dim("height").unwrap_or(0));
                let video = BuiltVideo { framing, width, height, duration_ns, colour };
                self.setup = Setup::Built { video, sets: None };
            }
            other => {
                return Err(mux_failed(ctx, MuxError::UnsupportedFamily { family: other.into() }));
            }
        }
        Ok(())
    }

    fn drain_out_exact(&mut self, ctx: &mut Ctx) {
        crate::mkv::drain::drain_exact(
            &mut self.out,
            &mut self.out_off,
            ctx,
            Self::OUT,
            self.out_fmt,
        );
    }

    fn finish_stream(&mut self, ctx: &mut Ctx) {
        self.done = true;
        let (seek, duration) = match self.writer.take() {
            Some(mut writer) => {
                let duration = writer.duration_patch(self.end_ns);
                (writer.finalize_scatter(&mut self.out), duration)
            }
            None => (None, None),
        };
        self.drain_out_exact(ctx);
        if self.lost > 0 {
            log!(&*ctx, Level::Error, "frames_lost", count = std::mem::take(&mut self.lost));
        }
        // The SeekHead and Duration patches go after every stream byte.
        for p in [seek, duration].into_iter().flatten() {
            let Some(mut buf) = ctx.alloc_exact(p.bytes.len()) else {
                log!(&*ctx, Level::Error, "exact_refused", bytes = p.bytes.len());
                continue;
            };
            buf.memory.as_mut_full()[..p.bytes.len()].copy_from_slice(&p.bytes);
            buf.memory.set_len(p.bytes.len());
            ctx.push_event(Self::OUT, Event::Patch { offset: p.offset, data: buf.memory });
        }
    }
}

#[cfg(feature = "mkv_mux")]
impl Element for MkvMux {
    fn desc(&self) -> &'static ElementDesc {
        &MUX_DESC
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        if let (Setup::Fixed, Some(track)) = (&self.setup, &self.track) {
            self.writer = Some(Self::writer_for(track));
        }
        self.done = false;
        self.header_done = false;
        (self.next_ts_ns, self.end_ns, self.lost) = (0, 0, 0);
        self.waits = HeldWaits::default();
        self.out.clear();
        self.out_off = 0;
        self.out_fmt = ctx.out_format();
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        if !self.drain_out(ctx) {
            return Ok(Flow::Ok);
        }
        while let Some(buf) = inputs.pop() {
            if self.done {
                break;
            }
            if self.writer.is_none() {
                match &mut self.setup {
                    Setup::FlacHead { head, scanned } => {
                        head.extend_from_slice(buf.memory.data());
                        match Self::flac_head_len(head, scanned).map_err(|e| mux_failed(ctx, e))? {
                            None => continue, // head still incomplete, keep absorbing
                            Some(len) => {
                                if len != head.len() {
                                    // The head must end on a buffer boundary, bytes past it would
                                    // be frames we cannot re-split.
                                    return Err(mux_failed(
                                        ctx,
                                        MuxError::FlacHeadSplit { head: len, buffered: head.len() },
                                    ));
                                }
                                let head = std::mem::take(head);
                                let (rate, channels, bits) = Self::flac_streaminfo_params(&head)
                                    .map_err(|e| mux_failed(ctx, e))?;
                                self.configure(
                                    TrackConfig::flac(TRACK, head, rate, channels, bits),
                                    None,
                                );
                                continue; // the head is CodecPrivate, never a block
                            }
                        }
                    }
                    Setup::NalHead { codec_id, width, height, duration_ns, colour } => {
                        // The first buffer is the raw config record (RFC 9559 section 12).
                        // Cold path, once per stream.
                        #[allow(clippy::disallowed_methods)]
                        let head = buf.memory.data().to_vec();
                        if head.first() != Some(&1) {
                            return Err(mux_failed(
                                ctx,
                                MuxError::ConfigRecord { version: head.first().copied() },
                            ));
                        }
                        let (codec_id, w, h, dur, col) =
                            (*codec_id, *width, *height, *duration_ns, *colour);
                        let mut tc = TrackConfig::video(TRACK, codec_id, head, w, h);
                        if let Some(v) = tc.video.as_mut() {
                            v.colour = col;
                        }
                        self.configure(tc, dur);
                        continue; // the record is CodecPrivate, never a block
                    }
                    Setup::Built { video, sets } => {
                        let video = *video;
                        let built = video
                            .absorb(sets, TRACK, buf.memory.data())
                            .map_err(|e| mux_failed(ctx, e))?;
                        let Some(tc) = built else { continue };
                        self.configure(tc, video.duration_ns);
                        self.framing = video.framing;
                    }
                    Setup::AwaitCaps => {
                        return Err(mux_failed(ctx, MuxError::DataBeforeFormat));
                    }
                    Setup::Fixed => break, // unreachable: Fixed builds the writer at start
                }
            }
            let written = self.track.as_ref().map_or(&[][..], |track| &track.codec_private[..]);
            match self.guard.repeat(&buf, written) {
                Ok(true) => continue, // the head again, already the CodecPrivate
                Ok(false) => {}
                Err(change) => return Err(changed(ctx, change)),
            }
            let (pts, flags, duration) = (buf.pts, buf.flags, buf.duration);
            let block = match self.framing.block(ctx, buf.memory) {
                Ok(block) => block,
                Err(SampleError::NoPicture) => {
                    log!(&*ctx, Level::Trace, "block_empty", pts = pts);
                    continue;
                }
                Err(SampleError::CopyRefused { len }) => {
                    let refused = MuxError::PictureCopyRefused { track: TRACK, len };
                    return Err(mux_failed(ctx, refused));
                }
            };

            let ts_ns = match pts.nanos() {
                None => {
                    let t = self.next_ts_ns;
                    self.next_ts_ns = t.saturating_add(self.frame_dur_ns);
                    t
                }
                Some(t) => {
                    // Keep the synth clock ahead of any real PTS. Saturating, the PTS is untrusted.
                    self.next_ts_ns = t.saturating_add(self.frame_dur_ns);
                    t
                }
            };
            // Untagged means unknown, so a block is a keyframe unless tagged DELTA.
            let keyframe = !flags.contains(BufferFlags::DELTA);
            let dur = duration.nanos().unwrap_or(self.frame_dur_ns);
            self.end_ns = self.end_ns.max(ts_ns.saturating_add(dur));

            let writer = self.writer.as_mut().expect("writer present");

            if !self.header_done {
                // Fails only on a track list it was not built from.
                if writer.write_header_scatter(&mut self.out).is_err() {
                    log!(&*ctx, Level::Error, "header_failed");
                }
                self.header_done = true;
            }

            if writer.write_frame_scatter(&mut self.out, TRACK, ts_ns, block, keyframe).is_err() {
                if self.lost == 0 {
                    log!(&*ctx, Level::Error, "frame_lost", pts = pts);
                }
                self.lost += 1;
            }

            if !self.drain_out(ctx) {
                return Ok(Flow::Ok); // pool dry mid-drain, stop consuming input
            }
        }
        // The open Cluster keeps its frames' slots, a short pool gets them now.
        if let Some(writer) = self.writer.as_mut() {
            let mut held = HeldPools::default();
            for memory in writer.held() {
                held.add(memory);
            }
            if held.lets_go(ctx, &mut self.waits) {
                writer.cut_cluster_scatter(&mut self.out);
                self.drain_out(ctx);
            }
        }
        Ok(Flow::Ok)
    }

    // Cold path, EOS finalize and once-per-stream track config.
    #[allow(clippy::disallowed_methods)]
    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        match event {
            Event::Eos => self.finish_stream(ctx),
            // The first announcement configures, later ones are weighed against it.
            Event::FormatChange(f) => {
                let stated = Stated::of(ctx, f);
                if matches!(self.setup, Setup::AwaitCaps) {
                    self.guard = Guard::built(stated);
                    return self.on_caps(ctx, f);
                }
                // Core already put `f` on the pad, so the track's own announcement is the
                // reference. A restatement of it, a flush or seek re-announces, is harmless.
                match self.guard.restated(ctx, stated, self.writer.is_some()) {
                    Ok(Restated::Same) => {}
                    Ok(Restated::Rebuild) => {
                        // Nothing is built yet, what came in band so far is kept.
                        let carried = std::mem::replace(&mut self.setup, Setup::AwaitCaps);
                        self.on_caps(ctx, f)?;
                        carry(&mut self.setup, carried);
                    }
                    Err(change) => return Err(changed(ctx, change)),
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn stop(&mut self, ctx: &mut Ctx) {
        self.finish_stream(ctx);
        self.out = MuxOut::new();
        self.out_off = 0;
    }
}

const CODEC_A_FLAC: &str = "A_FLAC";

#[cfg(feature = "mkv_demux")]
const FAMILY_FLAC: &str = "flac";

#[cfg(feature = "mkv_demux")]
static DEMUX_PADS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &OFFERS }];

#[cfg(feature = "mkv_demux")]
pub(crate) static DEMUX_DESC: ElementDesc = ElementDesc {
    name: "mkvdemux",
    sinks: &DEMUX_PADS,
    srcs: &[],
    props: &[],
    sched: SchedHint::Passive,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: None,
    io: false,
    couplings: &[],
};

/// The octets of a PCM block of `len` ahead of `discard_ns` of padding, in whole frames of `stride`
/// octets.
#[cfg(feature = "mkv_demux")]
fn unpadded((rate, stride): (f64, u64), len: usize, discard_ns: u64) -> usize {
    // a file may state any rate, two u64 multiply within a u128
    let rate = u128::from(rate.max(0.0) as u64);
    let frames = (u128::from(discard_ns) * rate + 500_000_000) / 1_000_000_000;
    len.saturating_sub(
        usize::try_from(frames.saturating_mul(u128::from(stride))).unwrap_or(usize::MAX),
    )
}

#[cfg(feature = "mkv_demux")]
struct PadTrack {
    track_number: u64,
    stream: u32,
    pad: SrcPad,
    linked: bool,
    last: Option<(u64, u16)>,
    /// The Cluster `last` was walked in.
    last_cluster: u64,
    /// From the byte the walk of a caption track began at to the last Cluster it got to, without
    /// a gap. None since a flush or a link.
    walked: Option<(u64, u64)>,
    family: &'static str,
    codec_head: Vec<u8>,
    reframer: Reframer,
    /// An AVC or HEVC track whose record parsed, its units can leave as stored.
    can_store: bool,
    /// Its units leave as stored, length prefixed and led by the configuration record, as
    /// `h264/avcc` or `h265/hvcc`. Read off the pad's consumers each time the pad starts.
    stored: bool,
    track: Track,
    started: bool,
    kind: Kind,
    /// What times its frames, so a DiscardPadding reaches the decoder.
    lasts: Lasts,
    /// No decoder comes behind it that leaves out what is not to be heard.
    pcm: bool,
    /// An AVC or HEVC track whose record does not parse, its blocks' framing as told so far.
    unstated: Option<Unstated>,
    /// `S_TEXT/WEBVTT`, its cues go in `D_WEBVTT` block form with their settings and identifier.
    webvtt: bool,
    pre_roll_ns: u64,
    /// What a track's keyframes are judged by where its pictures say it themselves.
    keyed_by: Option<KeyedBy>,
    /// The newest stamp read of it since the last restart, put out or not.
    read_to: Option<u64>,
    /// Read past its last block, its pad ended until a restart.
    over: bool,
    gate: Gate,
    held: Vec<Out>,
    gap: Option<u64>,
    /// A track of captions, see `is_caption`.
    caption: bool,
    /// A caption without a duration, waiting for its track's next block to end it, or the start of
    /// a PGS display set, whose rest is in the next blocks.
    cue: Option<Out>,
    pgs: bool,
    /// `cue` is a PGS display set without its end yet.
    open: bool,
    /// The last display set had no end, so none is waited for until one has.
    endless: bool,
    /// A frame of the track was dropped, the next one out is marked a discontinuity.
    discont: bool,
    /// Its blocks are timed in decode order and it may show out of it, its frames held until
    /// their presentation stamps are known. All but the stamps put out goes by the block times.
    reorder: Option<Box<Reorder>>,
}

#[cfg(feature = "mkv_demux")]
impl PadTrack {
    /// The caption that waited, a PGS display set as far as it came.
    fn let_go(&mut self) -> Option<Out> {
        let cue = self.cue.take()?;
        self.endless |= std::mem::take(&mut self.open);
        Some(cue)
    }

    /// A restart went back, the blocks of a display set that waits may come again.
    fn went_back(&mut self) {
        if let Some(cue) = self.cue.as_mut().filter(|_| self.pgs) {
            cue.again = Some(0);
        }
    }

    /// Whether every consumer of the pad names the stored family ahead of Annex B. Then the
    /// blocks go out untouched, neither rewritten here nor scanned for start codes there. A
    /// consumer that takes any family is one of Annex B, as it always was.
    fn takes_stored(&self, ctx: &Ctx) -> bool {
        let Some(stored) = codec::stored_family(self.family).filter(|_| self.can_store) else {
            return false;
        };
        ctx.src_peers_prefer(self.pad, &[self.family, stored]) == Some(stored)
    }

    /// What turns a block into a frame, nothing for units that leave as stored.
    fn framer(&self) -> Reframer {
        if self.stored { Reframer::Passthrough } else { self.reframer }
    }

    /// The family the pad announces.
    fn out_family(&self) -> &'static str {
        codec::stored_family(self.family).filter(|_| self.stored).unwrap_or(self.family)
    }

    /// The framing of its blocks is still to be told by one with parameter sets.
    fn untold(&self) -> bool {
        self.unstated.is_some_and(|told| matches!(told.framing, NalFraming::Untold { .. }))
    }

    /// What turns `block` of a track whose record does not parse into a frame, None to drop it.
    /// The sets of the block that tells the framing are the track's head from then on, a
    /// decoder that starts past them has none else.
    fn told_by(&mut self, block: &[u8]) -> Option<Reframer> {
        let untold = self.untold();
        let unstated = self.unstated.as_mut()?;
        let reframer = unstated.step(block)?;
        if untold {
            let codec = if unstated.hevc { NalCodec::H265 } else { NalCodec::H264 };
            let mut units = empty();
            if let Ok(units) = reframer.reframe_into(block, &mut units) {
                annexb_param_sets(codec, units, &mut self.codec_head);
            }
            self.reorder.iter_mut().for_each(|reorder| reorder.take_sets(&self.codec_head));
        }
        Some(reframer)
    }

    /// The head that leads the pad, the configuration record ahead of units as stored.
    fn head(&mut self) -> &mut Vec<u8> {
        if self.stored { &mut self.track.codec_private } else { &mut self.codec_head }
    }
}

#[cfg(feature = "mkv_demux")]
const GAP_EVERY_NS: u64 = 500_000_000;

/// How far the other tracks run past a caption without a duration before it goes without one.
/// Under the tv's first 2 s window, so a held caption never waits on the credit of its picture.
#[cfg(feature = "mkv_demux")]
const CUE_WAIT_NS: u64 = 1_000_000_000;

#[cfg(feature = "mkv_demux")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Video,
    Audio,
    Other,
}

#[cfg(feature = "mkv_demux")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Gate {
    Open,
    Keyframe {
        from: u64,
    },
    /// Holds the newest block at or before `line`, the presentation point less pre-roll.
    Line {
        line: u64,
    },
    /// Drops what was already put out, up to the `left`th frame of the run stamped `pts`, an
    /// unstamped laced frame counting with the stamped one before it. `inside` is in that run.
    Resume {
        pts: u64,
        left: u16,
        inside: bool,
    },
}

/// What says whether a picture is a keyframe, muxers get the container's flag wrong.
#[cfg(feature = "mkv_demux")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum KeyedBy {
    /// The types of its NAL units, their length size beside the syntax.
    Nal(NalSyntax, u8),
    /// The first bit of its frame tag (RFC 6386 section 9.1). GStreamer's muxer has written
    /// delta pictures as BlockGroups without a ReferenceBlock, a keyframe by RFC 9559.
    Vp8,
}

#[cfg(feature = "mkv_demux")]
impl KeyedBy {
    /// None where the picture does not say.
    fn is_key(self, picture: &[u8]) -> Option<bool> {
        match self {
            KeyedBy::Nal(syntax, size) => random_access(syntax, size, picture),
            KeyedBy::Vp8 => picture.first().map(|tag| tag & 1 == 0),
        }
    }
}

/// The cues a seek walks back past false keyframes of the key track before the video gate takes
/// the container's flag, as ffmpeg trusts it. A false key with a random access point read this
/// many cues before it leaves the index.
#[cfg(feature = "mkv_demux")]
pub const MAX_KEY_BACKS: usize = 2;
/// The least half a still without Cues first goes back from the end of the file for a keyframe.
#[cfg(feature = "mkv_demux")]
const STILL_BACK: u64 = 128 << 10;

/// What became of a false keyframe of the key track.
#[cfg(feature = "mkv_demux")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FalseKey {
    /// Went out as a delta, the video gate open or not at its point.
    Delta,
    /// Would have opened the video gate, held for the walk to go back.
    Held,
    /// Opened the video gate on the container's flag, the steps back spent.
    Taken,
}

/// Pictures are stamped out of order by less than this.
#[cfg(feature = "mkv_demux")]
const RESUME_SLACK: u64 = 10_000_000_000;

/// What a [`Gate`] does with a frame.
#[cfg(feature = "mkv_demux")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Pass {
    Out,
    Drop,
    /// Joins the held lace.
    Hold,
    /// Drops what is held and is held instead.
    Replace,
    /// Goes out after what is held, the gate open.
    Release,
}

/// The gate state machine. `held` is the first held frame's stamp and the count held.
#[cfg(feature = "mkv_demux")]
fn pass(
    gate: &mut Gate,
    kind: Kind,
    (pts, key): (u64, bool),
    held: (Option<u64>, usize),
    tick: u64,
) -> Pass {
    let stamped = pts != PTS_NONE;
    let (verdict, next) = match *gate {
        Gate::Open => (Pass::Out, Gate::Open),
        // A tick of slack, for a muxer that rounded the cue and block times apart.
        Gate::Keyframe { from } if stamped && key && pts.saturating_add(tick) >= from => {
            (Pass::Out, Gate::Open)
        }
        Gate::Keyframe { .. } => (Pass::Drop, *gate),
        // A lace's unstamped frames go with its first, held or not.
        Gate::Line { .. } if !stamped => match held {
            (Some(_), n) if n < MAX_HELD => (Pass::Hold, *gate),
            _ => (Pass::Drop, *gate),
        },
        Gate::Line { line } if pts <= line => match held {
            (Some(first), n) if first == pts && n < MAX_HELD => (Pass::Hold, *gate),
            _ => (Pass::Replace, *gate),
        },
        Gate::Line { .. } => (Pass::Release, Gate::Open),
        // A sparse track whose last frame lies ahead of the restart byte never reads it again.
        Gate::Resume { pts: out, .. } if stamped && kind != Kind::Video && pts > out => {
            (Pass::Out, Gate::Open)
        }
        // Past every picture put out, so this one was not.
        Gate::Resume { pts: out, .. } if stamped && pts > out.saturating_add(RESUME_SLACK) => {
            (Pass::Out, Gate::Open)
        }
        Gate::Resume { pts: out, left, inside } => {
            let run = pts == out || (!stamped && inside);
            let next = match (run, left <= 1) {
                (true, true) => Gate::Open,
                (true, false) => Gate::Resume { pts: out, left: left - 1, inside: true },
                (false, _) => Gate::Resume { pts: out, left, inside: false },
            };
            (Pass::Drop, next)
        }
    };
    *gate = next;
    verdict
}

/// A lace is at most 256 frames (RFC 9559 section 10.3).
#[cfg(feature = "mkv_demux")]
const MAX_HELD: usize = 256;
/// Blocks the reserve holds at once, the few the demuxer has in flight, more take slots of
/// their own classes within the pool's budget.
#[cfg(feature = "mkv_demux")]
const RESERVE_SLOTS: u64 = 3;

#[cfg(feature = "mkv_demux")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Emit {
    Bounded,
    Exact,
}

#[cfg(feature = "mkv_demux")]
enum Bytes {
    Owned(Vec<u8>),
    View(Memory, bool),
}

#[cfg(feature = "mkv_demux")]
struct Out {
    track_number: u64,
    pts_ns: u64,
    /// Its time lies before zero.
    early: bool,
    duration_ns: Option<u64>,
    /// `duration_ns` is the time to the track's next caption.
    until_next: bool,
    keyframe: bool,
    bytes: Bytes,
    t35: Bytes,
    discard_ns: u64,
    /// The Cluster it was walked in, 0 for one pushed or read by its cue.
    cluster: u64,
    /// The blocks joined in it.
    blocks: u16,
    /// Up to where its blocks were read again, none when no restart went back since.
    again: Option<usize>,
}

#[cfg(feature = "mkv_demux")]
impl Out {
    fn owned(frame: Frame) -> Out {
        let Frame { track_number, pts_ns, duration_ns, keyframe, data, t35, discard_ns, early } =
            frame;
        Out {
            track_number,
            pts_ns,
            early,
            duration_ns,
            until_next: false,
            keyframe,
            bytes: Bytes::Owned(data),
            t35: Bytes::Owned(t35),
            discard_ns,
            cluster: 0,
            blocks: 1,
            again: None,
        }
    }

    fn data(&self) -> &[u8] {
        match &self.bytes {
            Bytes::Owned(data) => data,
            Bytes::View(view, _) => view.data(),
        }
    }

    /// Whether `next` has the time and the size to be of the PGS display set this one starts.
    fn takes_on(&self, next: &Out) -> bool {
        self.pts_ns == next.pts_ns && self.data().len() + next.data().len() <= codec::PGS_SET_MAX
    }

    /// `more` behind its bytes, which are its own as one that waits has them.
    fn join(&mut self, more: &[u8]) {
        if let Bytes::Owned(data) = &mut self.bytes {
            data.extend_from_slice(more);
        }
        (self.blocks, self.again) = (self.blocks.saturating_add(1), None);
    }

    /// Whether `block` is one joined in this PGS display set, read again behind a restart. They
    /// come in their order, the first ones not where the restart lies among them.
    fn holds(&mut self, block: &[u8]) -> bool {
        let Some(mut at) = self.again else { return false };
        let data = self.data();
        while let Some(&[_, high, low]) = data.get(at..).and_then(<[u8]>::first_chunk) {
            if data[at..].starts_with(block) {
                self.again = Some(at + block.len());
                return true;
            }
            at += 3 + usize::from(u16::from_be_bytes([high, low]));
        }
        false
    }

    /// Views into a window let go, the bytes copied into the reader's recycled buffers.
    fn owned_in(mut self, reader: &mut MatroskaReader) -> Out {
        if let Bytes::View(view, _) = &self.bytes {
            self.bytes = Bytes::Owned(reader.copy(view.data()));
        }
        if let Bytes::View(view, _) = &self.t35 {
            self.t35 = Bytes::Owned(reader.copy(view.data()));
        }
        self
    }
}

/// The octet behind the length the file was known to have, read where the Segment states more. A
/// file that holds it is written yet.
#[cfg(feature = "mkv_demux")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Past {
    Unread,
    Asked { tag: u64 },
    Read,
}

#[cfg(feature = "mkv_demux")]
struct Pulled {
    walk: Walk,
    plan: Plan,
    win: Option<Window>,
    caps: (u64, u32),
    /// The pool less the share the frames put out need, see [`crate::mkv::pull::Plan::room`].
    most: (u64, u32),
    /// The pool's bytes and buffers at the start, its buffers grow later.
    pool: (u64, u64),
    lace: Vec<usize>,
    stash: Option<Step>,
    past: Past,
    /// The pool had no buffer for the step stashed.
    dry: bool,
}

#[cfg(feature = "mkv_demux")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CuesRead {
    Done,
    Want { at: u64, len: u32 },
    Asked { tag: u64, at: u64, len: u32 },
}

#[cfg(feature = "mkv_demux")]
const CUES_FIRST: u32 = 64 << 10;

/// Cues past this are not read. A file of many subtitle tracks cues every block of each, 9 MB
/// for half an hour of 36 tracks.
#[cfg(feature = "mkv_demux")]
const MAX_CUES: u64 = 32 << 20;

#[cfg(feature = "mkv_demux")]
const SIDE_FIRST: u32 = 64 << 10;
#[cfg(feature = "mkv_demux")]
const SIDE_STEP: u64 = 8;
/// The file's first blocks read for the parameter sets of a run that starts past them, at most.
#[cfg(feature = "mkv_demux")]
const SETS_MAX: u32 = 4 << 20;

#[cfg(feature = "mkv_demux")]
const MAX_ATTACHED: u64 = 64 << 20;
#[cfg(feature = "mkv_demux")]
const MAX_CHAPTERED: u64 = 1 << 20;

#[cfg(feature = "mkv_demux")]
struct Side {
    read: [CuesRead; 2],
    now: Extras,
    publisher: profluens_core::publish::Publisher<Extras>,
    handle: MkvExtras,
}

#[cfg(feature = "mkv_demux")]
impl Side {
    const IDS: [&'static [u8]; 2] =
        [crate::mkv::ebml::id::ATTACHMENTS, crate::mkv::ebml::id::CHAPTERS];
    const MAX: [u64; 2] = [MAX_ATTACHED, MAX_CHAPTERED];

    fn take(&mut self, kind: usize, element: &[u8]) {
        match kind {
            0 => self.now.attachments = parse_attachments(element).into(),
            _ => self.now.chapters = parse_chapters(element).into(),
        }
    }

    fn publish(&mut self) {
        self.now.settled = self.read.iter().all(|r| *r == CuesRead::Done);
        self.publisher.publish(self.now.clone());
    }
}

/// Bytes the demuxer owns, or shares with the other runs over one file.
#[cfg(feature = "mkv_demux")]
enum Held<T: 'static> {
    Own(Vec<T>),
    Shared(std::sync::Arc<[T]>),
}

#[cfg(feature = "mkv_demux")]
impl<T> std::ops::Deref for Held<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        match self {
            Held::Own(v) => v,
            Held::Shared(a) => a,
        }
    }
}

#[cfg(feature = "mkv_demux")]
struct Seek {
    /// The head parsed, by the open or at preroll.
    parsed: std::sync::Arc<Parsed>,
    tick: u64,
    segment_data_start: u64,
    read: CuesRead,
    /// Shared with the other runs over the file when the open read them.
    cues: std::sync::Arc<Cues>,
    /// The Cues name none of the linked videos, they are optional for each track. They only tell
    /// the bytes of a pulled run then, its keyframes are looked for as without Cues. A pushed one
    /// cannot go back for a keyframe and starts at the cue before its target.
    unkeyed: bool,
    /// The caption cues' ends, from `cues` and the tracks.
    ends: Vec<CueEnd>,
    /// Each cued track's last cue and the widest gap between two of its cues.
    tails: Vec<Tail>,
    /// What the index takes from `cues`, computed once when they change.
    of_cues: OfCues,
    whole: bool,
    grown: Grown,
    file_len: Option<u64>,
    /// The source's length, a file cut short of its Segment's end ends there.
    source_len: Option<u64>,
    duration: Timestamp,
    due: bool,
    /// A seek waits for the first keyframe, without Cues and a Duration nothing else places it.
    awaits_key: bool,
    /// The key track's cues judged false keyframes, left out of the index.
    false_cues: FalseCues,
    reserve: Option<u64>,
    /// The read under way is of a SeekHead past the header, to find the Cues in.
    hop: bool,
    /// The lead of a sound alone the index was published for.
    lead: u64,
}

#[cfg(feature = "mkv_demux")]
impl Seek {
    /// Whether the keyframes of the video are noted as they are read.
    fn grows(&self) -> bool {
        self.cues.is_empty() || self.unkeyed
    }

    /// Where the Segment states its end and where the file ends ahead of that. None for one that
    /// states none, a live or an unfinished one, and for a file of no known length.
    fn cut(&self) -> Option<(u64, u64)> {
        self.parsed.segment_end.zip(self.source_len).filter(|(stated, len)| stated > len)
    }
}

/// What the published index takes from the Cues apart from the linked tracks, and the entries
/// of the last few linked sets. A publish for a set seen lately computes none again, a few
/// hundred thousand cues take milliseconds.
#[cfg(feature = "mkv_demux")]
#[derive(Default)]
struct OfCues {
    /// The track the entries of the latest linked set are of.
    key: Option<u64>,
    spans: Vec<CaptionSpan>,
    left_out: Vec<u64>,
    captions: Vec<Caption>,
    uncued: Vec<u32>,
    /// The caption tracks read by their cues at a restart, see [`placed`].
    aside: Vec<u64>,
    /// `sets` leave the `aside` tracks out.
    aside_on: bool,
    /// The latest first.
    sets: Vec<LinkedSet>,
}

#[cfg(feature = "mkv_demux")]
struct LinkedSet {
    linked: Vec<u64>,
    /// The track `entries` are of, see [`key_track`].
    key: Option<u64>,
    entries: Vec<IndexEntry>,
}

/// Linked sets whose entries are kept, a track switched to and back and the set between.
#[cfg(feature = "mkv_demux")]
const LINKED_SETS: usize = 4;

/// A cued track's `(track, last cue, widest gap between two cues)`.
#[cfg(feature = "mkv_demux")]
type Tail = (u64, u64, u64);

/// Stream read past a cued track's last block and last cue before its pad ends, at least, or
/// twice its widest gap between cues. ffmpeg writes an encoder's last delayed pictures up to
/// its 10 s interleave delta behind the other tracks.
#[cfg(feature = "mkv_demux")]
const OVER_NS: u64 = 30_000_000_000;
/// The same for a track without cues, where only the stream read says it ended. Beyond the
/// spread of a badly interleaved remux.
#[cfg(feature = "mkv_demux")]
const OVER_UNCUED_NS: u64 = 60_000_000_000;

#[cfg(feature = "mkv_demux")]
#[derive(Clone, Copy)]
struct Stamp {
    pad: SrcPad,
    pts_ns: u64,
    duration_ns: Option<u64>,
    flags: BufferFlags,
}

/// Demultiplexes a Matroska/WebM byte stream into one src pad per track. Header bytes come
/// at construction since a mid-pipeline element gets no input during preroll.
#[cfg(feature = "mkv_demux")]
pub struct MkvDemux {
    /// The bytes before the first Cluster until preroll parses them, None for a demuxer given
    /// them parsed.
    head: Option<Held<u8>>,
    /// Attachments and Chapters are read and parsed, off for a run that has them already.
    extras: bool,
    pad_tracks: Vec<PadTrack>,
    reader: MatroskaReader,
    scratch: Vec<u8>,
    reframe_buf: Vec<u8>,
    side_buf: Box<[u8]>,
    /// Emissions stalled on pool exhaustion. While non-empty no input is consumed.
    pending: std::collections::VecDeque<Carry>,
    /// Recycled [`Carry`] buffers, so the backpressure path allocates nothing in steady state.
    park_free: Vec<Vec<u8>>,
    posted_duration: bool,
    video_from: Option<u64>,
    /// Where the last [`MkvDemux::hold_video`] armed the gate, for its log.
    held_video_from: Option<u64>,
    front: std::collections::VecDeque<Out>,
    pull: Pulled,
    /// The read of the file's first blocks for the parameter sets of a track that has none
    /// elsewhere, None before one was needed.
    sets: Option<CuesRead>,
    seek: Seek,
    rated: Option<Index>,
    teller: rate::Teller,
    taken: u64,
    measured: rate::ByteRate,
    key_track: Option<u64>,
    side: Side,
    cued: Option<Cued>,
    cued_off: bool,
    cued_from: u64,
    /// The tracks that stayed at a link change and where the cued read got to for each.
    had: Vec<(u64, Place)>,
    /// The captions up at a restart whose blocks lie before it, read by their cues. Nothing
    /// walked goes out before them.
    up: Option<Cued>,
    /// A cue placed its block wrong, restarts go back for the captions again.
    up_off: bool,
    input: Input,
    below: Below,
    /// The cued read is over and what is joined behind the Segment is walked.
    cued_over: bool,
    walk_from: u64,
    /// The Cluster of the last frame walked past.
    cluster_at: u64,
    /// Frames that failed to reframe at the end, past the bus.
    lost: u64,
    /// The largest keyframe of a linked video track read on its own lately, decaying.
    key_bytes: u32,
    hold: Hold,
    /// A keyframe of the key track the container flagged and its NAL types deny, at this stamp,
    /// and what became of it.
    false_key: Option<(u64, FalseKey)>,
    /// The newest random access point of the key track read since the last restart.
    rap_read: Option<u64>,
    /// The cues walked back past false keyframes since the last seek, see [`MAX_KEY_BACKS`].
    key_backs: usize,
    /// The newest stamp read of any linked picture or sound track since the last restart, and
    /// the restart's time or the first stamp read when later, where a track with nothing read
    /// yet is taken to stand.
    read_to: Option<u64>,
    restart_ns: u64,
    /// The most a frame past the pool's sized budget takes in an exact buffer.
    exact_max: usize,
    /// An exact buffer went out this pass, which then ends.
    exact_out: bool,
    /// One video keyframe already emitted for the active `SeekMode::Key` seek.
    still_done: bool,
    /// The last keyframe ahead of a still's target the walk passed, which may not be the first of
    /// its Cluster and the index names no other.
    still_passed: Option<u64>,
    /// False-key timestamps seen during a still seek, marked once a fallback RAP emits.
    held_false_keys: [Option<u64>; 8],
    sought: Option<Sought>,
    led: Option<Led>,
    /// The target of a seek past the keyframes known. The walk puts nothing out until it is past
    /// it, then starts over at the last keyframe before it.
    reach: Option<u64>,
}

/// Where the Cues put the last pulled seek, until the walk landed there.
#[cfg(feature = "mkv_demux")]
#[derive(Clone, Copy)]
struct Led {
    byte: u64,
    time: u64,
    /// The time of the keyframe the video starts at, later than `time` when that is a pre-roll's.
    key: u64,
}

/// A pulled start that a seek follows reads nothing until that seek but the Cues it was not given,
/// the seek waits for them. The bytes at the head of the file would only be thrown away and hold
/// the disk from the seek's.
#[cfg(feature = "mkv_demux")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hold {
    Off,
    /// The first pull restart from the start holds.
    Armed,
    Holding,
}

/// A seek's first read holds the Cluster's head and its keyframe. The keyframes seen size it, or
/// the stream's rate over [`LEAD_NS`] before any was. What it misses the windows behind it read
/// on in order, what it holds past the first frames a slow disk reads before them. Over an
/// emulated 30 MB/s disk a 7 Mbit/s film's seek took 22 ms behind FUSE and 34 ms under ext4 with
/// 128 KiB, 42 and 36 ms with 512 KiB.
#[cfg(feature = "mkv_demux")]
const LEAD_MIN: u32 = 128 << 10;
#[cfg(feature = "mkv_demux")]
const LEAD_MAX: u32 = 4 << 20;
#[cfg(feature = "mkv_demux")]
const LEAD_NS: u64 = 150_000_000;
/// Room past a seen keyframe for the Cluster's head and blocks before it.
#[cfg(feature = "mkv_demux")]
const LEAD_SLACK: u32 = 64 << 10;

#[cfg(feature = "mkv_demux")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Read {
    Walk,
    Wait,
    /// The walk for the captions below zero ahead of the cued read.
    Below,
    Cued,
}

/// How the last run read, known at its first pass. Until then the index goes back for the
/// captions as a pushed run needs, which reads nothing aside.
#[cfg(feature = "mkv_demux")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Input {
    Unknown,
    Pulled,
    Pushed,
}

#[cfg(feature = "mkv_demux")]
const MAX_PARK_FREE: usize = 8;

/// A frame from this size leaves the window it shares as a view, a smaller one as a copy. A view
/// keeps its whole window until the consumer lets go of it, so the pool's bytes must cover what a
/// consumer holds in windows and not in frames.
#[cfg(feature = "mkv_demux")]
const VIEW_MIN: usize = 16 << 10;

#[cfg(feature = "mkv_demux")]
const GROWN_SLOTS: u64 = 1024;

#[cfg(feature = "mkv_demux")]
fn grow_pool(ctx: &mut Ctx) -> Option<u32> {
    let stats = ctx.pool_stats();
    let more = (stats.max_slots + stats.max_slots / 2).min(GROWN_SLOTS) as u32;
    (ctx.behind() && ctx.grow_slot_cap(more)).then_some(more)
}

#[cfg(feature = "mkv_demux")]
fn recycle_park(free: &mut Vec<Vec<u8>>, buf: Vec<u8>) {
    if free.len() < MAX_PARK_FREE {
        free.push(buf);
    }
}

/// Whether a linked pad takes the frames of track `number`.
#[cfg(feature = "mkv_demux")]
fn taken(pads: &[PadTrack], number: u64) -> bool {
    pads.iter().any(|pt| pt.linked && pt.track_number == number)
}

#[cfg(feature = "mkv_demux")]
enum Pooled {
    Buffer(Buffer),
    Starved,
    /// Past the pool's sized budget.
    Over,
}

/// How a frame's bytes went out.
#[cfg(feature = "mkv_demux")]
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

/// Why the walk has no buffer for a read.
#[cfg(feature = "mkv_demux")]
enum NoBuf {
    Starved,
    /// Past the pool's sized budget and what an exact buffer holds, told as a buffer's failure.
    Refused,
}

/// An exact buffer of `len` bytes for one past the pool's sized budget. None past `exact_max` or
/// when the heap refuses it, told as a buffer's failure.
#[cfg(feature = "mkv_demux")]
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

#[cfg(feature = "mkv_demux")]
struct Carry {
    stamp: Stamp,
    bytes: Vec<u8>,
    off: usize,
    view: Option<Memory>,
    side: usize,
}

#[cfg(feature = "mkv_demux")]
impl Carry {
    fn payload(&self) -> (&[u8], &[u8]) {
        self.bytes.split_at(self.bytes.len() - self.side)
    }
}

// Cold path until the free-list warms.
#[cfg(feature = "mkv_demux")]
#[allow(clippy::disallowed_methods)]
fn own_remainder(free: &mut Vec<Vec<u8>>, bytes: &[u8]) -> Vec<u8> {
    let mut buf = free.pop().unwrap_or_default();
    buf.clear();
    buf.extend_from_slice(bytes);
    buf
}

#[cfg(feature = "mkv_demux")]
impl MkvDemux {
    pub const IN: SinkPad = SinkPad(0);

    /// `header` holds the segment's front through Tracks, cut at the Attachments or running to the
    /// first Cluster. The whole stream then arrives on the sink pad.
    pub fn new(header: Vec<u8>) -> Self {
        Self::held(Some(Held::Own(header)))
    }

    /// [`MkvDemux::new`] over a head shared with the other runs over the file, not copied.
    pub fn with_shared_head(header: std::sync::Arc<[u8]>) -> Self {
        Self::held(Some(Held::Shared(header)))
    }

    /// [`MkvDemux::new`] over a head parsed already and shared with the other runs over the file,
    /// its Cues too when read. Nothing is parsed again and no head bytes are held.
    pub fn with_parsed(parsed: std::sync::Arc<Parsed>) -> Self {
        let cues = std::sync::Arc::clone(&parsed.cues);
        let at = parsed.cued_at;
        let mut d = Self::held(None);
        d.seek.parsed = parsed;
        match cues.is_empty() {
            true => d,
            false => d.with_shared_cues(cues, at),
        }
    }

    // Cold path, construction.
    #[allow(clippy::disallowed_methods)]
    fn held(head: Option<Held<u8>>) -> Self {
        let (handle, publisher) = MkvExtras::new();
        Self {
            head,
            extras: true,
            pad_tracks: Vec::new(),
            reader: MatroskaReader::new(),
            scratch: Vec::new(),
            reframe_buf: Vec::new(),
            side_buf: vec![0u8; profluens_video::side::SIDE_CAP].into_boxed_slice(),
            pending: std::collections::VecDeque::new(),
            park_free: Vec::new(),
            posted_duration: false,
            video_from: None,
            held_video_from: None,
            front: std::collections::VecDeque::new(),
            pull: Pulled {
                walk: Walk::new(),
                plan: Plan::default(),
                win: None,
                caps: (0, 0),
                most: (0, 0),
                pool: (0, 0),
                lace: Vec::new(),
                stash: None,
                past: Past::Unread,
                dry: false,
            },
            sets: None,
            rated: None,
            teller: rate::Teller::default(),
            taken: 0,
            measured: rate::ByteRate::default(),
            key_track: None,
            seek: Seek {
                parsed: std::sync::Arc::default(),
                tick: crate::mkv::DEFAULT_TIMESTAMP_SCALE,
                segment_data_start: 0,
                read: CuesRead::Done,
                cues: std::sync::Arc::default(),
                unkeyed: false,
                ends: Vec::new(),
                tails: Vec::new(),
                of_cues: OfCues::default(),
                whole: false,
                grown: Grown::default(),
                file_len: None,
                source_len: None,
                duration: Timestamp::NONE,
                due: false,
                awaits_key: false,
                false_cues: FalseCues::default(),
                reserve: None,
                hop: false,
                lead: 0,
            },
            side: Side { read: [CuesRead::Done; 2], now: Extras::default(), publisher, handle },
            cued: None,
            cued_off: false,
            cued_from: 0,
            had: Vec::new(),
            up: None,
            up_off: false,
            input: Input::Unknown,
            below: Below::Unread,
            cued_over: false,
            walk_from: 0,
            cluster_at: 0,
            lost: 0,
            key_bytes: 0,
            hold: Hold::Off,
            false_key: None,
            rap_read: None,
            key_backs: 0,
            read_to: None,
            restart_ns: 0,
            exact_max: EXACT_MAX,
            exact_out: false,
            still_done: false,
            still_passed: None,
            held_false_keys: [None; 8],
            sought: None,
            led: None,
            reach: None,
        }
    }

    fn record_still_false_key(&mut self, pts: u64) {
        if self.held_false_keys.contains(&Some(pts)) {
            return;
        }
        if let Some(slot) = self.held_false_keys.iter_mut().find(|slot| slot.is_none()) {
            *slot = Some(pts);
        }
    }

    /// The video track a still is of, the one the index names when it is linked.
    fn still_track(&self, ctx: &Ctx) -> Option<u64> {
        let mut videos = self.pad_tracks.iter().filter(|pt| pt.linked && pt.kind == Kind::Video);
        let first = videos.clone().next().filter(|_| ctx.still())?;
        let named = self.rated.as_ref().and_then(|index| index.stream);
        Some(videos.find(|pt| named == Some(pt.stream)).unwrap_or(first).track_number)
    }

    fn finish_still(&mut self, ctx: &Ctx, pulled: bool) {
        self.still_done = true;
        self.pull.plan.reset();
        (self.pull.win, self.pull.stash) = (None, None);
        while let Some(frame) = self.front.pop_front() {
            Self::recycle(&mut self.reader, frame);
        }
        let tick = self.tick(pulled);
        let key_track = self.key_track;
        for held_pts in std::mem::take(&mut self.held_false_keys).into_iter().flatten() {
            let _ = self.false_cue(key_track, held_pts, tick, false);
        }
        if self.seek.false_cues.untold() {
            self.publish(ctx);
        }
    }

    pub fn extras(&self) -> MkvExtras {
        self.side.handle.clone()
    }

    /// The Attachments and Chapters `head` holds whole, the rest read where they lie.
    fn side_head(&mut self, head: &[u8]) {
        let index = self.seek.parsed.index.filter(|_| self.extras);
        let Some(index) = index else {
            return self.side.publish();
        };
        for (kind, at) in [index.attachments, index.chapters].into_iter().enumerate() {
            let Some(at) = at else { continue };
            let whole =
                head.get(at as usize..).and_then(|el| match crate::mkv::tags::element_extent(el) {
                    crate::mkv::tags::Extent::Complete { len } => Some(&el[..len]),
                    _ => None,
                });
            match whole {
                Some(el) => self.side.take(kind, el),
                None => self.side.read[kind] = CuesRead::Want { at, len: SIDE_FIRST },
            }
        }
        self.side.publish();
    }

    fn ask_side(&mut self, ctx: &mut Ctx) {
        for kind in 0..2 {
            let CuesRead::Want { at, len } = self.side.read[kind] else {
                continue;
            };
            if self.pull.plan.asked_all {
                self.side.read[kind] = CuesRead::Done;
                self.side.publish();
                continue;
            }
            if ctx.asks_left(Self::IN) == 0 {
                return;
            }
            // The length is the file's, a hostile one is refused and the read given up.
            let Some(buf) = ctx.alloc_exact(len as usize) else {
                log!(&*ctx, Level::Warn, "side_refused", at = at, bytes = len);
                self.side.read[kind] = CuesRead::Done;
                self.side.publish();
                continue;
            };
            let tag = self.pull.plan.next_tag;
            if ctx.ask(Self::IN, Ask { offset: at, len, tag, buf }).is_ok() {
                self.pull.plan.next_tag += 1;
                self.side.read[kind] = CuesRead::Asked { tag, at, len };
            }
        }
    }

    fn side_in(&mut self, ctx: &Ctx, tag: u64, data: &[u8]) -> bool {
        let found = self
            .side
            .read
            .iter()
            .position(|r| matches!(r, CuesRead::Asked { tag: t, .. } if *t == tag));
        let Some(kind) = found else { return false };
        let CuesRead::Asked { at, len, .. } = self.side.read[kind] else {
            return false;
        };
        self.side.read[kind] = CuesRead::Done;
        let end = crate::mkv::ebml::read_element_header(data, 0)
            .ok()
            .filter(|h| h.id == Side::IDS[kind])
            .and_then(|h| h.size.map(|size| size.saturating_add(h.data_start as u64)));
        match end {
            Some(end) if end > data.len() as u64 && data.len() == len as usize => {
                if end <= Side::MAX[kind] {
                    // no more at once than SIDE_STEP times what the file was seen to hold
                    let len = end.min(u64::from(len) * SIDE_STEP) as u32;
                    self.side.read[kind] = CuesRead::Want { at, len };
                    return true;
                }
                log!(ctx, Level::Debug, "side_too_large", at = at, bytes = end);
            }
            Some(_) => self.side.take(kind, data),
            None => log!(ctx, Level::Debug, "side_missing", at = at),
        }
        self.side.publish();
        true
    }

    /// Whether the walk waits for parameter sets, which are asked while the source allows.
    // Cold path, once a run at most.
    fn ask_sets(&mut self, ctx: &mut Ctx) -> bool {
        let Some(CuesRead::Want { at, len }) = self.sets else {
            return matches!(self.sets, Some(CuesRead::Asked { .. }));
        };
        if ctx.asks_left(Self::IN) == 0 {
            return true;
        }
        self.sets = Some(CuesRead::Done);
        let Some(buf) = ctx.alloc_exact(len as usize).filter(|_| !self.pull.plan.asked_all) else {
            return false;
        };
        let tag = self.pull.plan.next_tag;
        if ctx.ask(Self::IN, Ask { offset: at, len, tag, buf }).is_ok() {
            self.pull.plan.next_tag += 1;
            self.sets = Some(CuesRead::Asked { tag, at, len });
        }
        self.sets != Some(CuesRead::Done)
    }

    /// The first blocks of the file tell each track that waits for parameter sets.
    // Cold path, once a run at most.
    fn sets_in(&mut self, ctx: &Ctx, tag: u64, data: &[u8]) -> bool {
        let Some(CuesRead::Asked { at, len, .. }) =
            self.sets.filter(|read| matches!(read, CuesRead::Asked { tag: t, .. } if *t == tag))
        else {
            return false;
        };
        let mut reader = MatroskaReader::new();
        reader.seed(&self.seek.parsed.tracks, self.seek.tick, None);
        reader.resync_streaming();
        reader.restart_at(Some(at));
        // damage and the end of the read end a block, the ones ahead of it are told by
        let _ = reader.push(data);
        while let Some(frame) = reader.next_frame() {
            let waits = |pt: &&mut PadTrack| pt.track_number == frame.track_number && pt.untold();
            if let Some(pt) = self.pad_tracks.iter_mut().find(waits) {
                // a block missed here is none of the run's
                let before = pt.unstated;
                if pt.told_by(&frame.data).is_none() {
                    pt.unstated = before;
                }
            }
        }
        let untold = self.pad_tracks.iter().any(|pt| pt.linked && pt.untold());
        let whole = data.len() < len as usize || len >= SETS_MAX;
        self.sets = Some(match untold && !whole {
            true => CuesRead::Want { at, len: (len * SIDE_STEP as u32).min(SETS_MAX) },
            false => CuesRead::Done,
        });
        log!(ctx, Level::Debug, "sets_read", at = at, bytes = data.len(), untold = untold);
        true
    }

    fn settle_side(&mut self) {
        if self.side.read.iter().any(|r| *r != CuesRead::Done) {
            self.side.read = [CuesRead::Done; 2];
            self.side.publish();
        }
    }

    fn warn_undecoded(&mut self, ctx: &mut Ctx) {
        if let Some((track, cause)) = self.reader.take_undecoded() {
            let element = ctx.element();
            let error = demux_failed(ctx, DemuxError::Undecoded { track, cause });
            ctx.post(BusMessage::Warning { element, error });
        }
        if let Some(cause) = self.reader.take_damage() {
            damaged(ctx, self.reader.damage_at(), cause);
        }
    }

    /// The Cues read already, every track's, so the demuxer reads none. `at` is where they lie in
    /// the file, the end of the Clusters the pool is sized for, as when it reads them itself.
    /// A pulled run asks nothing but its Cues from the start until its first seek, for a run
    /// started only to seek. One whose first restart is already a seek's goes as any.
    pub fn with_held_start(mut self) -> Self {
        self.hold = Hold::Armed;
        self
    }

    pub fn with_cues(self, cues: Cues, at: Option<u64>) -> Self {
        self.with_shared_cues(std::sync::Arc::new(cues), at)
    }

    /// [`MkvDemux::with_cues`] over Cues shared with the other runs over the file, not copied.
    pub fn with_shared_cues(mut self, cues: std::sync::Arc<Cues>, at: Option<u64>) -> Self {
        self.seek.whole = !cues.is_empty();
        self.seek.reserve = at.filter(|_| self.seek.whole);
        self.seek.cues = cues;
        self
    }

    /// The source is `len` octets long. A seek with no index goes by the bytes there are, not by
    /// a Segment that states more, as a download cut short does.
    pub fn with_len(mut self, len: u64) -> Self {
        self.seek.source_len = Some(len);
        self
    }

    /// Neither reads nor parses the Attachments and Chapters, for a run that has them from an
    /// earlier one. [`MkvDemux::extras`] then settles empty at preroll.
    pub fn without_extras(mut self) -> Self {
        self.extras = false;
        self
    }

    /// The most a frame past the pool's sized budget takes in a buffer of its own, [`EXACT_MAX`]
    /// and no more. One past it is dropped with a warning and the track's next buffer is marked a
    /// discontinuity.
    pub fn exact_max(mut self, bytes: usize) -> Self {
        self.exact_max = bytes.min(EXACT_MAX);
        self
    }

    /// What the index takes from new Cues apart from the linked tracks, once per Cues.
    // Cold path, once per Cues.
    #[allow(clippy::disallowed_methods)]
    fn cues_changed(&mut self, ctx: &Ctx) {
        let seek = &mut self.seek;
        let tracks = &seek.parsed.tracks;
        seek.ends = cue_ends(&seek.cues, tracks);
        seek.tails = tails(&seek.cues);
        let (spans, left_out) = crate::mkv::index::captions(&seek.cues, tracks);
        let pads = &self.pad_tracks;
        let stream = |n: u64| pads.iter().find(|pt| pt.track_number == n).map(|pt| pt.stream);
        let caption = |&(t, time_ns, end_ns, byte): &CaptionSpan| {
            Some(Caption { stream: stream(t)?, time_ns, end_ns, byte })
        };
        let captions: Vec<Caption> = spans.iter().filter_map(caption).collect();
        let captions = crate::captions_by_time(&captions);
        let uncued = left_out.iter().filter_map(|&t| stream(t)).collect();
        let aside = placed(&seek.cues, tracks);
        log!(ctx, Level::Debug, "captions", count = captions.len(), cues = seek.cues.len());
        seek.of_cues = OfCues { spans, left_out, captions, uncued, aside, ..OfCues::default() };
    }

    /// The entries of the Cues for the tracks linked now, computed only for a linked set not
    /// among the last [`LINKED_SETS`].
    // Cold path, once per linked set.
    #[allow(clippy::disallowed_methods)]
    fn cued_entries(&mut self, ctx: &Ctx) -> Vec<IndexEntry> {
        let (seek, pads) = (&mut self.seek, &self.pad_tracks);
        let linked = || pads.iter().filter(|pt| pt.linked).map(|pt| pt.track_number);
        let of = &mut seek.of_cues;
        let now = self.input == Input::Pulled && !self.up_off;
        if of.aside_on != now {
            of.aside_on = now;
            of.sets.clear();
        }
        let aside: &[u64] = if now { &of.aside } else { &[] };
        let set = match of.sets.iter().position(|set| linked().eq(set.linked.iter().copied())) {
            Some(at) => of.sets.remove(at),
            None => {
                let plays = |n: u64| linked().any(|linked| linked == n);
                let on = |n: u64| !aside.contains(&n) && plays(n);
                let (cues, tracks) = (&seek.cues, &seek.parsed.tracks);
                let key = key_track(cues, tracks, &plays);
                let spans = (&of.spans[..], &of.left_out[..]);
                let start = seek.parsed.first_cluster;
                let entries = cue_entries_of(cues, tracks, spans, key, &on, (seek.tick, start));
                let n = (entries.len(), linked().count());
                log!(ctx, Level::Debug, "entries", count = n.0, linked = n.1);
                of.sets.truncate(LINKED_SETS - 1);
                LinkedSet { linked: linked().collect(), key, entries }
            }
        };
        of.key = set.key;
        of.sets.insert(0, set);
        of.sets[0].entries.clone()
    }

    /// The entries of the Cues less the key track's cues judged false keyframes.
    fn true_entries(&mut self, ctx: &Ctx) -> Vec<IndexEntry> {
        let mut entries = self.cued_entries(ctx);
        let seek = &mut self.seek;
        seek.false_cues.told();
        let Some(key) = seek.of_cues.key.filter(|&key| seek.false_cues.any(key)) else {
            return entries;
        };
        if let Some(view) = seek.cues.track(key) {
            let times = view.times();
            let first = |time: u64| times.partition_point(|&t| t < time);
            entries.retain(|e| !seek.false_cues.is_marked(key, first(e.time_ns)));
        }
        entries
    }

    // Cold path, at the head and at growing steps of keyframes.
    #[allow(clippy::disallowed_methods)]
    fn publish(&mut self, ctx: &Ctx) {
        (self.seek.due, self.seek.awaits_key) = (false, false);
        let (entries, unread, complete, key) = match self.seek.cues.is_empty() {
            false if self.seek.unkeyed => {
                let entries = self.true_entries(ctx);
                // where the keyframes between two cues lie is not known
                let unread = entries.iter().map(|entry| entry.time_ns).collect();
                (entries, unread, false, self.seek.grown.key)
            }
            false => (self.true_entries(ctx), Vec::new(), self.seek.whole, self.seek.of_cues.key),
            true => {
                let (entries, unread) = self.seek.grown.publish();
                (entries, unread, false, self.seek.grown.key)
            }
        };
        let seek = &self.seek;
        let of = &seek.of_cues;
        let (mut captions, uncued) = (of.captions.clone(), of.uncued.clone());
        if of.aside_on && !seek.cues.is_empty() {
            // read by their cues, a stream linked while running restarts at its key
            let read = |c: &Caption| {
                let of_stream = |pt: &&PadTrack| pt.stream == c.stream;
                self.pad_tracks.iter().find(of_stream).map(|pt| pt.track_number)
            };
            captions.retain(|c| !read(c).is_some_and(|n| of.aside.contains(&n)));
        }
        let key = key.and_then(|n| self.pad_tracks.iter().find(|pt| pt.track_number == n));
        let (stream, grouped) =
            (key.map(|pt| pt.stream), key.is_some_and(|pt| pt.kind == Kind::Video));
        let (file_len, duration) = (seek.file_len, seek.duration);
        let index = Index {
            entries,
            file_len,
            duration,
            complete,
            stream,
            grouped,
            captions,
            uncued,
            unread,
            lead: Vec::new(),
        };
        let mut index = index.led_from(self.seek.parsed.first_cluster);
        self.seek.lead = self.sound_lead();
        if self.seek.lead > 0 && self.seek.cues.is_empty() {
            warm_up(&mut index, self.seek.lead);
        }
        self.rated = Some(index.clone());
        ctx.publish_index(index);
    }

    /// The Cues the head names are not there. Without a Duration a seek still waits for the first
    /// keyframe then, as where none are named, and a held start is read for it.
    fn uncued(&mut self, ctx: &Ctx) {
        if self.seek.duration.is_some() || !self.seek.grown.entries.is_empty() {
            return self.publish(ctx);
        }
        self.seek.awaits_key = true;
        self.hold = Hold::Off;
    }

    fn ask_cues(&mut self, ctx: &mut Ctx) {
        let CuesRead::Want { at, len } = self.seek.read else {
            return;
        };
        if self.pull.plan.asked_all {
            self.seek.read = CuesRead::Done;
            return self.publish(ctx);
        }
        let buf = match ctx.try_alloc_sized(len as usize) {
            Ok(Some(buf)) => buf,
            Ok(None) => return,
            Err(_) => {
                log!(&*ctx, Level::Warn, "cues_unread", at = at, bytes = len);
                self.seek.read = CuesRead::Done;
                return self.publish(ctx);
            }
        };
        let tag = self.pull.plan.next_tag;
        if ctx.ask(Self::IN, Ask { offset: at, len, tag, buf }).is_ok() {
            self.pull.plan.next_tag += 1;
            self.seek.read = CuesRead::Asked { tag, at, len };
        }
    }

    fn cues_in(&mut self, ctx: &mut Ctx, data: &[u8]) {
        let CuesRead::Asked { at, len, .. } = self.seek.read else {
            return;
        };
        self.seek.read = CuesRead::Done;
        let short = data.len() < len as usize;
        let want = if self.seek.hop {
            crate::mkv::ebml::id::SEEK_HEAD
        } else {
            crate::mkv::ebml::id::CUES
        };
        let header = crate::mkv::ebml::read_element_header(data, 0).ok().filter(|h| h.id == want);
        let end = header.and_then(|h| h.size.map(|size| size.saturating_add(h.data_start as u64)));
        let whole = end.is_some_and(|end| end <= data.len() as u64);
        if let (Some(end), false, false) = (end, whole, short)
            && len == CUES_FIRST
            && end <= MAX_CUES
        {
            self.seek.read = CuesRead::Want { at, len: end as u32 };
            return;
        }
        if let Some(end) = end.filter(|e| *e > MAX_CUES) {
            log!(&*ctx, Level::Warn, "cues_too_large", at = at, bytes = end, max = MAX_CUES);
        }
        if std::mem::take(&mut self.seek.hop) {
            let body =
                header.and_then(|h| data.get(h.data_start..end?.min(data.len() as u64) as usize));
            let found = body.and_then(|b| seek_head_pos(b, crate::mkv::ebml::id::CUES));
            log!(&*ctx, Level::Debug, "seek_head_hop", at = at, cues = found.is_some());
            match found {
                Some(pos) => {
                    let at = self.seek.segment_data_start.saturating_add(pos);
                    self.seek.read = CuesRead::Want { at, len: CUES_FIRST };
                }
                None => {
                    log!(&*ctx, Level::Warn, "cues_absent", at = at);
                    self.uncued(ctx)
                }
            }
            return;
        }
        let cues = Cues::parse(data, self.seek.segment_data_start, self.seek.tick);
        log!(
            &*ctx,
            Level::Debug,
            "cues",
            at = at,
            bytes = data.len(),
            positions = cues.len(),
            whole = whole
        );
        if cues.is_empty() {
            log!(&*ctx, Level::Warn, "cues_empty", at = at, bytes = data.len());
            return self.uncued(ctx);
        }
        log!(&*ctx, Level::Info, "cues", positions = cues.len(), whole = whole);
        self.seek.reserve = Some(at);
        (self.seek.cues, self.seek.whole) = (std::sync::Arc::new(cues), whole);
        self.seek.false_cues.clear();
        self.cues_changed(ctx);
        self.follow_linked(false);
        self.reader.mark(None);
        self.publish(ctx);
    }

    fn reserve(ctx: &Ctx, cues: &Cues, cues_at: u64, file_len: Option<u64>) {
        // the clusters most blocks sit in, a rarer larger one takes a slot of its own class
        let size = cues_typical(cues, cues_at, file_len.unwrap_or(cues_at));
        if !(RESERVE_FLOOR as u64..=SIZED_TOP as u64).contains(&size) {
            return;
        }
        let stats = ctx.pool_stats();
        let count = (stats.bytes_budget / size).clamp(1, stats.max_slots.max(1)).min(RESERVE_SLOTS);
        if ctx.reserve_sized(size as usize, count as u32).is_err() {
            log!(ctx, Level::Debug, "reserve_refused", bytes = size, count = count);
        }
    }

    fn reserve_when_held(&mut self, ctx: &Ctx) {
        if let Some(at) = self.seek.reserve.take() {
            Self::reserve(ctx, &self.seek.cues, at, self.seek.file_len);
        }
    }

    fn grow_pushed(&mut self) {
        let key = self.seek.grown.key;
        for (pts_ns, byte) in self.reader.marks() {
            self.seek.grown.cluster(byte);
            if let Some(key) = key {
                self.seek.due |= self.seek.grown.block(key, pts_ns, true);
            }
        }
    }

    pub fn tracks(&self) -> Vec<&Track> {
        self.pad_tracks.iter().map(|pt| &pt.track).collect()
    }

    pub fn pad_for(&self, track_number: u64) -> Option<SrcPad> {
        self.pad_tracks.iter().find(|pt| pt.track_number == track_number).map(|pt| pt.pad)
    }

    // Cold path, once per track.
    #[allow(clippy::disallowed_methods)]
    fn head_and_reframer(track: &Track) -> (Vec<u8>, Reframer, Option<Unstated>) {
        if track.coding.refused.is_some() {
            return (Vec::new(), Reframer::Passthrough, None);
        }
        let (head, reframer) = match track.codec_id.as_str() {
            CODEC_A_FLAC => (track.codec_private.clone(), Reframer::Passthrough),
            "A_AAC" => (track.codec_private.clone(), Reframer::Passthrough),
            // `opusdec` needs the `OpusHead` for the pre-skip.
            "A_OPUS" => (track.codec_private.clone(), Reframer::Passthrough),
            "A_VORBIS" | "A_ALAC" => (track.codec_private.clone(), Reframer::Passthrough),
            // The `.idx` text and DVB page ids (Matroska codec spec sections 3.5.13 and 6.7.1).
            "S_VOBSUB" | "S_DVBSUB" => (track.codec_private.clone(), Reframer::Passthrough),
            "V_MPEG4/ISO/SP" | "V_MPEG4/ISO/ASP" | "V_MPEG4/ISO/AP" | "V_MPEG2" => {
                (track.codec_private.clone(), Reframer::Passthrough)
            }
            "V_MS/VFW/FOURCC" => {
                (codec::vfw_extradata(&track.codec_private).to_vec(), Reframer::Passthrough)
            }
            "A_PCM/INT/LIT" | "A_PCM/INT/BIG" | "A_PCM/FLOAT/IEEE" => {
                (Vec::new(), codec::pcm_reframer(track))
            }
            "V_MPEG4/ISO/AVC" | "V_MPEGH/ISO/HEVC" => {
                let is_hevc = track.codec_id == "V_MPEGH/ISO/HEVC";
                match profluens_codec_parsers::record::nal_head_from_config(
                    &track.codec_private,
                    is_hevc,
                ) {
                    Ok((head, length_size)) => (head, Reframer::Nal { length_size }),
                    // Annex B sets as the record, the muxer took the whole track in Annex B
                    Err(_) if codec::opens_annex_b(&track.codec_private) => {
                        (track.codec_private.clone(), Reframer::Passthrough)
                    }
                    // the blocks' own framing is told by the first that reads one way only
                    Err(_) => {
                        let unstated = Unstated::new(&track.codec_private, is_hevc);
                        let nal = Reframer::Nal { length_size: unstated.length_size };
                        return (Vec::new(), nal, Some(unstated));
                    }
                }
            }
            _ => (Vec::new(), Reframer::Passthrough),
        };
        (head, reframer, None)
    }

    /// One right-sized buffer within the pool's byte budget, one past its sized budget an exact
    /// buffer of at most `exact_max`.
    fn emit_bounded(
        ctx: &mut Ctx,
        stamp: Stamp,
        (bytes, off, side): (&[u8], usize, &[u8]),
        exact_max: usize,
    ) -> Sent {
        let rest = &bytes[off..];
        if rest.is_empty() {
            return Sent::Out;
        }
        let (mut buf, sent) = match Self::pooled(ctx, rest.len()) {
            Pooled::Buffer(buf) => (buf, Sent::Out),
            Pooled::Starved => {
                Self::starved(ctx, rest.len(), off);
                return Sent::Wait;
            }
            Pooled::Over => match exact_for(ctx, rest.len(), exact_max) {
                Some(buf) => (buf, Sent::Exact),
                None => return Sent::Dropped,
            },
        };
        buf.memory.as_mut_full()[..rest.len()].copy_from_slice(rest);
        Self::push_stamped(ctx, buf, stamp, rest.len(), side);
        sent
    }

    fn pooled(ctx: &mut Ctx, len: usize) -> Pooled {
        match ctx.try_alloc_sized(len) {
            Ok(Some(buf)) => Pooled::Buffer(buf),
            Ok(None) if grow_pool(ctx).is_some() => match ctx.try_alloc_sized(len) {
                Ok(Some(buf)) => Pooled::Buffer(buf),
                _ => Pooled::Starved,
            },
            Ok(None) => Pooled::Starved,
            Err(_) => Pooled::Over,
        }
    }

    /// Nothing waits and the pass goes on.
    fn free(&self) -> bool {
        self.pending.is_empty() && !self.exact_out
    }

    /// Bytes of `pad` were dropped, its next buffer is marked a discontinuity.
    fn mark_next(&mut self, pad: SrcPad) {
        match self.pending.iter_mut().find(|carry| carry.stamp.pad == pad) {
            Some(next) => next.stamp.flags |= BufferFlags::DISCONT,
            None => {
                let track = self.pad_tracks.iter_mut().find(|pt| pt.linked && pt.pad == pad);
                track.into_iter().for_each(|pt| pt.discont = true);
            }
        }
    }

    #[inline]
    fn push_stamped(ctx: &mut Ctx, mut buf: Buffer, stamp: Stamp, len: usize, side: &[u8]) {
        buf.memory.set_len(len);
        buf.pts = Timestamp::from_nanos(stamp.pts_ns);
        if let Some(duration_ns) = stamp.duration_ns {
            buf.duration = Timestamp::from_nanos(duration_ns);
        }
        buf.flags = stamp.flags;
        attach_side(&mut buf.memory, side);
        ctx.out(stamp.pad).push(buf);
    }

    /// False when the heap refused the buffer.
    fn emit_exact(ctx: &mut Ctx, stamp: Stamp, bytes: &[u8], side: &[u8]) -> bool {
        if bytes.is_empty() {
            return true;
        }
        let Some(mut buf) = ctx.alloc_exact(bytes.len()) else {
            let (element, error) = (ctx.element(), ctx.exact_refused(bytes.len()));
            ctx.post(BusMessage::Warning { element, error });
            return false;
        };
        buf.memory.as_mut_full()[..bytes.len()].copy_from_slice(bytes);
        Self::push_stamped(ctx, buf, stamp, bytes.len(), side);
        true
    }

    fn send(&mut self, ctx: &mut Ctx, stamp: Stamp, bytes: &[u8], how: Emit, side: &[u8]) -> bool {
        if bytes.is_empty() {
            return false;
        }
        if how == Emit::Exact {
            if !Self::emit_exact(ctx, stamp, bytes, side) {
                self.mark_next(stamp.pad);
                return false;
            }
            return true;
        }
        // Nothing overtakes a parked blob, or a pad's bytes would leave out of order.
        let sent = match self.free() {
            true => Self::emit_bounded(ctx, stamp, (bytes, 0, side), self.exact_max),
            false => Sent::Wait,
        };
        match sent {
            Sent::Out => true,
            Sent::Wait => {
                let parked = own_remainder(&mut self.park_free, bytes);
                self.park(stamp, parked, side);
                true
            }
            Sent::Exact => {
                self.exact_out = true;
                true
            }
            Sent::Dropped => {
                self.mark_next(stamp.pad);
                false
            }
        }
    }

    fn send_rewritten(&mut self, ctx: &mut Ctx, stamp: Stamp, block: &[u8], side: &[u8]) -> bool {
        if block.is_empty() {
            return false;
        }
        if self.free() {
            let (mut buf, exact) = match Self::pooled(ctx, block.len()) {
                Pooled::Buffer(buf) => (buf, false),
                Pooled::Starved => {
                    Self::starved(ctx, block.len(), 0);
                    self.park_rewritten(stamp, block, side);
                    return true;
                }
                Pooled::Over => match exact_for(ctx, block.len(), self.exact_max) {
                    Some(buf) => (buf, true),
                    None => {
                        self.mark_next(stamp.pad);
                        return false;
                    }
                },
            };
            let annex_b = &mut buf.memory.as_mut_full()[..block.len()];
            annex_b.copy_from_slice(block);
            codec::start_codes_in_place(annex_b);
            self.exact_out |= exact;
            Self::push_stamped(ctx, buf, stamp, block.len(), side);
            return true;
        }
        self.park_rewritten(stamp, block, side);
        true
    }

    fn park_rewritten(&mut self, stamp: Stamp, block: &[u8], side: &[u8]) {
        let mut parked = own_remainder(&mut self.park_free, block);
        codec::start_codes_in_place(&mut parked);
        self.park(stamp, parked, side);
    }

    fn park(&mut self, stamp: Stamp, mut bytes: Vec<u8>, side: &[u8]) {
        bytes.extend_from_slice(side);
        self.pending.push_back(Carry { stamp, bytes, off: 0, view: None, side: side.len() });
    }

    fn send_view(&mut self, ctx: &mut Ctx, stamp: Stamp, view: Memory, how: Emit) -> bool {
        if view.is_empty() {
            return false;
        }
        if how == Emit::Exact || self.free() {
            Self::emit_view(ctx, stamp, view);
            return true;
        }
        let bytes = own_remainder(&mut self.park_free, &[]);
        self.pending.push_back(Carry { stamp, bytes, off: 0, view: Some(view), side: 0 });
        true
    }

    fn emit_view(ctx: &mut Ctx, stamp: Stamp, memory: Memory) {
        let duration = stamp.duration_ns.map_or(Timestamp::NONE, Timestamp::from_nanos);
        let (pts, format) = (Timestamp::from_nanos(stamp.pts_ns), ctx.out_format());
        let buf = Buffer {
            memory,
            pts,
            dts: Timestamp::NONE,
            duration,
            flags: stamp.flags,
            format,
            sync: None,
        };
        ctx.out(stamp.pad).push(buf);
    }

    /// The pool refused a frame's buffer, the first and every 64th say so with the pool's state,
    /// a sink holding a window read far ahead starves the read behind it.
    fn starved(ctx: &Ctx, bytes: usize, off: usize) -> usize {
        static TIMES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = TIMES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if n.is_multiple_of(64) {
            let st = ctx.pool_stats();
            log!(
                ctx,
                Level::Debug,
                "starved",
                bytes = bytes,
                out = st.outstanding,
                max_slots = st.max_slots,
                bytes_out = st.bytes_out,
            );
        }
        off
    }

    /// False while the front waits on the pool or once an exact buffer ended the pass.
    fn drain_pending(&mut self, ctx: &mut Ctx) -> bool {
        while let Some(mut c) = self.pending.pop_front() {
            if let Some(view) = c.view.take() {
                Self::emit_view(ctx, c.stamp, view);
                recycle_park(&mut self.park_free, c.bytes);
                continue;
            }
            let (payload, side) = c.payload();
            match Self::emit_bounded(ctx, c.stamp, (payload, c.off, side), self.exact_max) {
                Sent::Out => {}
                Sent::Wait => {
                    self.pending.push_front(c);
                    return false;
                }
                Sent::Exact => self.exact_out = true,
                Sent::Dropped => self.mark_next(c.stamp.pad),
            }
            recycle_park(&mut self.park_free, c.bytes);
            if self.exact_out {
                return false;
            }
        }
        true
    }

    /// The parked frame in front waits on the pool, and what the walk holds goes only after it.
    /// The chain's windows go back for one that would not fit beside them, and one that never
    /// fits beside the rest goes out in a buffer outside the pool, as a flush puts frames out.
    /// True when the drain may go on.
    fn unpark(&mut self, ctx: &mut Ctx) -> bool {
        let Some(c) = self.pending.front().filter(|c| c.view.is_none()) else {
            return false;
        };
        let n = (c.payload().0.len() - c.off) as u64;
        // a view behind it keeps its buffer until it is out
        let views = self.pending.iter().filter_map(|carry| carry.view.as_ref());
        let parked: u64 = views.map(|view| view.capacity() as u64).sum();
        // a buffer's class is at most a quarter over its length, or 128 octets
        let over = |p: &Plan, (budget, slots): (u64, u64)| {
            let (held, ranges) = (p.held + parked + n, u64::from(p.ranges));
            held + held / 4 + 128 * (ranges + 1) > budget || ranges >= slots
        };
        // the pool's buffers only grow, so one not over the start's is not over now
        if !over(&self.pull.plan, self.pull.pool) {
            return false;
        }
        let stats = ctx.pool_stats();
        let (budget, slots) = (stats.bytes_budget, stats.max_slots);
        let plan = &mut self.pull.plan;
        if over(plan, (budget, slots)) && plan.give_back(0) {
            while over(plan, (budget, slots)) && plan.give_back(0) {}
            return true;
        }
        if plan.held + parked + n <= budget && u64::from(plan.ranges) < slots {
            return false;
        }
        let Some(c) = self.pending.pop_front() else {
            return false;
        };
        let (payload, side) = c.payload();
        log!(&*ctx, Level::Debug, "unpooled", bytes = n, held = plan.held, budget = budget);
        if !Self::emit_exact(ctx, c.stamp, &payload[c.off..], side) {
            self.mark_next(c.stamp.pad);
        }
        recycle_park(&mut self.park_free, c.bytes);
        true
    }

    /// A frame that waits for a slot while the demuxer holds some itself, windows and ranges of
    /// the plan or views parked behind it, grows the pool by those, to the slots of the start
    /// beside them. What it holds never takes the slots the frames put out need, so a consumer
    /// that holds what it took until its other pad is fed, as a muxer does, gets them as from a
    /// pushed run. Whether the pool grew.
    fn make_room(&self, ctx: &mut Ctx) -> bool {
        let stats = ctx.pool_stats();
        let parked = self.pending.iter().filter(|carry| carry.view.is_some()).count() as u64;
        let own = u64::from(self.pull.plan.ranges) + parked;
        let want = (self.pull.pool.1 + own).min(u64::from(u32::MAX)) as u32;
        let grew = stats.outstanding >= stats.max_slots && own > 0 && ctx.grow_slot_cap(want);
        if grew {
            log!(&*ctx, Level::Debug, "pool_room", slots = want, held = own);
        }
        grew
    }

    fn pop_frame(&mut self, pulled: bool) -> Option<Out> {
        if let Some(out) = self.front.pop_front() {
            return Some(out);
        }
        if !pulled {
            let pads = &self.pad_tracks;
            return self.reader.next_frame_of(|number| taken(pads, number)).map(Out::owned);
        }
        while let Some(f) = self.up.as_mut().and_then(Cued::pop) {
            if let Some(out) = self.cued_out(f) {
                return Some(out);
            }
        }
        if self.up.as_ref().is_some_and(|c| !c.done()) {
            return None;
        }
        while let Some(c) = self.cued.as_mut() {
            let f = c.pop()?;
            if f.mem.is_none() && c.untrusted() {
                return None;
            }
            if let Some(out) = self.cued_out(f) {
                return Some(out);
            }
        }
        loop {
            let p = self.pull.plan.pop_ready()?;
            let (view, whole) = match p.state {
                State::Ready(view, whole) => (view, whole),
                State::Refused => {
                    let of = |pt: &&mut PadTrack| pt.linked && pt.track_number == p.track;
                    if let Some(pt) = self.pad_tracks.iter_mut().find(of) {
                        pt.discont = true;
                    }
                    continue;
                }
                State::Waiting { .. } | State::Dropped => continue,
            };
            let t35 = p.t35.map_or(Bytes::Owned(empty()), |v| Bytes::View(v, false));
            let (track_number, pts_ns, duration_ns, keyframe, discard_ns, early) =
                (p.track, p.pts_ns, p.duration_ns, p.keyframe, p.discard_ns, p.early);
            let coded = self.seek.parsed.tracks.iter().find(|t| t.track_number == track_number);
            let bytes = match coded.map(|t| &t.coding).filter(|c| c.transforms()) {
                None => Bytes::View(view, whole),
                // a coded frame no pad takes is dropped undecoded
                Some(_) if !taken(&self.pad_tracks, track_number) => continue,
                Some(coding) => {
                    match self.reader.decode_frame(track_number, &coding.frames, view.data()) {
                        Some(data) => Bytes::Owned(data),
                        None => continue,
                    }
                }
            };
            return Some(Out {
                track_number,
                pts_ns,
                early,
                duration_ns,
                until_next: false,
                keyframe,
                bytes,
                t35,
                discard_ns,
                cluster: p.cluster,
                blocks: 1,
                again: None,
            });
        }
    }

    /// None for a block dropped, one that does not decode and a caption over before the point
    /// the run started for, but for one the next may build on. Only its block says when a text cued
    /// without a duration ends, one of 0 says nothing.
    fn cued_out(&mut self, f: CuedFrame) -> Option<Out> {
        let view = f.mem?;
        let coded = self.seek.parsed.tracks.iter().find(|t| t.track_number == f.track);
        let over = |d: &u64| *d > 0 && f.pts_ns.saturating_add(*d) <= self.cued_from;
        if f.duration_ns.as_ref().is_some_and(over) && !coded.is_some_and(builds_on) {
            return None;
        }
        let addition = coded.zip(f.additions).and_then(|(track, body)| {
            let at = block_addition(body.data(), track.t35_add_id)?;
            body.slice(at.start, at.len())
        });
        let bytes = match coded.map(|t| &t.coding).filter(|c| c.transforms()) {
            // not rewritten in place beside a view of its slot
            None => Bytes::View(view, addition.is_none()),
            Some(coding) => {
                Bytes::Owned(self.reader.decode_frame(f.track, &coding.frames, view.data())?)
            }
        };
        Some(Out {
            track_number: f.track,
            pts_ns: f.pts_ns,
            early: false,
            duration_ns: f.duration_ns,
            until_next: false,
            keyframe: true,
            bytes,
            t35: addition.map_or(Bytes::Owned(empty()), |view| Bytes::View(view, false)),
            discard_ns: 0,
            cluster: 0,
            blocks: 1,
            again: None,
        })
    }

    fn recycle(reader: &mut MatroskaReader, out: Out) {
        if let Bytes::Owned(data) = out.bytes {
            reader.recycle(data);
        }
        if let Bytes::Owned(data) = out.t35 {
            reader.recycle(data);
        }
    }

    fn tick(&self, pulled: bool) -> u64 {
        if pulled { self.pull.walk.scale } else { self.reader.timestamp_scale() }
    }

    fn next_frame(&mut self, pulled: bool, point: u64, still: Option<u64>) -> Option<(usize, Out)> {
        let tick = self.tick(pulled);
        while self.false_key.is_none()
            && let Some(mut frame) = self.pop_frame(pulled)
        {
            let number = frame.track_number;
            if frame.cluster > self.cluster_at {
                self.captions_to(frame.cluster, still.is_some());
            }
            let of = |pt: &PadTrack| {
                pt.linked && pt.track_number == number && still.is_none_or(|of| of == number)
            };
            let Some(idx) = self.pad_tracks.iter().position(of) else {
                Self::recycle(&mut self.reader, frame);
                continue;
            };
            let pt = &mut self.pad_tracks[idx];
            if pt.over {
                Self::recycle(&mut self.reader, frame);
                continue;
            }
            if frame.pts_ns != PTS_NONE && pt.kind != Kind::Other {
                pt.read_to = pt.read_to.max(Some(frame.pts_ns));
                if self.read_to.is_none() {
                    // a clock that starts late is no silence
                    self.restart_ns = self.restart_ns.max(frame.pts_ns);
                }
                if self.read_to.is_none_or(|at| frame.pts_ns > at) {
                    let (at, from, tails) = (frame.pts_ns, self.restart_ns, &self.seek.tails[..]);
                    self.read_to = Some(at);
                    if self.pad_tracks.iter().any(|pt| over_now(pt, at, from, tails)) {
                        // the ended pad's end goes out before anything read past it
                        self.front.push_front(frame);
                        return None;
                    }
                }
            }
            let pt = &mut self.pad_tracks[idx];
            if let Some(rap) = pt.keyed_by.and_then(|by| by.is_key(frame.data())) {
                let opens = matches!(pt.gate, Gate::Keyframe { from } if frame.pts_ns.saturating_add(tick) >= from);
                let key = Some(number) == self.key_track && frame.pts_ns != PTS_NONE;
                if key && rap {
                    self.rap_read = Some(frame.pts_ns);
                }
                let mut taken = false;
                if frame.keyframe && !rap && key {
                    let verdict = match (opens, self.key_backs < MAX_KEY_BACKS, still.is_some()) {
                        // a search without Cues goes further back itself, its tries are bounded
                        _ if self.sought.is_some() => FalseKey::Delta,
                        (true, true, _) => FalseKey::Held,
                        (true, false, true) => FalseKey::Delta,
                        (true, false, false) => FalseKey::Taken,
                        (false, _, _) => FalseKey::Delta,
                    };
                    self.false_key = Some((frame.pts_ns, verdict));
                    if verdict == FalseKey::Held {
                        // Judged once the walk went back, nothing of it went out.
                        Self::recycle(&mut self.reader, frame);
                        return None;
                    }
                    taken = verdict == FalseKey::Taken;
                }
                frame.keyframe = rap || taken;
            }
            if self.sought.is_some() && self.passed(idx, &frame, tick) {
                Self::recycle(&mut self.reader, frame);
                return None;
            }
            let pt = &mut self.pad_tracks[idx];
            if still.is_some() && (!frame.keyframe || frame.data().is_empty()) {
                Self::recycle(&mut self.reader, frame);
                continue;
            }
            let held = (pt.held.first().map(|h| h.pts_ns), pt.held.len());
            match pass(&mut pt.gate, pt.kind, (frame.pts_ns, frame.keyframe), held, tick) {
                Pass::Out => {
                    if let Some(out) = self.cue_out(idx, frame, point) {
                        return Some(out);
                    }
                }
                Pass::Drop => {
                    if still.is_some() && frame.pts_ns != PTS_NONE {
                        self.still_passed = self.still_passed.max(Some(frame.pts_ns));
                    }
                    Self::recycle(&mut self.reader, frame);
                }
                Pass::Hold => pt.held.push(frame.owned_in(&mut self.reader)),
                Pass::Replace => {
                    pt.held.drain(..).for_each(|old| Self::recycle(&mut self.reader, old));
                    pt.held.push(frame.owned_in(&mut self.reader));
                }
                Pass::Release => {
                    self.front.push_front(frame);
                    Self::release(pt, &mut self.front);
                }
            }
        }
        None
    }

    /// A caption without a duration ends at its track's next cue, by the Cues at once, else held
    /// until that block is read. It goes without one once a frame of another track is
    /// [`CUE_WAIT_NS`] past it and past the presentation `point`, so a seek's run up to its
    /// target still ends the captions it passes. The blocks of a PGS display set wait for its end
    /// the same way and go out as one. `None` when `frame` was held or a copy of the
    /// held one.
    fn cue_out(&mut self, idx: usize, mut frame: Out, point: u64) -> Option<(usize, Out)> {
        let pts = frame.pts_ns;
        if pts == PTS_NONE {
            // it follows the held one in its lace
            let Some(cue) = self.pad_tracks[idx].let_go() else { return Some((idx, frame)) };
            self.front.push_front(frame);
            return Some((idx, cue));
        }
        let past = |c: &Out| pts > c.pts_ns.saturating_add(CUE_WAIT_NS).max(point);
        let due = |(i, pt): (usize, &PadTrack)| i != idx && pt.cue.as_ref().is_some_and(past);
        if let Some(late) = self.pad_tracks.iter().enumerate().position(due) {
            self.front.push_front(frame);
            return self.pad_tracks[late].let_go().map(|cue| (late, cue));
        }
        let pt = &mut self.pad_tracks[idx];
        if !pt.caption {
            return Some((idx, frame));
        }
        if frame.duration_ns.is_none() {
            let end = cue_end(&self.seek.ends, frame.track_number, pts);
            frame.duration_ns = end.map(|(end, _)| end - pts);
            frame.until_next = end.is_some_and(|(_, stated)| !stated);
        }
        let copy =
            |c: &mut Out| c.pts_ns == pts && (c.data() == frame.data() || c.holds(frame.data()));
        if pt.cue.as_mut().is_some_and(copy) {
            Self::recycle(&mut self.reader, frame);
            return None;
        }
        let ends = if pt.pgs { codec::pgs_ends(frame.data()) } else { None };
        if pt.open
            && ends.is_some()
            && pt.cue.as_ref().is_some_and(|cue| cue.takes_on(&frame))
            && let Some(mut set) = pt.cue.take()
        {
            pt.open = false;
            set.join(frame.data());
            Self::recycle(&mut self.reader, frame);
            frame = set;
        }
        let waiting = pt.let_go();
        pt.endless &= ends != Some(true);
        let goes_on = ends == Some(false) && !pt.endless;
        pt.open = goes_on;
        let out = match frame.duration_ns {
            Some(_) if !goes_on => Some(frame),
            _ => {
                pt.cue = Some(frame.owned_in(&mut self.reader));
                None
            }
        };
        let Some(mut cue) = waiting else {
            return out.map(|frame| (idx, frame));
        };
        if cue.duration_ns.is_none() {
            cue.duration_ns = pts.checked_sub(cue.pts_ns).filter(|&d| d > 0);
            cue.until_next = cue.duration_ns.is_some();
        }
        if let Some(frame) = out {
            self.front.push_front(frame);
        }
        Some((idx, cue))
    }

    fn release(pt: &mut PadTrack, front: &mut std::collections::VecDeque<Out>) {
        pt.gate = Gate::Open;
        while let Some(held) = pt.held.pop() {
            front.push_front(held);
        }
    }

    /// What turns the pad's block into a frame, None to drop it. A track whose record does not
    /// parse is reported once when it is given up on.
    fn reframer_for(&mut self, ctx: &mut Ctx, idx: usize, bytes: &Bytes) -> Option<Reframer> {
        let pt = &mut self.pad_tracks[idx];
        let Some(was) = pt.unstated.map(|told| told.framing).filter(|_| !pt.stored) else {
            return Some(pt.framer());
        };
        let block = match bytes {
            Bytes::Owned(data) => &data[..],
            Bytes::View(view, _) => view.data(),
        };
        let reframer = pt.told_by(block);
        let refused = pt.unstated.is_some_and(|told| told.framing == NalFraming::Refused);
        if refused && was != NalFraming::Refused {
            Self::unframed(ctx, pt.track_number);
        }
        reframer
    }

    fn unframed(ctx: &mut Ctx, track: u64) {
        let (element, error) = (ctx.element(), demux_failed(ctx, DemuxError::Unframed { track }));
        ctx.post(BusMessage::Warning { element, error });
    }

    /// The run ended on a track none of whose blocks said how they are framed.
    fn warn_untold(&mut self, ctx: &mut Ctx) {
        for pt in self.pad_tracks.iter_mut().filter(|pt| pt.linked) {
            if let Some(NalFraming::Untold { missed }) =
                pt.unstated.as_mut().map(|told| &mut told.framing)
                && std::mem::take(missed) > 0
            {
                Self::unframed(ctx, pt.track_number);
            }
        }
    }

    fn drop_unframed(&mut self, bytes: Bytes, t35: Bytes) {
        for dropped in [bytes, t35] {
            if let Bytes::Owned(data) = dropped {
                self.reader.recycle(data);
            }
        }
    }

    /// A Block that fails to reframe is dropped, since input is untrusted. Returns true when
    /// emitted.
    fn emit_frame(&mut self, ctx: &mut Ctx, idx: usize, frame: Out, how: Emit) -> bool {
        let Out {
            track_number,
            pts_ns,
            early,
            duration_ns,
            until_next,
            keyframe,
            mut bytes,
            t35,
            discard_ns,
            cluster,
            blocks,
            again: _,
        } = frame;
        // A picture stands on past zero. A block of sound that starts before it is not played,
        // the part behind zero neither (RFC 9559 section 11.2).
        let early = early && self.pad_tracks[idx].kind == Kind::Audio;
        if early && self.pad_tracks[idx].pcm {
            self.drop_unframed(bytes, t35);
            return false;
        }
        if discard_ns > 0 && self.pad_tracks[idx].pcm {
            // no decoder comes behind it that cuts the padding
            let track = &self.pad_tracks[idx].track;
            let stride = u64::from(track.channels) * u64::from(track.bit_depth.div_ceil(8));
            let shape = (track.sampling_frequency, stride);
            let keep = |len| unpadded(shape, len, discard_ns);
            match &mut bytes {
                Bytes::Owned(data) => data.truncate(keep(data.len())),
                Bytes::View(view, _) => view.set_len(keep(view.len())),
            }
        }
        if !self.pad_tracks[idx].started {
            // ahead of the frame the pad starts with, which the answer frames
            self.pad_tracks[idx].stored = self.pad_tracks[idx].takes_stored(ctx);
        }
        // the block that tells the framing has the parameter sets itself
        let leads = self.pad_tracks[idx].untold();
        let Some(reframer) = self.reframer_for(ctx, idx, &bytes) else {
            self.drop_unframed(bytes, t35);
            return false;
        };
        let pt = &self.pad_tracks[idx];
        let (webvtt, reordered) = (pt.webvtt, pt.reorder.is_some());
        let mut side = std::mem::take(&mut self.side_buf);
        let side_len = if webvtt { 0 } else { side_records(&t35, &mut side) };
        if (side_len > 0 || webvtt)
            && let Bytes::View(_, own) = &mut bytes
        {
            *own = false;
        }
        let as_is = match &mut bytes {
            _ if reordered => false,
            Bytes::View(view, true) => {
                let n = view.len();
                reframer.reframe_in_place(&mut view.as_mut_full()[..n])
            }
            // as stored, with no side data to write beside it
            Bytes::View(view, false) => {
                matches!(reframer, Reframer::Passthrough)
                    && side_len == 0
                    && !webvtt
                    && view.len() >= VIEW_MIN
            }
            Bytes::Owned(_) => false,
        };
        let mut reframe_buf = std::mem::take(&mut self.reframe_buf);
        let data = match &bytes {
            Bytes::Owned(data) => &data[..],
            Bytes::View(view, _) => view.data(),
        };
        let in_pool = !as_is
            && !webvtt
            && !reordered
            && how == Emit::Bounded
            && reframer.rewrites_in_place(data);
        // A frame that times itself lasts that long less the Block's DiscardPadding, so the
        // decoder cuts the padding off the end (RFC 9559 5.1.3.5.7).
        let whole_ns = self.pad_tracks[idx].lasts.frame(data, discard_ns > 0);
        let padded = discard_ns > 0 && whole_ns.is_some();
        let duration_ns = whole_ns.map(|ns| ns.saturating_sub(discard_ns)).or(duration_ns);
        let reframed = if webvtt {
            let addition = match &t35 {
                Bytes::Owned(v) => &v[..],
                Bytes::View(m, _) => m.data(),
            };
            codec::webm_vtt(data, addition, &mut reframe_buf);
            Ok(&reframe_buf[..])
        } else if as_is || in_pool {
            Ok(&data[..0])
        } else {
            reframer.reframe_into(data, &mut reframe_buf)
        };
        let emitted = match reframed {
            Ok(reframed) => {
                self.start_pad(ctx, idx, pts_ns, how, leads);
                let pt = &mut self.pad_tracks[idx];
                // An unstamped laced frame counts with the stamped one before it, a display set as
                // the blocks a restart reads again.
                pt.last = match pt.last {
                    Some((pts, n)) if pts == pts_ns || pts_ns == PTS_NONE => {
                        Some((pts, n.saturating_add(blocks)))
                    }
                    last if pts_ns == PTS_NONE => last,
                    _ => Some((pts_ns, blocks)),
                };
                pt.last_cluster = cluster;
                // An untagged buffer reads as unknown, which a muxer takes for a keyframe.
                let mut flags = if keyframe { BufferFlags::KEYFRAME } else { BufferFlags::DELTA };
                if std::mem::take(&mut pt.discont) {
                    flags |= BufferFlags::DISCONT;
                }
                if early {
                    flags |= BufferFlags::DECODE_ONLY;
                }
                if padded {
                    flags |= BufferFlags::PADDED;
                }
                if until_next {
                    flags |= BufferFlags::UNTIL_NEXT;
                }
                let stamp = Stamp { pad: pt.pad, pts_ns, duration_ns, flags };
                let sent = if reordered {
                    self.send_reordered(ctx, idx, stamp, reframed, how)
                } else if in_pool {
                    self.send_rewritten(ctx, stamp, data, &side[..side_len])
                } else if !as_is {
                    self.send(ctx, stamp, reframed, how, &side[..side_len])
                } else if let Bytes::View(view, _) =
                    std::mem::replace(&mut bytes, Bytes::Owned(empty()))
                {
                    self.send_view(ctx, stamp, view, how)
                } else {
                    false
                };
                if sent && !ctx.still() {
                    self.say_gaps(ctx, idx, pts_ns);
                }
                sent
            }
            Err(cause) if how == Emit::Bounded => {
                let element = ctx.element();
                let error = DemuxError::FrameDropped { track: track_number, cause };
                ctx.post(BusMessage::Warning { element, error: demux_failed(ctx, error) });
                false
            }
            Err(_) => {
                self.lost += 1;
                false
            }
        };
        self.reframe_buf = reframe_buf;
        self.side_buf = side;
        if let Bytes::Owned(data) = bytes {
            self.reader.recycle(data);
        }
        if let Bytes::Owned(data) = t35 {
            self.reader.recycle(data);
        }
        emitted
    }

    /// Holds `bytes` until its presentation stamp is known, `stamp` has its block's time, and
    /// sends the frames stamped by it. A still shows its one picture at once.
    fn send_reordered(
        &mut self,
        ctx: &mut Ctx,
        idx: usize,
        stamp: Stamp,
        bytes: &[u8],
        how: Emit,
    ) -> bool {
        let pt = &mut self.pad_tracks[idx];
        let Some(reorder) = pt.reorder.as_mut().filter(|_| !bytes.is_empty()) else {
            return false;
        };
        let slot = Some(stamp.pts_ns).filter(|&at| at != PTS_NONE);
        let took = reorder.push(bytes, slot, stamp.flags, stamp.duration_ns);
        if ctx.still() {
            reorder.show_front();
        }
        self.send_stamped(ctx, idx, how);
        // a still goes on to the next key past a VOP not coded
        took || !ctx.still()
    }

    fn send_stamped(&mut self, ctx: &mut Ctx, idx: usize, how: Emit) {
        let pad = self.pad_tracks[idx].pad;
        let Some(mut reorder) = self.pad_tracks[idx].reorder.take() else { return };
        while let Some((pts_ns, unit)) = reorder.front() {
            let stamp = Stamp { pad, pts_ns, duration_ns: unit.duration_ns, flags: unit.flags };
            self.send(ctx, stamp, unit.bytes, how, &[]);
            reorder.pop();
        }
        self.pad_tracks[idx].reorder = Some(reorder);
    }

    /// The track ended, the frames still held show in the order known.
    fn finish_reordered(&mut self, ctx: &mut Ctx, idx: usize) {
        let Some(reorder) = self.pad_tracks[idx].reorder.as_mut() else { return };
        reorder.finish();
        self.send_stamped(ctx, idx, Emit::Exact);
    }

    fn say_gaps(&mut self, ctx: &mut Ctx, idx: usize, pts_ns: u64) {
        if pts_ns == PTS_NONE {
            return;
        }
        for (i, pt) in self.pad_tracks.iter_mut().enumerate() {
            // a held caption lies before the gap
            let sparse = i != idx && pt.linked && pt.kind == Kind::Other && pt.cue.is_none();
            if sparse && pt.gap.is_none_or(|said| pts_ns >= said.saturating_add(GAP_EVERY_NS)) {
                pt.gap = Some(pts_ns);
                ctx.push_event(pt.pad, Event::Gap { until: Timestamp::from_nanos(pts_ns) });
            }
        }
    }

    /// `led` when the frame that starts the pad needs no head ahead of it.
    fn start_pad(&mut self, ctx: &mut Ctx, idx: usize, pts_ns: u64, how: Emit, led: bool) {
        let pt = &mut self.pad_tracks[idx];
        if pt.started {
            return;
        }
        pt.started = true;
        let (pad, family) = (pt.pad, pt.out_family());
        Self::announce(ctx, pad, family, &self.pad_tracks[idx].track);
        if led {
            return;
        }
        let head = std::mem::take(self.pad_tracks[idx].head());
        let stamp = Stamp { pad, pts_ns, duration_ns: None, flags: BufferFlags::HEADER };
        self.send(ctx, stamp, &head, how, &[]);
        *self.pad_tracks[idx].head() = head;
    }

    /// A pad that left as stored lost its link. What it told is withdrawn, or the next consumer
    /// were first told the stored one, which it may not take.
    fn untell(&mut self, ctx: &mut Ctx, pad: SrcPad) {
        let of = |pt: &&mut PadTrack| pt.stored && ctx.stream_pad(pt.stream) == Some(pad);
        let Some(pt) = self.pad_tracks.iter_mut().find(of) else {
            return;
        };
        pt.stored = false;
        ctx.withdraw_format(pad);
    }

    fn greet(&mut self, ctx: &mut Ctx, pad: SrcPad) {
        let Some(idx) = self.pad_tracks.iter().position(|pt| pt.linked && pt.pad == pad) else {
            return;
        };
        let pt = &mut self.pad_tracks[idx];
        if pt.takes_stored(ctx) != pt.stored {
            // the one that joined reads the other framing, the pad starts again for all of them
            pt.started = false;
            return;
        }
        let head = std::mem::take(self.pad_tracks[idx].head());
        let pts_ns = self.pad_tracks[idx].last.map_or(0, |(pts, _)| pts);
        let stamp = Stamp { pad, pts_ns, duration_ns: None, flags: BufferFlags::HEADER };
        self.send(ctx, stamp, &head, Emit::Exact, &[]);
        *self.pad_tracks[idx].head() = head;
    }

    /// False while something waits on the pool or once an exact buffer ended the pass.
    fn drain(&mut self, ctx: &mut Ctx) -> bool {
        self.warn_undecoded(ctx);
        self.exact_out = false;
        if !self.drain_pending(ctx) {
            return false;
        }
        if self.still_done {
            return true;
        }
        let pulled = ctx.pulls(Self::IN);
        let point = Self::point(ctx);
        let still = self.still_track(ctx);
        loop {
            while let Some((idx, frame)) = self.next_frame(pulled, point, still) {
                let (track, pts, keyframe) = (frame.track_number, frame.pts_ns, frame.keyframe);
                let emitted = self.emit_frame(ctx, idx, frame, Emit::Bounded);
                if still.is_some() && emitted && keyframe {
                    self.finish_still(ctx, pulled);
                    self.warn_undecoded(ctx);
                    return self.pending.is_empty() && !self.exact_out;
                }
                if !self.pending.is_empty() {
                    self.warn_undecoded(ctx);
                    return false;
                }
                if Some(track) == self.key_track && pts != PTS_NONE {
                    self.key_out(ctx, pulled, pts);
                }
                if self.exact_out {
                    self.warn_undecoded(ctx);
                    return false;
                }
            }
            let judged = self.judged(ctx, pulled);
            if self.sought.as_ref().is_some_and(|sought| sought.missed) {
                self.go_back(ctx);
            }
            if !self.end_over(ctx) && !judged {
                break;
            }
        }
        self.warn_undecoded(ctx);
        true
    }

    /// Ends the pad of each linked picture or sound track the walk read past, by its cues when
    /// it has some, else by the stream alone, so its consumers end while the others play on.
    /// True when one ended.
    fn end_over(&mut self, ctx: &mut Ctx) -> bool {
        let Some(at) = self.read_to else { return false };
        let from = self.restart_ns;
        let mut ended = false;
        for idx in 0..self.pad_tracks.len() {
            if !over_now(&self.pad_tracks[idx], at, from, &self.seek.tails) {
                continue;
            }
            self.finish_reordered(ctx, idx);
            let pt = &mut self.pad_tracks[idx];
            pt.over = true;
            ended = true;
            let (track, last) = (pt.track_number, pt.read_to.unwrap_or(from));
            log!(&*ctx, Level::Info, "track_over", track = track, last = last, at = at);
            // none of its keyframes goes out any more
            self.sought = self.sought.take().filter(|_| self.seek.grown.key != Some(track));
            ctx.end_src(pt.pad);
        }
        ended
    }

    /// Drops a false keyframe from the index. One held back from the video gate walks back to
    /// the entry before it when `back`, so the decode starts at a random access point. Past
    /// [`MAX_KEY_BACKS`] the gate takes the next one on the container's flag. False when there
    /// was none.
    fn judged(&mut self, ctx: &Ctx, back: bool) -> bool {
        let Some((pts, verdict)) = self.false_key.take() else { return false };
        let (key, tick) = (self.key_track, self.tick(back));
        let held = back && verdict == FalseKey::Held && ctx.pulls(Self::IN);
        let before = match self.seek.grows() {
            false => self.false_cue(key, pts, tick, held),
            true => {
                let grown = &mut self.seek.grown;
                let dropped = grown.drop_near(|t: u64| t.abs_diff(pts) <= tick);
                let prior = grown.entries.iter().rev().find(|e| e.time_ns < pts);
                let before = dropped.then(|| prior.map(|e| (e.byte, e.time_ns)));
                if dropped {
                    self.publish(ctx);
                }
                before
            }
        };
        let taken = verdict == FalseKey::Taken;
        log!(ctx, Level::Warn, "false_key", pts = pts, indexed = before.is_some(), taken = taken);
        if self.seek.false_cues.due() {
            self.publish(ctx);
        }
        // one held with no walk back counts too, pushed or without Cues it is dropped
        if verdict == FalseKey::Held {
            self.key_backs = self.key_backs.saturating_add(1);
        }
        if ctx.still() && before.is_some() {
            self.record_still_false_key(pts);
        }
        if let Some(prior) = before.filter(|_| held) {
            if ctx.still() && prior.is_none() && self.walk_from <= self.seek.parsed.first_cluster {
                // Already walking from the first cluster, keep scanning forward for a real RAP.
                return true;
            }
            // the file start read again takes the same keyframe, so it spends the steps
            if !ctx.still() && prior.is_none() {
                self.key_backs = MAX_KEY_BACKS;
            }
            let (byte, at) = prior.unwrap_or((self.seek.parsed.first_cluster, 0));
            log!(ctx, Level::Debug, "key_back", at = byte, pts = at, backs = self.key_backs);
            self.step_back(byte, at);
        }
        true
    }

    /// Whether `frame` of pad `idx` is a picture that says no keyframe came at or before the
    /// target since the landing. A picture never comes ahead of a keyframe shown before it. The
    /// keyframe that starts the video ends the search.
    fn passed(&mut self, idx: usize, frame: &Out, tick: u64) -> bool {
        let pt = &self.pad_tracks[idx];
        let Some(sought) = self.sought.as_mut() else { return false };
        if self.seek.grown.key != Some(pt.track_number) || frame.pts_ns == PTS_NONE {
            return false;
        }
        let late = frame.pts_ns > sought.target;
        let opens = |from: u64| frame.keyframe && frame.pts_ns.saturating_add(tick) >= from;
        if !matches!(pt.gate, Gate::Keyframe { from } if late || !opens(from)) {
            self.sought = None;
            return false;
        }
        if late {
            sought.past = Some(frame.cluster);
        }
        sought.missed = frame.pts_ns > sought.until;
        sought.missed
    }

    /// Notes where the walk landed at its first block. One late or far too early goes elsewhere at
    /// once, before a frame goes out. True when the walk starts over.
    fn landed(&mut self, ctx: &Ctx) -> bool {
        let walk = &self.pull.walk;
        let at = (walk.cluster_base_tick.max(0) as u64).saturating_mul(walk.scale);
        let cluster = walk.cluster;
        // asked for each block, the Cues lead to the first alone
        (self.led.is_some() && self.misled(ctx, Some((cluster, at))))
            || self.lands(ctx, cluster, at)
    }

    /// Whether the Cues put the seek where no Cluster of its time is, as those of a file changed or
    /// cut since they were written do. It goes by estimate then, as without Cues, and the walk
    /// starts over. A Cluster later than the cue has not the block the cue names. The Cues stay,
    /// one Cluster damaged says nothing of the others.
    fn misled(&mut self, ctx: &Ctx, landed: Option<(u64, u64)>) -> bool {
        let Some(Led { byte, time, key }) = self.led.take() else { return false };
        // a block may lie ahead of its Cluster's time by a few pictures
        let fits = |(cluster, at): (u64, u64)| {
            at <= time.saturating_add(if cluster == byte { crate::mkv::index::REORDER } else { 0 })
        };
        if landed.is_some_and(fits) {
            return false;
        }
        if landed.is_none() && self.cut_before(byte) {
            return false;
        }
        let (sought, at) = self.estimated(key);
        log!(ctx, Level::Warn, "cue_misplaced", cued = byte, pts = time, at = at);
        self.sought = Some(sought);
        self.step_back(at, 0);
        true
    }

    /// The search for the keyframe of a seek to `target` and where it starts by the file's length
    /// and Duration alone.
    fn estimated(&self, target: u64) -> (Sought, u64) {
        let first = self.seek.parsed.first_cluster;
        let sought = Sought::new(self.within(target), self.seek.grown.back(), first);
        let at = self.by_length(sought.want());
        (sought, at)
    }

    /// The byte of `time` by the file's length and Duration, the first Cluster without them.
    fn by_length(&self, time: u64) -> u64 {
        let first = self.seek.parsed.first_cluster;
        match (self.seek.file_len, self.seek.duration.nanos()) {
            (Some(len), Some(whole)) if whole > 0 => {
                let at = u128::from(time) * u128::from(len) / u128::from(whole);
                (at.min(len.into()) as u64).max(first)
            }
            _ => first,
        }
    }

    /// Where a still that found no keyframe from its target on is read from next and the time a
    /// keyframe shows from there, the last one the walk passed. Without one what lies between the
    /// last one known and where the walk began may hold later ones. It is read back from the end
    /// by twice as far a try and at most [`BACK_FAR`].
    fn still_back(&mut self) -> (u64, u64) {
        let (target, from) = (self.cued_from, self.walk_from);
        if let Some(passed) = self.still_passed.take() {
            return (self.seek.grown.before(passed).map_or(from, |key| key.0), passed);
        }
        let known = self.seek.grown.before(target).map_or(from, |key| key.0);
        let far = self.by_length(self.within(target).saturating_sub(BACK_FAR)).max(known);
        let len = self.seek.file_len.filter(|_| self.seek.grows() && from > far);
        let Some(len) = len else { return (known, 0) };
        let step = 2 * len.saturating_sub(from).max(STILL_BACK);
        (from.saturating_sub(step).max(far), target)
    }

    /// An estimate between the Cues of another track found nothing but the end. In a file that is
    /// whole those lie and it goes by the length. False past the cut of one cut short.
    fn past_the_end(&mut self, ctx: &Ctx, target: u64) -> bool {
        let from = self.walk_from;
        let (sought, at) = self.estimated(target);
        if self.seek.cues.is_empty() || at >= from || self.cut_before(from) {
            return false;
        }
        log!(ctx, Level::Warn, "cue_misplaced", cued = from, pts = target, at = at);
        self.sought = Some(sought);
        self.step_back(at, 0);
        true
    }

    /// Whether the walk ended in a file cut short with `byte` past the cut. What a cue there names
    /// is gone, no estimate finds it.
    fn cut_before(&self, byte: u64) -> bool {
        let read = self.pull.win.as_ref().map(|win| win.base + win.mem.len() as u64);
        let len = read.unwrap_or(u64::MAX).min(self.seek.source_len.unwrap_or(u64::MAX));
        byte >= len && self.seek.parsed.segment_end.is_some_and(|end| len < end)
    }

    fn lands(&mut self, ctx: &Ctx, cluster: u64, at: u64) -> bool {
        let Some(sought) = self.sought.as_mut().filter(|s| s.landed.is_none()) else {
            return false;
        };
        if let Some(byte) = sought.lands(self.walk_from, cluster, at) {
            let want = sought.want();
            log!(ctx, Level::Debug, "land_again", at = byte, pts = want, landed = at);
            self.step_back(byte, want);
            return true;
        }
        let key = self.seek.grown.key;
        let waits = |pt: &PadTrack| {
            pt.linked && key == Some(pt.track_number) && matches!(pt.gate, Gate::Keyframe { .. })
        };
        if at > sought.target || !self.pad_tracks.iter().any(waits) {
            self.sought = None;
        }
        false
    }

    /// Starts the walk over further back for a keyframe at or before the target, at the last one
    /// read when it lies within. Without one there it goes on at the target. False when it stays
    /// where it is.
    fn go_back(&mut self, ctx: &Ctx) -> bool {
        let Some(mut sought) = self.sought.take() else { return false };
        let (target, want) = (sought.target, sought.wants_next());
        let read = self.seek.grown.before(target).filter(|key| key.1 >= want);
        let further = if read.is_none() { sought.further() } else { None };
        let on = sought.past.map(|past| (past, target));
        let Some((byte, at)) = read.or(further.map(|byte| (byte, want))).or(on) else {
            return false;
        };
        log!(ctx, Level::Debug, "go_back", at = byte, pts = at, target = target);
        self.sought = further.map(|_| sought);
        self.step_back(byte, at);
        true
    }

    /// The last cue of the key track not judged false before the false keyframe at `pts` when it
    /// is `held` for a walk back, none when no cue is there. The cue leaves the index when a
    /// random access point was read within [`MAX_KEY_BACKS`] cues before it, so a walk back from
    /// it finds one.
    fn false_cue(
        &mut self,
        key: Option<u64>,
        pts: u64,
        tick: u64,
        held: bool,
    ) -> Option<Option<(u64, u64)>> {
        let (seek, track) = (&mut self.seek, key?);
        let view = seek.cues.track(track)?;
        let times = view.times();
        let cued = near(times, pts, tick);
        if cued.is_empty() {
            return None;
        }
        let within = times[cued.start.saturating_sub(MAX_KEY_BACKS)].saturating_sub(tick);
        if self.rap_read.is_some_and(|read| read >= within) {
            seek.false_cues.mark(track, times.len(), cued.clone());
        }
        if !held {
            return Some(None);
        }
        let prior = seek.false_cues.prior(track, cued.start);
        Some(prior.map(|at| (view.clusters()[at], times[at])))
    }

    /// The walk restarts at `byte`, an earlier keyframe's at `at`, as after a seek there. Video
    /// waits for a keyframe from `at`, a track that put out frames drops what it reads again.
    fn step_back(&mut self, byte: u64, at: u64) {
        let pull = &mut self.pull;
        pull.plan.reset();
        (pull.win, pull.stash) = (None, None);
        pull.walk.restart(byte, byte != 0 && byte != self.seek.segment_data_start);
        self.seek.grown.jump(false);
        self.walk_at(byte);
        self.rap_read = None;
        while let Some(frame) = self.front.pop_front() {
            Self::recycle(&mut self.reader, frame);
        }
        for pt in self.pad_tracks.iter_mut().filter(|pt| pt.linked) {
            pt.gate = match (pt.kind, pt.gate, pt.last) {
                (Kind::Video, Gate::Keyframe { from }, _) => Gate::Keyframe { from: from.min(at) },
                (_, Gate::Open, Some((pts, left))) => Gate::Resume { pts, left, inside: false },
                (_, gate, _) => gate,
            };
            // what is held is read again from `byte` on
            let kept = pt.held.partition_point(|frame| frame.cluster < byte);
            pt.held.drain(kept..).for_each(|frame| Self::recycle(&mut self.reader, frame));
            pt.went_back();
        }
        self.pull.walk.lead = self.lead(Timestamp(at));
    }

    fn key_out(&mut self, ctx: &mut Ctx, pulled: bool, pts: u64) {
        if !pulled {
            let front: usize = self
                .front
                .iter()
                .map(|o| match &o.bytes {
                    Bytes::Owned(data) => data.len(),
                    Bytes::View(view, _) => view.len(),
                })
                .sum();
            let out = self.taken.saturating_sub((self.reader.held() + front) as u64);
            self.measured.note(out, Timestamp::from_nanos(pts));
        }
        let (index, measured, walk) = (&self.rated, self.measured, &mut self.pull.walk);
        self.teller.tell_at(ctx, Self::IN, Timestamp::from_nanos(pts), |at| {
            let rate =
                index.as_ref().and_then(|i| rate::of_index(i, at)).or_else(|| measured.rate());
            if let Some(b) = rate {
                walk.pace(b.bits_per_second);
            }
            rate
        });
    }

    fn flush_exact(&mut self, ctx: &mut Ctx) {
        while let Some(c) = self.pending.pop_front() {
            match c.view {
                Some(view) => Self::emit_view(ctx, c.stamp, view),
                None => {
                    let (payload, side) = c.payload();
                    if !Self::emit_exact(ctx, c.stamp, &payload[c.off..], side) {
                        self.mark_next(c.stamp.pad);
                    }
                }
            }
            recycle_park(&mut self.park_free, c.bytes);
        }
        self.sought = None;
        if self.still_done {
            if self.seek.false_cues.untold() {
                self.publish(ctx);
            }
            return;
        }
        let (pulled, point) = (ctx.pulls(Self::IN), Self::point(ctx));
        let still = self.still_track(ctx);
        self.up = None;
        // nothing more is read to walk back to, a false key opens the gate
        self.key_backs = MAX_KEY_BACKS;
        self.emit_all(ctx, pulled, point, still);
        if still.is_none() {
            // A track that ended at or before its line ends with its last block held.
            for pt in &mut self.pad_tracks {
                Self::release(pt, &mut self.front);
            }
            self.emit_all(ctx, pulled, point, None);
            // A track's last caption has no next block to end it.
            for idx in 0..self.pad_tracks.len() {
                self.finish_reordered(ctx, idx);
                if let Some(cue) = self.pad_tracks[idx].cue.take() {
                    self.emit_frame(ctx, idx, cue, Emit::Exact);
                }
            }
        }
        // the false keys judged since the last publish
        if self.seek.false_cues.untold() {
            self.publish(ctx);
        }
    }

    fn emit_all(&mut self, ctx: &mut Ctx, pulled: bool, point: u64, still: Option<u64>) {
        loop {
            while let Some((idx, frame)) = self.next_frame(pulled, point, still) {
                let keyframe = frame.keyframe;
                let emitted = self.emit_frame(ctx, idx, frame, Emit::Exact);
                if still.is_some() && emitted && keyframe {
                    self.finish_still(ctx, pulled);
                    return;
                }
            }
            let judged = self.judged(ctx, false);
            if !self.end_over(ctx) && !judged {
                return;
            }
        }
    }

    fn point(ctx: &Ctx) -> u64 {
        ctx.presentation_point().and_then(|point| point.nanos()).unwrap_or(0)
    }

    fn drop_staged(&mut self) {
        while let Some(c) = self.pending.pop_front() {
            recycle_park(&mut self.park_free, c.bytes);
        }
        for pt in &mut self.pad_tracks {
            pt.held.drain(..).chain(pt.cue.take()).for_each(|f| Self::recycle(&mut self.reader, f));
            pt.reorder.iter_mut().for_each(|reorder| reorder.reset());
        }
        self.resync();
    }

    fn resync(&mut self) {
        self.reader.resync_streaming();
        self.seek.grown.jump(false);
        while let Some(frame) = self.front.pop_front() {
            Self::recycle(&mut self.reader, frame);
        }
    }

    /// Video waits for a keyframe. Audio passes from the point less pre-roll and a tick (RFC 9559
    /// section 11.1).
    fn gate_tracks(&mut self, ctx: &Ctx) {
        let point = ctx.presentation_point().and_then(|point| point.nanos());
        let tick = self.tick(ctx.pulls(Self::IN));
        // the Cluster a still is read from may hold keyframes before the one sought
        let still = point.filter(|_| ctx.still()).unwrap_or(0);
        for pt in &mut self.pad_tracks {
            (pt.started, pt.last, pt.gap, pt.read_to, pt.over) = (false, None, None, None, false);
            pt.walked = None;
            pt.gate = match (pt.kind, point) {
                (Kind::Video, _) => Gate::Keyframe { from: still },
                (Kind::Audio, Some(point)) => {
                    Gate::Line { line: point.saturating_sub(pt.pre_roll_ns).saturating_sub(tick) }
                }
                _ => Gate::Open,
            };
        }
        self.video_from = ctx.seek_target().and_then(|target| target.at.nanos());
        (self.read_to, self.rap_read, self.key_backs) = (None, None, 0);
        self.restart_ns = self.video_from.or(point).unwrap_or(0);
    }

    /// A relinked track drops what it reads again up to its last frame out, so nothing is seen
    /// twice. A restart drops the frames the track parked for a full pool, they were read ahead
    /// of it and would go out first, a decoder taking its time from them. The other tracks keep
    /// theirs, they resume past them.
    fn relink(&mut self, ctx: &Ctx, pad: SrcPad, on: bool, restart: Option<SeekTarget>) {
        let Some(idx) =
            self.pad_tracks.iter().position(|pt| ctx.stream_pad(pt.stream) == Some(pad))
        else {
            return;
        };
        // a restart ends the still of a Key seek, whichever track it brings
        if self.pad_tracks[idx].kind == Kind::Video || !ctx.still() {
            self.still_done = false;
            self.held_false_keys = [None; 8];
        }
        self.leave_cued(idx);
        let tick = self.tick(ctx.pulls(Self::IN));
        if restart.is_some() && on {
            self.had.clear();
            let old = self.pad_tracks[idx].pad;
            for _ in 0..self.pending.len() {
                let Some(c) = self.pending.pop_front() else { break };
                if c.stamp.pad == pad || c.stamp.pad == old {
                    recycle_park(&mut self.park_free, c.bytes);
                } else {
                    self.pending.push_back(c);
                }
            }
            self.resync();
            self.reader.restart_at(restart.map(|target| target.to_byte));
            // A held caption stays, its block may lie before the restart, cue_out drops a copy
            // read again.
            for pt in self.pad_tracks.iter_mut().filter(|pt| pt.linked) {
                pt.went_back();
                pt.held.drain(..).for_each(|frame| Self::recycle(&mut self.reader, frame));
                if let Some((pts, left)) = pt.last {
                    pt.gate = Gate::Resume { pts, left, inside: false };
                }
                pt.read_to = None;
            }
            (self.read_to, self.rap_read, self.key_backs) = (None, None, 0);
            self.restart_ns = restart.and_then(|t| t.at.nanos()).unwrap_or(0);
        }
        let pt = &mut self.pad_tracks[idx];
        let last = pt.last.map_or(PTS_NONE, |(pts, _)| pts);
        log!(
            ctx,
            Level::Debug,
            "relink",
            track = idx,
            on = on,
            restart = restart.map_or(PTS_NONE, |t| t.at.nanos().unwrap_or(PTS_NONE)),
            last_out = last,
        );
        pt.held.drain(..).chain(pt.cue.take()).for_each(|f| Self::recycle(&mut self.reader, f));
        pt.reorder.iter_mut().for_each(|reorder| reorder.reset());
        (pt.pad, pt.linked, pt.started, pt.last, pt.gap) = (pad, on, false, None, None);
        (pt.read_to, pt.over, pt.walked) = (None, false, None);
        let from = restart.and_then(|target| target.at.nanos());
        pt.gate = match (pt.kind, from) {
            (Kind::Video, _) => Gate::Keyframe { from: 0 },
            (Kind::Audio, Some(point)) => {
                Gate::Line { line: point.saturating_sub(pt.pre_roll_ns).saturating_sub(tick) }
            }
            _ => Gate::Open,
        };
    }

    /// `stamp` is the stream time of the byte the source restarted at, not a media timestamp. A
    /// key past `point` is the first cued, one the Cues leave out may come before it.
    fn hold_video(&mut self, from: u64, stamp: Timestamp, point: u64) {
        if from > point || !stamp.nanos().is_some_and(|read_from| read_from < from) {
            return;
        }
        self.held_video_from = Some(from);
        for pt in self.pad_tracks.iter_mut().filter(|pt| pt.kind == Kind::Video) {
            pt.gate = Gate::Keyframe { from };
        }
    }

    fn announce(ctx: &mut Ctx, pad: SrcPad, family: &'static str, track: &Track) {
        log!(
            &*ctx,
            Level::Debug,
            "announce",
            family = family,
            width = track.pixel_width,
            height = track.pixel_height,
        );
        // `CodecDelay` rides the format for the decoder to take off the stamps (RFC 9559 sections
        // 5.1.4.1.25 and 11.2).
        let delay = track.codec_delay_ns.min(i64::MAX as u64) as i64;
        let delayed = delay > 0 && codec::is_audio_family(family);
        let delay = delayed.then_some((codec::FIELD_DELAY, ValueDesc::Int(delay)));
        if family == FAMILY_FLAC {
            let mut fields = vec![
                ("rate", ValueDesc::Int(track.sampling_frequency as i64)),
                ("channels", ValueDesc::Int(track.channels as i64)),
                ("sample", ValueDesc::Id(sample_name(track.bit_depth))),
            ];
            fields.extend(delay);
            ctx.announce_format(pad, FAMILY_FLAC, &fields);
        } else if family == "audio/raw" {
            let mut fields = vec![
                (profluens_audio::FIELD_RATE, ValueDesc::Int(track.sampling_frequency as i64)),
                (profluens_audio::FIELD_CHANNELS, ValueDesc::Int(i64::from(track.channels.max(1)))),
                (
                    profluens_audio::FIELD_SAMPLE,
                    ValueDesc::Id(codec::pcm_sample(track).unwrap_or("s16")),
                ),
            ];
            fields.extend(delay);
            ctx.announce_format(pad, family, &fields);
        } else if family == "aac" && track.sampling_frequency > 0.0 {
            let mut fields = vec![
                ("rate", ValueDesc::Int(track.sampling_frequency as i64)),
                ("channels", ValueDesc::Int(track.channels as i64)),
            ];
            fields.extend(delay);
            ctx.announce_format(pad, "aac", &fields);
        } else if let Some(delay) = delay {
            ctx.announce_format(pad, family, &[delay]);
        } else if codec::is_video_family(family)
            && track.pixel_width != 0
            && track.pixel_height != 0
        {
            // Colour values are H.273 code points (RFC 9559 section 5.1.4.1.31), announced only
            // when declared.
            let mut fields: Vec<(&str, ValueDesc)> = vec![
                ("width", ValueDesc::Int(track.pixel_width as i64)),
                ("height", ValueDesc::Int(track.pixel_height as i64)),
            ];
            let colour = crate::mkv::color_map::colour_of(track);
            let mut stated = [("", ValueDesc::Int(0)); profluens_video::color::FIELDS.len()];
            let n = colour.write_fields(&mut stated);
            fields.extend_from_slice(&stated[..n]);
            ctx.announce_format(pad, family, &fields);
        } else {
            ctx.announce_format(pad, family, &[]);
        }
    }
}

#[cfg(feature = "mkv_demux")]
impl MkvDemux {
    // Cold path, once at preroll.
    #[allow(clippy::disallowed_methods)]
    fn index_head(&mut self, ctx: &Ctx) {
        let seek = &mut self.seek;
        let parsed = &seek.parsed;
        seek.tick = parsed.tick;
        seek.duration = parsed.duration_ns.map_or(Timestamp::NONE, Timestamp);
        // A restart before the walk passes Info still stamps by the file's scale.
        (self.pull.walk.scale, self.pull.walk.duration_ns) = (seek.tick, parsed.duration_ns);
        seek.file_len = match (parsed.segment_end, seek.source_len) {
            (Some(end), Some(len)) => Some(end.min(len)),
            (end, len) => end.or(len),
        };
        self.pull.walk.head_end = parsed.segment_end;
        self.pull.walk.head_len = parsed.first_cluster;
        seek.segment_data_start = parsed.segment_data_start();
        let (cues_at, head_at) = (parsed.cues_pos(), parsed.next_head());
        // A front SeekHead may name only another SeekHead, the one hop followed for Cues.
        seek.hop = cues_at.is_none() && head_at.is_some();
        seek.read = match (seek.cues.is_empty(), cues_at.or(head_at)) {
            (true, Some(at)) => CuesRead::Want { at, len: CUES_FIRST },
            _ => CuesRead::Done,
        };
        let first =
            |kind| self.pad_tracks.iter().find(|pt| pt.kind == kind).map(|pt| pt.track_number);
        seek.grown.key = first(Kind::Video).or_else(|| first(Kind::Audio));
        self.cues_changed(ctx);
    }

    /// The index of a file without Cues, or with those of another video, grows by the keyframes of
    /// a video that plays. It moves to the first linked one when its own is not, a sound alone
    /// leaves it. The index published stays until a keyframe of the new one is read. Without a
    /// Duration and Cues the entries alone place a seek, those read are then kept.
    fn follow_linked(&mut self, start: bool) {
        let linked = || self.pad_tracks.iter().filter(|pad_track| pad_track.linked);
        let key =
            linked().find(|pad_track| pad_track.track.pixel_width > 0).or_else(|| linked().next());
        self.key_track = key.map(|pad_track| pad_track.track_number);
        let seek = &mut self.seek;
        let mut videos = self.pad_tracks.iter().filter(|pt| pt.linked && pt.kind == Kind::Video);
        let first = videos.clone().next().map(|pt| pt.track_number);
        let cued =
            |pt: &PadTrack| pt.kind == Kind::Video && seek.cues.track(pt.track_number).is_some();
        let other = !videos.clone().any(cued) && !seek.cues.is_empty();
        let unkeyed = self.input != Input::Pushed && first.is_some() && other;
        if unkeyed && !seek.unkeyed {
            // what was read under the Cues grew nothing
            seek.grown.jump(start);
        }
        seek.unkeyed = unkeyed;
        let Some(first) = first else { return };
        if videos.any(|pt| seek.grown.key == Some(pt.track_number))
            || !(start || seek.duration.is_some() || !seek.cues.is_empty())
        {
            return;
        }
        seek.grown = Grown::of(first);
        seek.grown.jump(start);
        self.sought = None;
        self.reader.marks().for_each(drop);
        self.reader.mark(seek.grown.key.filter(|_| seek.cues.is_empty()));
    }

    /// A restart byte other than the file or Segment start may land inside an element, so the
    /// walk scans for a Cluster there. Coalesced resets leave no other clue.
    fn mid_segment(&self, byte: u64) -> bool {
        byte != 0 && byte != self.seek.segment_data_start
    }

    /// How far ahead of its target a sound alone is read for its decoder, 0 beside video.
    fn sound_lead(&self) -> u64 {
        let linked = || self.pad_tracks.iter().filter(|pt| pt.linked);
        if linked().any(|pt| pt.kind == Kind::Video) {
            return 0;
        }
        let sounds = linked().filter(|pt| pt.kind == Kind::Audio);
        sounds.map(|pt| audio_lead(&pt.track, self.seek.tick)).max().unwrap_or(0)
    }

    /// Where the walk restarts for `from`, its time when that is an estimate. A cue-less file's
    /// estimated byte lands on the first keyframe after it, so it aims the keyframe spacing ahead
    /// of the target for one before it, no further back than the last one read before it.
    fn aimed(&self, from: SeekTarget) -> (u64, Option<u64>) {
        let (grown, byte) = (&self.seek.grown, from.to_byte);
        let keyed = !self.seek.unkeyed && grown.keyed(byte);
        let estimated = self.seek.grows() && self.mid_segment(byte) && !keyed;
        let (Some(index), Some(at)) = (self.rated.as_ref().filter(|_| estimated), from.at.nanos())
        else {
            return (byte, None);
        };
        let aim = self.within(at).saturating_sub(grown.back());
        let aimed = index.resolve(Timestamp(aim)).map_or(byte, |(aimed, _)| aimed.min(byte));
        match grown.before(at.saturating_sub(self.sound_lead())).filter(|key| key.0 >= aimed) {
            Some((key, time)) => (key, Some(time)),
            None => (aimed, Some(aim)),
        }
    }

    /// The time a search by estimate goes for, no later than the film is known to last. By a target
    /// past its end the estimate is the end, with nothing behind it to read.
    fn within(&self, target: u64) -> u64 {
        let read = self.seek.grown.entries.last().map_or(0, |last| last.time_ns);
        let whole = self.seek.duration.nanos().filter(|&whole| whole > 0);
        whole.map_or(target, |whole| target.min(whole.max(read)))
    }

    /// Where a seek planned on `from` starts, the last keyframe read before its target. The one it
    /// names is the last published, which may lie minutes before. A restart for a track that
    /// joins starts where it was planned, it may go back for more than a keyframe.
    fn last_read(&self, from: SeekTarget) -> SeekTarget {
        let grown = &self.seek.grown;
        let keyed = self.seek.cues.is_empty() && grown.keyed(from.to_byte);
        // the key it was planned on, which a sound alone is read from ahead of
        let planned = self.rated.as_ref().zip(self.video_from).is_some_and(|(index, key)| {
            let entry = index.keyframe(Timestamp(key)).filter(|entry| entry.time_ns == key);
            entry
                .is_some_and(|entry| (entry.restart, entry.restart_ns) == (from.to_byte, from.at.0))
        });
        let seeks = keyed && planned;
        let until = self.cued_from.saturating_sub(self.sound_lead());
        match grown.before(until).filter(|key| seeks && key.0 > from.to_byte) {
            Some((to_byte, time)) => SeekTarget { to_byte, at: Timestamp(time) },
            None => from,
        }
    }

    /// How far a walk behind a flush reads before anything goes out. Without a Duration a target
    /// past the keyframes known is placed by the last of them, which may lie an hour before. A
    /// track that joins meanwhile leaves the walk as it is.
    fn reaches(&self, ctx: &Ctx) -> Option<u64> {
        let (seek, target) = (&self.seek, self.cued_from);
        let placed = seek.duration.is_some() || !seek.cues.is_empty();
        // a still a track joined ahead of leaves its video waiting too
        let mut linked = self.pad_tracks.iter().filter(|pt| pt.linked);
        let waits = linked.clone().any(|pt| matches!(pt.gate, Gate::Keyframe { from: 1.. }))
            && linked.all(|pt| pt.last.is_none());
        let flushed = self.video_from.is_some() || self.reach.is_some() || waits;
        let walks = flushed && !placed && seek.read == CuesRead::Done && !ctx.still();
        let past = seek.grown.entries.last().is_some_and(|last| last.time_ns <= target);
        let shown = |pt: &PadTrack| {
            pt.linked && pt.kind == Kind::Video && seek.grown.key == Some(pt.track_number)
        };
        (walks && past && self.pad_tracks.iter().any(shown)).then_some(target)
    }

    /// The walk is past the target or at the end, the run starts at the last keyframe before it.
    fn reached(&mut self, ctx: &Ctx) {
        let key = self.reach.take().and_then(|target| self.seek.grown.before(target));
        self.publish(ctx);
        if let Some((to_byte, time)) = key {
            log!(ctx, Level::Debug, "reached", at = to_byte, pts = time, target = self.cued_from);
            self.restart_pull(ctx, SeekTarget { to_byte, at: Timestamp(time) });
        }
    }

    /// A restart for a track that joined may name a place past what the video that plays on has
    /// read, behind a seek that reads up to its target. The walk then starts at the last picture
    /// put out, past it the video went on behind a hole.
    fn not_past_the_video(&self, byte: u64) -> u64 {
        let resumes = |pt: &&PadTrack| {
            !pt.over && pt.kind == Kind::Video && matches!(pt.gate, Gate::Resume { .. })
        };
        let pads = self.pad_tracks.iter().filter(resumes);
        pads.map(|pt| pt.last_cluster).fold(byte, u64::min)
    }

    /// Where a walk from `byte` starts for the caption tracks that start with it. No index says
    /// where a caption up at the target is stored, so it goes back up to [`CAPTION_REACH`] of the
    /// target, beside video at most [`CAPTION_BYTES`]. One walked from there to `byte` has put out
    /// what lies between.
    fn with_captions(&self, byte: u64) -> u64 {
        let linked = |kind| self.pad_tracks.iter().filter(move |pt| pt.linked && pt.kind == kind);
        let Some(index) = self.rated.as_ref() else {
            return byte;
        };
        let reach = Timestamp(self.cued_from.saturating_sub(CAPTION_REACH));
        let video = linked(Kind::Video).next().is_some();
        let least = if video { byte.saturating_sub(CAPTION_BYTES) } else { 0 };
        let back = index.resolve(reach).map_or(byte, |(back, _)| back);
        let back = back.max(least).min(byte);
        let read = |(from, to): (u64, u64)| from <= back && byte <= to;
        // read by its cues when those name its blocks
        let of = &self.seek.of_cues;
        let aside = |pt: &PadTrack| of.aside_on && of.aside.contains(&pt.track_number);
        let starts =
            |pt: &PadTrack| pt.last.is_none() && !pt.walked.is_some_and(read) && !aside(pt);
        if linked(Kind::Other).any(starts) { back } else { byte }
    }

    /// The walk got to `cluster`, a `still` puts out none of the captions it passes.
    fn captions_to(&mut self, cluster: u64, still: bool) {
        self.cluster_at = cluster;
        for pt in self.pad_tracks.iter_mut().filter(|pt| pt.kind == Kind::Other) {
            pt.walked = pt.walked.filter(|_| !still).map(|(from, to)| (from, to.max(cluster)));
        }
    }

    /// The walk goes on at `byte`, behind a gap where the captions were not read up to there.
    fn walk_at(&mut self, byte: u64) {
        (self.walk_from, self.cluster_at) = (byte, 0);
        for pt in self.pad_tracks.iter_mut().filter(|pt| pt.kind == Kind::Other) {
            let near = pt.walked.filter(|&(from, to)| from <= byte && byte <= to);
            pt.walked = near.or(pt.linked.then_some((byte, byte)));
        }
    }

    fn restart_pull(&mut self, ctx: &Ctx, from: SeekTarget) {
        if let CuesRead::Asked { at, len, .. } = self.seek.read {
            self.seek.read = CuesRead::Want { at, len };
        }
        self.side.read.iter_mut().for_each(asked_again);
        self.sets.iter_mut().for_each(asked_again);
        self.had.clear();
        if let Some(c) = self.cued.as_mut() {
            c.restart(self.cued_from);
        }
        self.below.leave();
        if std::mem::take(&mut self.cued_over) {
            self.cued_off = false;
        }
        let from = self.last_read(from);
        let (aimed, aim) = self.aimed(from);
        // a cue may name a byte past what a file offset holds
        let kept = self.not_past_the_video(aimed).min(i64::MAX as u64);
        let uncued = self.seek.grows() && self.seek.read == CuesRead::Done;
        let byte = if uncued && !ctx.still() { self.with_captions(kept) } else { kept };
        let target = from.at.nanos().filter(|_| uncued && !ctx.still() && aim.is_some());
        let video = self.pad_tracks.iter().any(|pt| pt.linked && pt.kind == Kind::Video);
        // gone back for captions with no video to wait for, it lands ahead of the reach
        let target = match target {
            Some(_) if byte < kept && !video => Some(self.cued_from.saturating_sub(CAPTION_REACH)),
            target => target.map(|target| self.within(target)),
        };
        let first = self.seek.parsed.first_cluster;
        self.sought = target.map(|target| Sought::new(target, self.seek.grown.back(), first));
        let cued = !self.seek.grows() && !ctx.still() && kept == aimed.min(i64::MAX as u64);
        let key = self.video_from.unwrap_or(0);
        self.led = match from.at.nanos() {
            Some(time) if cued && self.mid_segment(byte) => {
                Some(Led { byte, time, key: key.max(time) })
            }
            _ => None,
        };
        if byte > first && self.sets.is_none() {
            let untold = self.pad_tracks.iter().any(|pt| pt.linked && pt.untold());
            self.sets = untold.then_some(CuesRead::Want { at: first, len: SIDE_FIRST });
        }
        self.walk_at(byte);
        (self.still_done, self.still_passed) = (false, None);
        self.held_false_keys = [None; 8];
        self.up = if self.still_track(ctx).is_some() { None } else { self.up_from(ctx, byte) };
        (self.read_to, self.restart_ns) = (None, from.at.nanos().unwrap_or(0));
        (self.rap_read, self.key_backs) = (None, 0);
        self.pad_tracks.iter_mut().for_each(|pt| pt.read_to = None);
        let resync = self.mid_segment(byte);
        self.seek.grown.jump(!resync);
        let lead = self.lead(from.at);
        let pull = &mut self.pull;
        pull.plan.reset();
        (pull.win, pull.stash) = (None, None);
        if matches!(pull.past, Past::Asked { .. }) {
            pull.past = Past::Unread;
        }
        pull.walk.restart(byte, resync);
        pull.walk.lead = lead;
        if uncued && !ctx.still() {
            // what an earlier restart aimed at says nothing of this one
            for pt in &mut self.pad_tracks {
                if let (Kind::Video, Gate::Keyframe { from }) = (pt.kind, &mut pt.gate) {
                    *from = 0;
                }
            }
        }
        if let Some(video_from) = self.video_from.take() {
            // the index may have learned a keyframe since the seek was planned
            let key = self.seek.grown.before(video_from).filter(|_| uncued);
            self.hold_video(key.map_or(video_from, |key| key.1), from.at, self.cued_from);
        }
        if byte < kept {
            // read for the captions, the pictures there are not
            let at = aim.or(from.at.nanos()).unwrap_or(0);
            for pt in &mut self.pad_tracks {
                if let (Kind::Video, Gate::Keyframe { from }) = (pt.kind, &mut pt.gate) {
                    *from = at;
                }
            }
        }
    }

    /// The read of the captions a restart at `byte` leaves behind, none when the linked tracks
    /// are read by their cues anyway or have none there. The latest [`UP_MAX`] of more.
    fn up_from(&self, ctx: &Ctx, byte: u64) -> Option<Cued> {
        let of = &self.seek.of_cues;
        if self.cued.is_some() || !of.aside_on || of.aside.is_empty() {
            return None;
        }
        let pads = &self.pad_tracks;
        let aside = |n: u64| {
            of.aside.contains(&n) && pads.iter().any(|pt| pt.linked && pt.track_number == n)
        };
        let (seek, from) = (&self.seek, self.cued_from);
        let mut refs = up_at(&seek.cues, &seek.parsed.tracks, &seek.ends, &aside, byte, from);
        let over = refs.len().saturating_sub(UP_MAX);
        if over > 0 {
            log!(ctx, Level::Warn, "captions_up_cut", from = from, left_out = over, max = UP_MAX);
            refs.drain(..over);
        }
        (!refs.is_empty()).then(|| Cued::new(refs, [&[], &[]], seek.tick, 0))
    }

    /// The lead of a seek to `at`, none without a linked video track.
    fn lead(&self, at: Timestamp) -> u32 {
        if !self.pad_tracks.iter().any(|pt| pt.linked && pt.kind == Kind::Video) {
            return 0;
        }
        if self.key_bytes > 0 {
            return self
                .key_bytes
                .saturating_add(self.key_bytes / 4)
                .saturating_add(LEAD_SLACK)
                .min(LEAD_MAX);
        }
        let bits = self
            .rated
            .as_ref()
            .and_then(|i| rate::of_index(i, at))
            .map_or(0, |b| b.bits_per_second);
        let bytes = u128::from(bits) * u128::from(LEAD_NS) / 8_000_000_000;
        (bytes.min(u128::from(LEAD_MAX)) as u32).max(LEAD_MIN)
    }

    fn pull(&mut self, ctx: &mut Ctx, inputs: &mut Inputs<'_>) -> Result<Flow, Error> {
        while let Some((tag, buf)) = ctx.next_served(Self::IN, inputs) {
            if matches!(self.seek.read, CuesRead::Asked { tag: t, .. } if t == tag) {
                self.cues_in(ctx, buf.memory.data());
                continue;
            }
            if self.side_in(ctx, tag, buf.memory.data())
                || self.sets_in(ctx, tag, buf.memory.data())
            {
                continue;
            }
            let cued = [self.up.as_mut(), self.cued.as_mut()];
            if let Some(c) = cued.into_iter().flatten().find(|c| c.owns(tag)) {
                c.served(tag, buf.memory);
                continue;
            }
            if self.pull.past == (Past::Asked { tag }) {
                self.pull.past = Past::Read;
                if buf.memory.is_empty() {
                    self.cut_short(ctx);
                }
                continue;
            }
            if self.pull.plan.probe.take_if(|probe| *probe == tag).is_some() {
                self.pull.walk.probed(buf.memory.data(), &self.seek.parsed.tracks);
                continue;
            }
            let Some(mem) = self.pull.plan.link_in(tag, buf.memory) else {
                continue;
            };
            if let Some((len, base)) = self.pull.plan.window_in(tag) {
                let eof = mem.len() < len as usize;
                self.pull.win = Some(Window { base, mem, eof });
                continue;
            }
            if let (Err((offset, want, got)), false) =
                (self.pull.plan.served(tag, mem), self.pull.plan.warned)
            {
                self.pull.plan.warned = true;
                let element = ctx.element();
                let short = profluens_core::pull::RangeError::Short { offset, want, got };
                ctx.post(BusMessage::Warning {
                    element,
                    error: Error::element_failed(element, short),
                });
            }
        }
        if self.hold == Hold::Holding {
            self.ask_cues(ctx);
            return Ok(Flow::Ok);
        }
        if self.still_done {
            self.ask_cues(ctx);
            self.ask_side(ctx);
            if !self.drain(ctx) {
                if !self.exact_out && (self.unpark(ctx) || self.make_room(ctx)) {
                    let _ = self.drain(ctx);
                }
                if !self.pending.is_empty() || self.exact_out {
                    ctx.hold_end();
                }
            }
            return Ok(Flow::Ok);
        }
        self.ask_cues(ctx);
        self.ask_side(ctx);
        if self.ask_sets(ctx) {
            return Ok(Flow::Ok);
        }
        self.ask_up(ctx);
        match self.read_mode(ctx) {
            Read::Wait => return Ok(Flow::Ok),
            Read::Below => {
                self.pull.dry = false;
                self.walk_steps(ctx)?;
                if self.below.reading() {
                    return Ok(Flow::Ok);
                }
                self.read_mode(ctx);
                return Ok(self.pull_cued(ctx));
            }
            Read::Cued => {
                let flow = self.pull_cued(ctx);
                if self.cued.is_some() {
                    return Ok(flow);
                }
            }
            Read::Walk => {}
        }
        let mut left = usize::MAX;
        loop {
            if !self.drain(ctx) {
                // a pass an exact buffer ended puts out no more
                if !self.exact_out && (self.unpark(ctx) || self.make_room(ctx)) {
                    continue;
                }
                self.reserve_when_held(ctx);
                ctx.hold_end();
                return Ok(Flow::Ok);
            }
            if self.still_done || self.pull.plan.items.len() >= left {
                break;
            }
            self.settle_up(ctx);
            // a walk waiting on room only its ready frames free has no read out to run it again
            let walked = self.walk_on(ctx)?;
            // ahead of the drain, which may wait for room as long as playback is paused. A seek
            // waits for Cues still read, not for the keys
            let grown = self.seek.due && self.seek.cues.is_empty();
            if grown && self.seek.read == CuesRead::Done {
                self.publish(ctx);
            }
            if !walked || !self.pull.plan.ready() {
                break;
            }
            left = self.pull.plan.items.len();
        }
        if self.pull.stash.is_some() || self.pull.plan.asked_all {
            self.reserve_when_held(ctx);
        }
        if !self.posted_duration
            && let Some(ns) = self.pull.walk.duration_ns
        {
            self.posted_duration = true;
            ctx.set_duration(ns);
        }
        Ok(Flow::Ok)
    }

    /// Captions alone are read by their Cues when those place every block and the muxer is known
    /// to cue each. Anything else is walked.
    // Cold path, once a run and per link change.
    #[allow(clippy::disallowed_methods)]
    fn read_mode(&mut self, ctx: &Ctx) -> Read {
        if self.cued.is_some() {
            return Read::Cued;
        }
        if self.cued_off {
            return Read::Walk;
        }
        if self.below.reading() {
            return Read::Below;
        }
        let linked: Vec<&PadTrack> = self.pad_tracks.iter().filter(|pt| pt.linked).collect();
        if linked.is_empty() || linked.iter().any(|pt| pt.kind != Kind::Other) {
            self.cued_off = true;
            return Read::Walk;
        }
        if self.seek.read != CuesRead::Done {
            return Read::Wait;
        }
        let numbers: Vec<u64> = linked.iter().map(|pt| pt.track_number).collect();
        let every =
            self.seek.whole && self.seek.parsed.cues_captions && linked.iter().all(|pt| pt.caption);
        let below = self.below.found();
        let refs = if every { Cued::refs(&self.seek.cues, &numbers, below) } else { None };
        match refs.filter(|refs| !refs.is_empty()) {
            Some(_) if matches!(self.below, Below::Unread) && self.cued_from < CAPTION_REACH => {
                self.below = Below::Reading { found: Vec::new(), seen: false };
                self.pull.walk.restart(self.seek.parsed.first_cluster, false);
                self.pull.walk.window = BLOCK_FIRST;
                Read::Below
            }
            Some(refs) => {
                log!(ctx, Level::Debug, "cued", blocks = refs.len() as u64, from = self.cued_from);
                self.up = None;
                let of = |is: fn(&Track) -> bool| -> Vec<u64> {
                    let tracks = self.seek.parsed.tracks.iter().filter(|t| is(t));
                    tracks.map(|t| t.track_number).filter(|n| numbers.contains(n)).collect()
                };
                let shown = [&of(overlaps)[..], &of(builds_on)];
                let cued = Cued::new(refs, shown, self.seek.tick, self.cued_from);
                self.cued = Some(cued.past(std::mem::take(&mut self.had)));
                Read::Cued
            }
            None => {
                self.cued_off = true;
                Read::Walk
            }
        }
    }

    fn pull_cued(&mut self, ctx: &mut Ctx) -> Flow {
        self.ask_cued(ctx);
        if !self.drain(ctx) {
            ctx.hold_end();
            return Flow::Ok;
        }
        self.ask_cued(ctx);
        let Some(c) = self.cued.as_mut() else {
            return Flow::Ok;
        };
        if c.untrusted() {
            log!(&*ctx, Level::Warn, "cued_untrusted", from = self.walk_from);
            (self.cued, self.cued_off) = (None, true);
            self.pull.plan.reset();
            (self.pull.win, self.pull.stash) = (None, None);
            self.pull.walk.restart(self.walk_from, self.mid_segment(self.walk_from));
            return Flow::Ok;
        }
        if c.dropped > 0 {
            log!(&*ctx, Level::Warn, "cued_dropped", blocks = u64::from(c.dropped));
            c.dropped = 0;
        }
        let ended = c.done() && !self.pull.plan.asked_all;
        // the Cues of the first file name nothing of one joined behind it
        let len = self.seek.source_len.unwrap_or(u64::MAX);
        let last = c.last_cluster();
        // the end of a Segment of unknown size is behind its Cues, as a rule its last element
        let parsed = &self.seek.parsed;
        let end = parsed.segment_end.or(parsed.cued_at).or(parsed.cues_pos());
        if let Some(end) = end.filter(|&end| ended && last < end && end < len) {
            (self.cued, self.cued_off, self.cued_over) = (None, true, true);
            (self.led, self.sought) = (None, None);
            self.pull.plan.reset();
            (self.pull.win, self.pull.stash) = (None, None);
            self.pull.walk.restart_behind(end);
            self.pull.walk.window = BLOCK_FIRST;
            return Flow::Ok;
        }
        if ended {
            self.pull.plan.asked_all = true;
            ctx.end_asks(Self::IN);
        }
        if !self.posted_duration
            && let Some(ns) = self.seek.duration.nanos()
        {
            self.posted_duration = true;
            ctx.set_duration(ns);
        }
        Flow::Ok
    }

    fn ask_cued(&mut self, ctx: &mut Ctx) {
        if let Some(cued) = self.cued.as_mut() {
            Self::ask_by(cued, &mut self.pull, ctx, self.exact_max);
        }
    }

    /// Asks what `cued` wants while the source and the pool allow. False when the pool had no
    /// buffer for a block.
    fn ask_by(cued: &mut Cued, pull: &mut Pulled, ctx: &mut Ctx, exact_max: usize) -> bool {
        let most = (pull.caps.1 / 2).max(1) as usize;
        while ctx.asks_left(Self::IN) > 0 && cued.held() < most {
            let Some((offset, len)) = cued.want() else { break };
            // a caption past the pool's sized budget is read into a buffer of its own, one past
            // what that holds is dropped
            let buf = match ctx.try_alloc_sized(len as usize) {
                Ok(Some(buf)) => buf,
                Ok(None) => {
                    cued.unasked();
                    return false;
                }
                Err(_) => match exact_for(ctx, len as usize, exact_max) {
                    Some(buf) => buf,
                    None => {
                        cued.refused();
                        continue;
                    }
                },
            };
            let tag = pull.plan.next_tag;
            if ctx.ask(Self::IN, Ask { offset, len, tag, buf }).is_err() {
                cued.unasked();
                break;
            }
            pull.plan.next_tag += 1;
            cued.asked(tag);
        }
        true
    }

    /// The walk's frames wait behind the captions up, and its windows are given back only by
    /// those frames going out. So a pool the walk filled before a block was asked would never
    /// have a buffer for it, and the captions are let go.
    fn ask_up(&mut self, ctx: &mut Ctx) {
        let Some(cued) = self.up.as_mut() else { return };
        if !Self::ask_by(cued, &mut self.pull, ctx, self.exact_max)
            && cued.held() == 0
            && self.pull.plan.held > 0
        {
            log!(&*ctx, Level::Warn, "captions_up_starved", from = self.cued_from);
            self.up = None;
        }
    }

    /// Ends the read of the captions up once every block is out. One placed wrong before any
    /// read says the Cues are untrusted, the index then restarts behind the captions again.
    fn settle_up(&mut self, ctx: &mut Ctx) {
        let Some(c) = self.up.take_if(|c| c.done()) else { return };
        if c.dropped > 0 {
            log!(&*ctx, Level::Warn, "cued_dropped", blocks = u64::from(c.dropped));
        }
        if c.untrusted() {
            log!(&*ctx, Level::Warn, "cued_untrusted", from = self.walk_from);
            self.up_off = true;
            self.publish(ctx);
        }
    }

    /// The link of track `idx` changes, the others go on where they are.
    fn leave_cued(&mut self, idx: usize) {
        self.cued_off = self.cued_over;
        let changed = self.pad_tracks[idx].track_number;
        self.had.retain(|had| had.0 != changed);
        if self.below.reading() {
            self.below.leave();
            self.pull.plan.reset();
            (self.pull.win, self.pull.stash) = (None, None);
            self.pull.walk.restart(self.walk_from, self.mid_segment(self.walk_from));
        }
        let Some(c) = self.cued.take() else { return };
        let stay = self.pad_tracks.iter().filter(|pt| pt.linked && pt.track_number != changed);
        self.had = c.got_to(stay.map(|pt| pt.track_number));
        if let Some((byte, at)) = c.resume_byte().zip(c.resume_time()) {
            self.cued_from = at;
            self.pull.plan.reset();
            (self.pull.win, self.pull.stash) = (None, None);
            self.pull.walk.restart(byte, false);
        }
    }

    /// Walks past a block or the end looking for the captions below zero, None for another step.
    /// False once they are known, the cued read then starts.
    fn below_past(&mut self, step: Step) -> Option<bool> {
        let walk = &mut self.pull.walk;
        let (track, time_ns, early, to) = match step {
            Step::Frame { track, pts_ns, early, to, .. } => (track, pts_ns, early, to),
            Step::Block { from, to, next, .. } => {
                let win = self.pull.win.as_ref()?;
                let body = win.mem.data().get((from - win.base) as usize..(to - win.base) as usize);
                let Some((track, rel, _, _)) = body.and_then(|body| parse_block_header(body).ok())
                else {
                    walk.pos = next;
                    return Some(true);
                };
                let (time_ns, before) = block_pts_ns(walk.cluster_base_tick, rel, walk.scale);
                (track, time_ns, before > 0, next)
            }
            Step::End => {
                self.below.end();
                self.pull.plan.reset();
                self.pull.win = None;
                return Some(false);
            }
            Step::Window { .. } | Step::Skip { .. } | Step::Probe { .. } => return None,
        };
        let kind =
            |kind| self.pad_tracks.iter().any(|pt| pt.track_number == track && pt.kind == kind);
        let relative = walk.pos.saturating_sub(walk.cluster_data);
        let place = Ref { track, time_ns, cluster: walk.cluster, relative, duration_ns: None };
        let (caption, video) = (kind(Kind::Other), kind(Kind::Video));
        let on = self.below.passed(Passed { place, early, caption, video });
        if matches!(step, Step::Frame { .. }) {
            self.pull.win = None;
            self.pull.plan.leave_window();
        }
        walk.pos = to;
        if !on {
            self.below.end();
            self.pull.plan.reset();
            self.pull.win = None;
        }
        Some(on)
    }

    /// One Warning per drive names the last damage walked past, as the push path does. A run of
    /// junk is a spoilt element every few octets, a message each would flood the bus. True when
    /// the walk waits on room under the caps, see [`crate::mkv::pull::Plan::room`].
    fn walk_on(&mut self, ctx: &mut Ctx) -> Result<bool, Error> {
        self.pull.dry = false;
        let walked = self.walk_steps(ctx);
        // a window asked now would take what the stashed read waits for, go back for it and be
        // asked again, without end
        if self.still_track(ctx).is_none() && !self.pull.dry {
            Self::ask_ahead(&mut self.pull, ctx);
        }
        if let Some(cause) = self.pull.walk.damage.take() {
            damaged(ctx, self.pull.walk.damage_at, cause);
        }
        walked
    }

    /// Keeps [`crate::mkv::pull::AHEAD`] windows of the chain asked while the bytes allow, never
    /// waiting on room the walk itself needs.
    fn ask_ahead(pull: &mut Pulled, ctx: &mut Ctx) {
        // as a rule nothing follows there
        if pull.walk.behind {
            return;
        }
        let (bytes, ranges) = pull.caps;
        while let Some((offset, len)) = pull.plan.ahead(&pull.walk) {
            let room = pull.plan.ranges < ranges && pull.plan.held + u64::from(len) <= bytes;
            if !room || ctx.asks_left(Self::IN) == 0 {
                return;
            }
            let Ok(Some(buf)) = ctx.try_alloc_sized(len as usize) else {
                return;
            };
            let tag = pull.plan.next_tag;
            if ctx.ask(Self::IN, Ask { offset, len, tag, buf }).is_err() {
                return;
            }
            pull.plan.linked(&mut pull.walk, offset, len);
        }
    }

    /// Says once that the file, read to its end, ends ahead of its Segment.
    fn cut_short(&mut self, ctx: &mut Ctx) {
        let Some((stated, len)) = self.seek.cut() else { return };
        if !std::mem::replace(&mut self.pull.plan.warned, true) {
            let element = ctx.element();
            let error = demux_failed(ctx, DemuxError::CutShort { stated, len });
            ctx.post(BusMessage::Warning { element, error });
        }
    }

    fn walk_steps(&mut self, ctx: &mut Ctx) -> Result<bool, Error> {
        let (caps, most, still) = (self.pull.caps, self.pull.most, self.still_track(ctx));
        loop {
            let pull = &mut self.pull;
            let step = match pull.stash.take() {
                Some(step) => step,
                None => pull.walk.next(pull.win.as_ref(), &self.seek.parsed.tracks),
            };
            let seek = &mut self.seek;
            let grow = seek.grows();
            if std::mem::take(&mut pull.walk.skipped) {
                seek.grown.jump(false);
            }
            if let Some(byte) = pull.walk.cluster_at.take().filter(|_| grow) {
                seek.grown.cluster(byte);
            }
            if self.below.reading() {
                match self.below_past(step) {
                    Some(true) => continue,
                    Some(false) => return Ok(false),
                    None => {}
                }
            } else if matches!(step, Step::Block { .. } | Step::Frame { .. }) && self.landed(ctx) {
                continue;
            }
            let (pull, seek, reach) = (&mut self.pull, &mut self.seek, self.reach);
            let key = seek.grown.key;
            let past = |track: u64, pts: u64| {
                key == Some(track) && pts != PTS_NONE && reach.is_some_and(|reach| pts > reach)
            };
            match step {
                Step::Skip { to } => pull.walk.pos = to,
                Step::Block { from, to, next, keyframe, duration_ns, additions, discard_ns } => {
                    let (Some(win), Some((tag, _))) = (pull.win.as_ref(), pull.plan.walking) else {
                        return Ok(false);
                    };
                    let items = &mut pull.plan.items;
                    let (pads, tracks) = (&self.pad_tracks, &seek.parsed.tracks);
                    let (grown, due) = (&mut seek.grown, &mut seek.due);
                    let mut passed = false;
                    let mut put = |mut p: Planned| {
                        let stamped = p.pts_ns != PTS_NONE;
                        let grows = grow && stamped && grown.key == Some(p.track);
                        *due |=
                            grows && grown.block(p.track, p.pts_ns, walked_key(pads, tracks, &p));
                        passed |= past(p.track, p.pts_ns);
                        let still_wants = || want_frame(pads, p.track, p.keyframe, still);
                        if reach.is_some() || still.is_some() && !still_wants() {
                            return;
                        }
                        p.tag = tag;
                        items.push_back(p);
                    };
                    let decoded = pull.walk.frames(
                        win,
                        (from, to),
                        keyframe,
                        (duration_ns, discard_ns),
                        additions,
                        tracks,
                        &mut pull.lace,
                        &mut put,
                    );
                    if let Err(cause) = decoded {
                        (pull.walk.damage, pull.walk.damage_at) = (Some(cause), pull.walk.pos);
                    }
                    pull.walk.pos = next;
                    if passed {
                        self.reached(ctx);
                        continue;
                    }
                    if still.is_some() && !pull.plan.items.is_empty() {
                        return Ok(true);
                    }
                }
                Step::End if reach.is_some() => self.reached(ctx),
                Step::End if self.led.is_some() => {
                    self.misled(ctx, None);
                }
                // the frames read may still find the keyframe sought, the end finds none
                Step::End if self.sought.is_some() => {
                    if !pull.plan.items.is_empty() {
                        return Ok(true);
                    }
                    if self.sought.as_ref().is_some_and(|sought| sought.landed.is_some()) {
                        self.go_back(ctx);
                        continue;
                    }
                    // in the last Cluster, late whatever its time, by the end of the film. Past
                    // the end of a file cut short there is nothing to go by.
                    let read = pull.win.as_ref().map_or(0, |w| w.base + w.mem.len() as u64);
                    let target = self.sought.as_ref().map_or(0, |sought| sought.target);
                    let end = seek.duration.nanos().unwrap_or(u64::MAX).max(target + 1);
                    let found = match read <= self.walk_from {
                        true => self.past_the_end(ctx, target),
                        false => self.lands(ctx, u64::MAX, end),
                    };
                    if !found {
                        self.sought = None;
                    }
                }
                // a still with no keyframe from its target on shows the last one known before it,
                // the end would end the run
                Step::End
                    if self.pad_tracks.iter().any(|pt| {
                        still == Some(pt.track_number)
                            && matches!(pt.gate, Gate::Keyframe { from: 1.. })
                    }) =>
                {
                    if !pull.plan.items.is_empty() {
                        return Ok(true);
                    }
                    let (byte, at) = self.still_back();
                    log!(&*ctx, Level::Debug, "still_back", at = byte, pts = at);
                    self.step_back(byte, at);
                }
                // the chain past the end holds nothing, a block of the captions up may still
                // be to ask
                Step::End if self.up.is_some() => {
                    while pull.plan.give_back(0) {}
                    return Ok(false);
                }
                Step::End
                    if seek.cut().is_some() && !pull.plan.warned && pull.past != Past::Read =>
                {
                    while pull.plan.give_back(0) {}
                    if pull.past != Past::Unread {
                        return Ok(false);
                    }
                    let Ok(Some(buf)) = ctx.try_alloc_sized(1) else {
                        if grow_pool(ctx).is_none() {
                            pull.dry = true;
                            return Ok(false);
                        }
                        continue;
                    };
                    let (offset, tag) = (seek.source_len.unwrap_or(0), pull.plan.next_tag);
                    if ctx.ask(Self::IN, Ask { offset, len: 1, tag, buf }).is_ok() {
                        (pull.plan.next_tag, pull.past) = (tag + 1, Past::Asked { tag });
                    }
                    return Ok(false);
                }
                Step::End => {
                    while pull.plan.give_back(0) {}
                    if !pull.plan.asked_all {
                        pull.plan.asked_all = true;
                        ctx.end_asks(Self::IN);
                    }
                    return Ok(false);
                }
                Step::Window { .. } if pull.plan.window.is_some() => return Ok(false),
                Step::Probe { .. } if pull.plan.probe.is_some() => return Ok(false),
                // the walk goes on once the octets are served
                Step::Probe { offset } => {
                    let Ok(Some(buf)) = ctx.try_alloc_sized(PROBE as usize) else {
                        pull.stash = Some(step);
                        if grow_pool(ctx).is_none() {
                            pull.dry = true;
                            return Ok(false);
                        }
                        continue;
                    };
                    let tag = pull.plan.next_tag;
                    if ctx.ask(Self::IN, Ask { offset, len: PROBE, tag, buf }).is_err() {
                        pull.stash = Some(step);
                        return Ok(false);
                    }
                    (pull.plan.next_tag, pull.plan.probe) = (tag + 1, Some(tag));
                    return Ok(false);
                }
                Step::Frame { track, pts_ns, keyframe, to, .. }
                    if reach.is_some() || !want_frame(&self.pad_tracks, track, keyframe, still) =>
                {
                    // a frame no pad takes is walked past unread, its stamp still grows the index
                    pull.win = None;
                    pull.plan.leave_window();
                    seek.due |= grow && seek.grown.block(track, pts_ns, keyframe);
                    pull.walk.pos = to;
                    if past(track, pts_ns) {
                        self.reached(ctx);
                    }
                }
                Step::Frame { offset, len, track, pts_ns, early, keyframe, to } => {
                    let span = match pull.win.as_ref() {
                        Some(win) => pull.plan.span(win, to),
                        None => Span::Rest { offset, len },
                    };
                    let (at, rest) = match span {
                        Span::Wait => {
                            pull.stash = Some(step);
                            return Ok(false);
                        }
                        Span::Held => (to, 0),
                        Span::Rest { offset, len } => (offset, len),
                    };
                    // what the walked window and the chain hold of it is in memory already, a
                    // copy joined from them takes the frame's length
                    let need = if at > offset { len } else { rest };
                    let joined = pull.win.is_some();
                    let room = match need {
                        0 => Room::Ask,
                        _ => pull.plan.room(need, caps, most, if joined { to } else { offset }),
                    };
                    match room {
                        Room::Ask => {}
                        Room::Wait => {
                            pull.stash = Some(step);
                            return Ok(true);
                        }
                        // read whole on its own once the windows it was to be joined from go
                        Room::Over if joined => {
                            pull.stash = Some(step);
                            pull.win = None;
                            pull.plan.leave_window();
                            pull.plan.joined(to);
                            continue;
                        }
                        Room::Over => {}
                    }
                    if rest > 0 && ctx.asks_left(Self::IN) == 0 {
                        pull.stash = Some(step);
                        return Ok(false);
                    }
                    let max = self.exact_max;
                    // One buffer there and not both, the frame is read whole into it. Handed back
                    // to wait for both it would wake the demuxer to take it again, without end.
                    let bufs = walk_buf(ctx, at > offset, len, max).and_then(|frame| {
                        match (walk_buf(ctx, rest > 0, rest, max), frame) {
                            (Err(NoBuf::Starved), Some(whole)) => {
                                Ok((None, Some(whole), offset, len))
                            }
                            (read, frame) => Ok((frame, read?, at, rest)),
                        }
                    });
                    let (frame, read, at, rest) = match bufs {
                        Ok(bufs) => bufs,
                        Err(NoBuf::Starved) => {
                            pull.stash = Some(step);
                            if grow_pool(ctx).is_none() {
                                pull.dry = true;
                                return Ok(false);
                            }
                            continue;
                        }
                        // in the plan, so the track's next frame out is marked
                        Err(NoBuf::Refused) => {
                            pull.win = None;
                            pull.plan.leave_window();
                            let tag = pull.plan.next_tag;
                            pull.plan.next_tag += 1;
                            pull.plan.items.push_back(Planned {
                                track,
                                pts_ns,
                                early,
                                duration_ns: None,
                                keyframe,
                                tag,
                                last_of: 0,
                                state: State::Refused,
                                t35: None,
                                discard_ns: 0,
                                cluster: pull.walk.cluster,
                            });
                            pull.walk.pos = to;
                            continue;
                        }
                    };
                    let tag = pull.plan.next_tag;
                    if let Some(buf) = read
                        && ctx.ask(Self::IN, Ask { offset: at, len: rest, tag, buf }).is_err()
                    {
                        pull.stash = Some(step);
                        return Ok(false);
                    }
                    let head = frame.zip(pull.win.as_ref()).map(|(buf, win)| {
                        let mut mem = buf.memory;
                        let n =
                            pull.plan.gather(win, offset, &mut mem.as_mut_full()[..len as usize]);
                        debug_assert_eq!(n as u64, at - offset, "the held part of a frame");
                        mem.set_len(n);
                        mem
                    });
                    pull.win = None;
                    pull.plan.leave_window();
                    pull.plan.asked(len);
                    pull.plan.joined(to);
                    pull.walk.fit(len);
                    let video = |pt: &PadTrack| {
                        pt.linked && pt.track_number == track && pt.kind == Kind::Video
                    };
                    if keyframe && self.pad_tracks.iter().any(video) {
                        self.key_bytes = len.max(self.key_bytes - self.key_bytes / 8);
                    }
                    let state = match (head, rest) {
                        (Some(mem), 0) => State::Ready(mem, true),
                        (None, 0) => State::Dropped,
                        (head, want) => State::Waiting { offset: at, want, head },
                    };
                    let duration_ns = seek
                        .parsed
                        .tracks
                        .iter()
                        .find(|t| t.track_number == track)
                        .and_then(|t| t.default_duration_ns);
                    seek.due |= grow && seek.grown.block(track, pts_ns, keyframe);
                    pull.plan.items.push_back(Planned {
                        track,
                        pts_ns,
                        early,
                        duration_ns,
                        keyframe,
                        tag,
                        last_of: len,
                        state,
                        t35: None,
                        discard_ns: 0,
                        cluster: pull.walk.cluster,
                    });
                    pull.walk.pos = to;
                    if still.is_some() {
                        return Ok(pull.plan.ready());
                    }
                }
                Step::Window { offset, len, whole } => {
                    let need = pull.plan.need(&pull.walk, offset, len, whole);
                    let (offset, len) = match need {
                        Need::Front => match pull.plan.enter_front() {
                            Some(win) => {
                                pull.win = Some(win);
                                if still.is_none() && !self.below.reading() {
                                    Self::ask_ahead(pull, ctx);
                                }
                                continue;
                            }
                            None => return Ok(false),
                        },
                        Need::Alone { offset, len } | Need::Link { offset, len } => (offset, len),
                    };
                    pull.win = None;
                    pull.plan.leave_window();
                    // what the chain holds of an element read whole serves nothing after it
                    let from = match whole {
                        Some(to) => {
                            pull.plan.joined(to);
                            offset
                        }
                        None => offset + u64::from(len),
                    };
                    let room = pull.plan.room(len, caps, most, from);
                    let buf = match (room != Room::Wait).then(|| ctx.try_alloc_sized(len as usize))
                    {
                        Some(Ok(Some(buf))) => buf,
                        None => {
                            pull.stash = Some(step);
                            return Ok(true);
                        }
                        Some(Ok(None)) => {
                            pull.stash = Some(step);
                            if grow_pool(ctx).is_none() {
                                pull.dry = true;
                                return Ok(false);
                            }
                            continue;
                        }
                        // a laced block or a BlockGroup past the pool's sized budget is read whole
                        // into a buffer of its own
                        Some(Err(e)) => match whole {
                            Some(to) => match exact_for(ctx, len as usize, self.exact_max) {
                                Some(buf) => buf,
                                None => {
                                    pull.walk.pos = to;
                                    continue;
                                }
                            },
                            None => {
                                refused(ctx, e);
                                return Ok(false);
                            }
                        },
                    };
                    let tag = pull.plan.next_tag;
                    if ctx.ask(Self::IN, Ask { offset, len, tag, buf }).is_err() {
                        pull.stash = Some(step);
                        return Ok(false);
                    }
                    if let Need::Link { .. } = need {
                        pull.plan.linked(&mut pull.walk, offset, len);
                        continue;
                    }
                    pull.plan.asked(len);
                    pull.plan.window = Some((tag, len, offset));
                    return Ok(false);
                }
            }
        }
    }
}

#[cfg(feature = "mkv_demux")]
fn want_frame(pads: &[PadTrack], track: u64, keyframe: bool, still: Option<u64>) -> bool {
    pads.iter().any(|pt| {
        pt.linked
            && pt.track_number == track
            && still.is_none_or(|of| of == track && (keyframe || pt.keyed_by.is_some()))
    })
}

/// A pool buffer of `len` for the walk when `want`, one past the pool's sized budget an exact
/// buffer of at most `exact_max`.
#[cfg(feature = "mkv_demux")]
fn walk_buf(
    ctx: &mut Ctx,
    want: bool,
    len: u32,
    exact_max: usize,
) -> Result<Option<Buffer>, NoBuf> {
    if !want {
        return Ok(None);
    }
    match ctx.try_alloc_sized(len as usize) {
        Ok(Some(buf)) => Ok(Some(buf)),
        Ok(None) => Err(NoBuf::Starved),
        Err(_) => exact_for(ctx, len as usize, exact_max).map(Some).ok_or(NoBuf::Refused),
    }
}

#[cfg(feature = "mkv_demux")]
fn refused(ctx: &mut Ctx, e: profluens_core::memory::TooLarge) {
    let element = ctx.element();
    ctx.post(BusMessage::Warning { element, error: Error::element_failed(element, e) });
}

#[cfg(feature = "mkv_demux")]
fn asked_again(read: &mut CuesRead) {
    if let CuesRead::Asked { at, len, .. } = *read {
        *read = CuesRead::Want { at, len };
    }
}

#[cfg(feature = "mkv_mux")]
fn mux_failed(ctx: &Ctx, e: MuxError) -> Error {
    Error::element_failed(ctx.element(), MkvError::Mux(e))
}

/// Moves a head absorbed under an earlier announcement into the setup built from the next.
#[cfg(feature = "mkv_mux")]
fn carry(setup: &mut Setup, carried: Setup) {
    match (setup, carried) {
        (Setup::FlacHead { head, scanned }, Setup::FlacHead { head: h, scanned: s }) => {
            (*head, *scanned) = (h, s);
        }
        (Setup::Built { video, sets }, Setup::Built { video: was, sets: had })
            if video.framing == was.framing =>
        {
            *sets = had;
        }
        _ => {}
    }
}

#[cfg(feature = "mkv_mux")]
fn changed(ctx: &Ctx, change: crate::mkv::error::HeaderChange) -> Error {
    mux_failed(ctx, MuxError::FormatChangeAfterHeader { track: TRACK, change })
}

#[cfg(feature = "mkv_demux")]
fn demux_failed(ctx: &Ctx, e: DemuxError) -> Error {
    Error::element_failed(ctx.element(), MkvError::Demux(e))
}

#[cfg(feature = "mkv_demux")]
fn damaged(ctx: &mut Ctx, at: u64, cause: crate::mkv::ebml::ReadError) {
    let element = ctx.element();
    let error = demux_failed(ctx, DemuxError::Damaged { at, cause });
    ctx.post(BusMessage::Warning { element, error });
}

#[cfg(feature = "mkv_demux")]
fn log_track(ctx: &Ctx, track: &Track, family: &'static str, kind: Kind) {
    let number = track.track_number;
    match kind {
        _ if family == "bytes" => log!(ctx, Level::Warn, "track_unknown", track = number),
        Kind::Video => {
            let (w, h) = (track.pixel_width, track.pixel_height);
            log!(ctx, Level::Info, "track", track = number, family = family, width = w, height = h)
        }
        Kind::Audio => {
            let (r, c) = (track.sampling_frequency as u64, track.channels);
            log!(ctx, Level::Info, "track", track = number, family = family, rate = r, channels = c)
        }
        Kind::Other => log!(ctx, Level::Info, "track", track = number, family = family),
    }
}

/// Whether linked picture or sound track `pt` is read past, the stream at `at`, by its cue tail
/// when it has one. A track with nothing read since the restart at `from` stands there.
#[cfg(feature = "mkv_demux")]
fn over_now(pt: &PadTrack, at: u64, from: u64, tails: &[Tail]) -> bool {
    if !pt.linked || pt.over || pt.kind == Kind::Other {
        return false;
    }
    let last = pt.read_to.unwrap_or(from);
    let margin = match tails.iter().find(|t| t.0 == pt.track_number) {
        Some(&(_, cue, _)) if cue > last => return false,
        Some(&(_, _, gap)) => OVER_NS.max(gap.saturating_mul(2)),
        None => OVER_UNCUED_NS,
    };
    at > last.saturating_add(margin)
}

/// Each cued track's last cue and widest gap between cues.
#[cfg(feature = "mkv_demux")]
fn tails(cues: &Cues) -> Vec<Tail> {
    let tail = |v: crate::mkv::cues::TrackView<'_>| {
        let times = v.times();
        let gap = times.windows(2).map(|w| w[1] - w[0]).max().unwrap_or(0);
        (v.track(), times.last().copied().unwrap_or(0), gap)
    };
    cues.tracks().map(tail).collect()
}

/// A walked block's keyframe flag by its picture where its bytes are read and stored plain.
#[cfg(feature = "mkv_demux")]
fn walked_key(pads: &[PadTrack], tracks: &[Track], p: &Planned) -> bool {
    let State::Ready(view, _) = &p.state else { return p.keyframe };
    let by = pads.iter().find(|pt| pt.track_number == p.track).and_then(|pt| pt.keyed_by);
    let coded = tracks.iter().any(|t| t.track_number == p.track && t.coding.transforms());
    by.filter(|_| !coded).and_then(|by| by.is_key(view.data())).unwrap_or(p.keyframe)
}

#[cfg(feature = "mkv_demux")]
fn keyed_by(track: &Track, reframer: Reframer, unstated: Option<Unstated>) -> Option<KeyedBy> {
    let syntax = match track.codec_id.as_str() {
        "V_MPEG4/ISO/AVC" => NalSyntax::Avc,
        "V_MPEGH/ISO/HEVC" => NalSyntax::Hevc,
        "V_VP8" => return Some(KeyedBy::Vp8),
        _ => return None,
    };
    // units are read as the reframer reads them
    let size = match reframer {
        // the sets of its CodecPrivate are Annex B, so are its blocks
        Reframer::Passthrough => 0,
        _ => length_size(syntax, &track.codec_private),
    };
    Some(KeyedBy::Nal(syntax, unstated.map_or(size, |told| told.length_size as u8)))
}

#[cfg(feature = "mkv_demux")]
fn sample_name(bit_depth: u32) -> &'static str {
    match bit_depth {
        8 => "s8",
        24 => "s24",
        32 => "s32",
        _ => "s16",
    }
}

#[cfg(feature = "mkv_demux")]
impl Element for MkvDemux {
    fn desc(&self) -> &'static ElementDesc {
        &DEMUX_DESC
    }

    // Cold path, track discovery at preroll.
    #[allow(clippy::disallowed_methods)]
    fn preroll(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        // the head is parsed here only when the demuxer was not given it parsed, and dropped
        let head = self.head.take();
        if let Some(head) = &head {
            let parsed = Parsed::of(head).map_err(|e| demux_failed(ctx, e))?;
            self.seek.parsed = std::sync::Arc::new(parsed);
        } else if self.seek.parsed.tracks.is_empty() {
            return Err(demux_failed(ctx, DemuxError::TracksIncomplete));
        }
        let parsed = std::sync::Arc::clone(&self.seek.parsed);
        for track in &parsed.tracks {
            let family = codec::track_family(track);
            if let Some(why) = track.coding.refused {
                let (element, codec) = (ctx.element(), track.codec_id.as_str().into());
                let error = demux_failed(
                    ctx,
                    DemuxError::TrackRefused { track: track.track_number, codec, why },
                );
                ctx.post(BusMessage::Warning { element, error });
            }
            let (codec_head, reframer, unstated) = Self::head_and_reframer(track);
            let nal = matches!(track.codec_id.as_str(), "V_MPEG4/ISO/AVC" | "V_MPEGH/ISO/HEVC");
            if nal && track.coding.refused.is_none() && codec_head.is_empty() {
                // A broken record leaves the decoder to find parameter sets in band.
                let number = track.track_number;
                log!(&*ctx, Level::Warn, "codec_private_bad", track = number, family = family);
            }
            let step = track.default_duration_ns.unwrap_or(0);
            let reorder = Order::of(family).filter(|_| track.decode_timed).map(|order| {
                let retime = Retime::new(order, step, &codec_head);
                Box::new(Reorder::new(retime, BufferFlags::DELTA))
            });
            // A record that does not parse leaves no head to lead the stored units, and pictures
            // are ordered by their Annex B ones.
            let can_store = reorder.is_none()
                && !codec_head.is_empty()
                && matches!(reframer, Reframer::Nal { .. });
            let name = format!("src_track{}", track.track_number);
            let kind = match family {
                f if codec::is_video_family(f) => Kind::Video,
                f if codec::is_audio_family(f) => Kind::Audio,
                _ => Kind::Other,
            };
            let stream = ctx.add_stream(Stream {
                kind: match kind {
                    Kind::Video => StreamKind::Video,
                    Kind::Audio => StreamKind::Audio,
                    Kind::Other if family.starts_with("subtitle/") => StreamKind::Text,
                    Kind::Other => StreamKind::Other,
                },
                codec: family,
                language: track.language.as_str().into(),
                title: track.name.as_str().into(),
                default: track.flag_default,
                forced: track.flag_forced,
                disposition: track.disposition,
                channels: track.channels.min(u32::from(u16::MAX)) as u16,
                duration: parsed.duration_ns.map_or(Timestamp::NONE, Timestamp),
                sparse: matches!(kind, Kind::Other),
                name: name.into(),
                offers: codec::track_offers(track),
            });
            log_track(ctx, track, family, kind);
            self.pad_tracks.push(PadTrack {
                track_number: track.track_number,
                stream,
                pad: SrcPad(u32::MAX),
                linked: false,
                last: None,
                last_cluster: 0,
                walked: None,
                gap: None,
                family,
                codec_head,
                reframer,
                can_store,
                stored: false,
                track: track.clone(),
                started: false,
                kind,
                lasts: Lasts::of(family, &track.codec_private, track.sampling_frequency),
                pcm: matches!(family, "audio/raw" | "pcm"),
                unstated,
                webvtt: track.codec_id == "S_TEXT/WEBVTT",
                pre_roll_ns: codec::lead_of(track).pre_roll,
                keyed_by: keyed_by(track, reframer, unstated),
                read_to: None,
                over: false,
                gate: Gate::Open,
                held: Vec::new(),
                caption: is_caption(track),
                cue: None,
                pgs: track.codec_id == "S_HDMV/PGS",
                open: false,
                endless: false,
                discont: false,
                reorder,
            });
        }
        self.index_head(ctx);
        self.side_head(head.as_deref().unwrap_or_default());
        let cues = !self.seek.cues.is_empty() || self.seek.read != CuesRead::Done;
        if !cues {
            log!(&*ctx, Level::Warn, "cues_absent", at = self.seek.segment_data_start);
        }
        log!(
            &*ctx,
            Level::Info,
            "opened",
            tracks = self.pad_tracks.len(),
            duration = self.seek.duration,
            scale = self.seek.tick,
            cues = cues,
        );
        self.publish(ctx);
        self.seek.awaits_key = !cues && !self.seek.duration.is_some();
        if self.seek.awaits_key || matches!(self.seek.read, CuesRead::Want { .. }) {
            ctx.will_index();
        }
        Ok(())
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        self.reader = MatroskaReader::new();
        // A seek landing before the header was pushed still knows the tracks and scale.
        let duration = self.seek.duration.nanos();
        let parsed = &self.seek.parsed;
        self.reader.seed(&parsed.tracks, self.seek.tick, duration);
        self.reader.pass_head(parsed.first_cluster, parsed.segment_end);
        if let Some((at, cause)) = parsed.damage.clone() {
            damaged(ctx, at, cause);
        }
        if let CuesRead::Asked { at, len, .. } = self.seek.read {
            self.seek.read = CuesRead::Want { at, len };
        }
        self.side.read.iter_mut().for_each(asked_again);
        self.sets.iter_mut().for_each(asked_again);
        for pt in &mut self.pad_tracks {
            (pt.started, pt.gate, pt.last, pt.read_to, pt.over) =
                (false, Gate::Open, None, None, false);
            pt.discont = false;
            pt.held.clear();
            let pad = ctx.stream_pad(pt.stream);
            (pt.pad, pt.linked) =
                (pad.unwrap_or(SrcPad(u32::MAX)), pad.is_some_and(|pad| ctx.pad_linked(pad)));
        }
        self.follow_linked(true);
        self.reader.mark(self.seek.grown.key.filter(|_| self.seek.cues.is_empty()));
        self.scratch.clear();
        self.reframe_buf.clear();
        self.pending.clear();
        self.video_from = None;
        self.front.clear();
        ctx.want_ranges(Self::IN);
        let stats = ctx.pool_stats();
        let most = |n: u64| n - n / 4;
        let bytes = most(stats.bytes_budget).min(profluens_core::memory::IO_DEPTH_BYTES);
        self.pull.caps = (bytes.max(1), most(stats.max_slots).max(1) as u32);
        self.pull.most = (most(stats.bytes_budget).max(1), self.pull.caps.1);
        self.pull.pool = (stats.bytes_budget, stats.max_slots);
        self.pull.walk.set_cap((stats.bytes_budget / 4).clamp(256, u32::MAX as u64) as u32);
        (self.cued, self.cued_off, self.cued_from, self.walk_from) = (None, false, 0, 0);
        self.cued_over = false;
        self.had.clear();
        self.below.leave();
        self.up = None;
        (self.read_to, self.restart_ns, self.false_key, self.reach) = (None, 0, None, None);
        (self.rap_read, self.key_backs) = (None, 0);
        self.lost = 0;
        self.still_done = false;
        self.held_false_keys = [None; 8];
        if !self.seek.cues.is_empty() {
            self.publish(ctx);
        }
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let flow = self.demux(ctx, &mut inputs);
        // with no read out it may never come, at the end, behind an error or a sink that waits
        if self.seek.awaits_key && !ctx.asks_out() {
            self.publish(ctx);
        }
        flow
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        self.on_event(ctx, event)
    }

    fn stop(&mut self, ctx: &mut Ctx) {
        self.on_stop(ctx);
    }
}

#[cfg(feature = "mkv_demux")]
impl MkvDemux {
    fn demux(&mut self, ctx: &mut Ctx, inputs: &mut Inputs<'_>) -> Result<Flow, Error> {
        if let Some(from) = ctx.pull_reset(Self::IN) {
            // a seek to the start restarts at the same place, only the start itself is held
            let start = from.to_byte == 0 && from.at == Timestamp::ZERO;
            self.hold = match self.hold {
                Hold::Armed if start && !self.seek.awaits_key => Hold::Holding,
                _ => Hold::Off,
            };
            self.cued_from =
                ctx.presentation_point().or(Some(from.at)).and_then(|t| t.nanos()).unwrap_or(0);
            let (at, scan) = (from.to_byte, self.mid_segment(from.to_byte));
            log!(
                &*ctx,
                Level::Debug,
                "pull_restart",
                target = from.at,
                at = at,
                scan = scan,
                held = self.hold == Hold::Holding
            );
            let known = self.input == Input::Pulled;
            let from = if known { from } else { self.now_pulled(ctx, from) };
            // once a restart, the walk that starts at the key it found reaches for none
            self.reach = self.reaches(ctx);
            self.restart_pull(ctx, from);
        }
        if ctx.pulls(Self::IN) {
            return self.pull(ctx, inputs);
        }
        let before = std::mem::replace(&mut self.input, Input::Pushed);
        if std::mem::take(&mut self.seek.unkeyed) || before == Input::Pulled {
            self.publish(ctx);
        }
        if let CuesRead::Want { .. } = self.seek.read {
            self.seek.read = CuesRead::Done;
            self.publish(ctx);
        }
        self.settle_side();
        // Consume input only while emission keeps up, so the scheduler's gates absorb a fast
        // source.
        if !self.drain(ctx) {
            ctx.hold_end();
            return Ok(Flow::Ok);
        }
        if self.still_done {
            return Ok(Flow::Ok);
        }
        while let Some(buf) = inputs.pop() {
            self.taken += buf.memory.len() as u64;
            if let Some(from) = self.video_from.take() {
                self.hold_video(from, buf.pts, Self::point(ctx));
                if let Some(held) = self.held_video_from.take() {
                    log!(&*ctx, Level::Debug, "hold_video", from = held, read_from = buf.pts);
                }
            }
            if let Err(e) = self.reader.push(buf.memory.data()) {
                // What was read before the damage still goes out.
                self.flush_exact(ctx);
                return Err(demux_failed(ctx, DemuxError::Parse(e)));
            }
            self.grow_pushed();
            if self.seek.due {
                self.publish(ctx);
            }
            // Posted on the bus since decoders do not declare `duration`, so fixation drops it.
            if !self.posted_duration
                && let Some(ns) = self.reader.duration_ns()
            {
                self.posted_duration = true;
                ctx.set_duration(ns);
            }
            if !self.drain(ctx) {
                ctx.hold_end();
                return Ok(Flow::Ok);
            }
            if self.still_done {
                return Ok(Flow::Ok);
            }
        }
        Ok(Flow::Ok)
    }

    /// The run turned out to be pulled. A seek sent before was planned on a pushed run's index,
    /// it starts where this run's puts the same key.
    // Cold path, once a run.
    fn now_pulled(&mut self, ctx: &Ctx, from: SeekTarget) -> SeekTarget {
        self.input = Input::Pulled;
        if self.seek.cues.is_empty() {
            return from;
        }
        let point = Timestamp(self.cued_from);
        let start = |index: Option<&Index>| {
            let entry = index?.keyframe(point)?;
            Some(SeekTarget { to_byte: entry.restart, at: Timestamp(entry.restart_ns) })
        };
        let planned = start(self.rated.as_ref()).is_some_and(|planned| planned == from);
        self.follow_linked(true);
        self.publish(ctx);
        start(self.rated.as_ref()).filter(|_| planned).unwrap_or(from)
    }

    fn on_event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        match event {
            Event::Eos => {
                let read = match ctx.pulls(Self::IN) {
                    true => Ok(()),
                    false => self.reader.finish(),
                };
                self.grow_pushed();
                self.flush_exact(ctx);
                if !ctx.pulls(Self::IN) && self.reader.read_to() == self.seek.source_len {
                    self.cut_short(ctx);
                }
                self.warn_undecoded(ctx);
                self.warn_untold(ctx);
                read.map_err(|e| demux_failed(ctx, DemuxError::Parse(e)))?;
                if self.seek.cues.is_empty() && self.seek.grown.unpublished() {
                    self.publish(ctx);
                }
                let (tracks, cued) = (self.pad_tracks.len(), !self.seek.cues.is_empty());
                match self.lost {
                    0 => log!(&*ctx, Level::Info, "eos", tracks = tracks, cued = cued),
                    n => log!(&*ctx, Level::Warn, "eos", tracks = tracks, cued = cued, lost = n),
                }
            }
            // The reader keeps tracks and scale and scans on to the next Cluster, so an estimated
            // byte may land inside a block.
            Event::FlushStart => {
                let target = ctx.seek_target();
                let at = target.map_or(0, |t| t.to_byte);
                log!(&*ctx, Level::Debug, "flush", seek = target.is_some(), at = at);
                self.still_done = false;
                self.hold = Hold::Off;
                self.held_false_keys = [None; 8];
                self.teller.restart();
                self.measured.clear();
                self.drop_staged();
                self.reader.restart_at(ctx.seek_target().map(|target| target.to_byte));
                self.gate_tracks(ctx);
                if self.seek.cues.is_empty() && self.seek.grown.unpublished() {
                    self.publish(ctx);
                }
            }
            Event::SrcLinked { pad, on, restart } => {
                if !*on {
                    self.untell(ctx, *pad);
                }
                self.relink(ctx, *pad, *on, *restart);
                self.follow_linked(false);
                let warms = self.seek.lead != self.sound_lead();
                if !self.seek.cues.is_empty() || warms && !self.seek.grown.entries.is_empty() {
                    self.publish(ctx);
                }
            }
            Event::SrcJoined { pad } => self.greet(ctx, *pad),
            _ => {}
        }
        Ok(())
    }

    fn on_stop(&mut self, ctx: &mut Ctx) {
        self.flush_exact(ctx);
        self.pull.plan.reset();
        (self.pull.win, self.pull.stash) = (None, None);
        (self.cued, self.up) = (None, None);
        self.reader = MatroskaReader::new();
        self.scratch.clear();
        self.reframe_buf.clear();
        self.pending.clear();
        self.posted_duration = false;
        self.still_done = false;
        self.held_false_keys = [None; 8];
    }
}

#[cfg(feature = "mkv_demux")]
fn side_records(t35: &Bytes, out: &mut [u8]) -> usize {
    let msg = match t35 {
        Bytes::Owned(v) => &v[..],
        Bytes::View(m, _) => m.data(),
    };
    if matches!(profluens_video::t35::classify(msg), profluens_video::t35::T35Kind::Other) {
        return 0;
    }
    let mut w = profluens_video::side::Writer::new(out);
    w.push(profluens_video::side::Kind::T35, msg);
    w.len()
}

#[cfg(feature = "mkv_demux")]
fn attach_side(memory: &mut Memory, side: &[u8]) {
    if !side.is_empty() {
        let _ = memory.set_side(side);
    }
}

/// The bytes of nothing. `Vec::new` allocates nothing.
#[cfg(feature = "mkv_demux")]
#[allow(clippy::disallowed_methods)]
fn empty() -> Vec<u8> {
    Vec::new()
}

#[cfg(all(test, feature = "mkv_demux", feature = "mkv_mux"))]
// Test fixtures allocate freely.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;
    const N: u64 = PTS_NONE;

    /// The verdicts of `frames` through `gate`, and the gate after, nothing ever held.
    fn run(mut gate: Gate, kind: Kind, frames: &[(u64, bool)]) -> (Vec<Pass>, Gate) {
        let verdicts = frames.iter().map(|&f| pass(&mut gate, kind, f, (None, 0), MS)).collect();
        (verdicts, gate)
    }

    /// A rate no sound has cuts the whole block and overflows nothing.
    #[test]
    fn padding_at_any_stated_rate_cuts_no_more_than_the_block() {
        for (rate, stride, discard_ns, want) in [
            (48_000.0, 4, 1_000_000, 1920 - 192),
            (0.0, 4, 1_000_000, 1920),
            (1e39, 4, 1_000_000, 0),
            (f64::MAX, u64::MAX, u64::MAX, 0),
        ] {
            assert_eq!(unpadded((rate, stride), 1920, discard_ns), want, "{rate} Hz");
        }
    }

    #[test]
    fn annexb_pictures_before_the_parameter_sets_are_dropped_not_fatal() {
        let built = BuiltVideo {
            framing: Framing::AnnexB(NalCodec::H264),
            width: 320,
            height: 240,
            duration_ns: None,
            colour: None,
        };
        let mut sets = None;
        let idr = [0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00];
        assert!(matches!(built.absorb(&mut sets, 1, &idr), Ok(None)), "mid-GOP, dropped");
        let mut au = vec![0, 0, 0, 1, 0x67, 0x42, 0xC0, 0x1E, 0xD9];
        au.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xCB, 0x83, 0xCB, 0x20]);
        au.extend_from_slice(&idr);
        let tc = built.absorb(&mut sets, 1, &au).unwrap().expect("the sets and a picture");
        assert_eq!(tc.codec_id, "V_MPEG4/ISO/AVC");
        assert_eq!(tc.codec_private[0], 1, "an avcC record");
        let no_size = BuiltVideo { width: 0, height: 0, ..built };
        let mut sets = None;
        assert_eq!(
            no_size.absorb(&mut sets, 1, &au).unwrap_err(),
            MuxError::VideoSizeMissing,
            "PixelWidth 0 is no Matroska, H.264 needs the caps to say"
        );
    }

    /// An uncued IDR before each cued false key marks every cue. A false key that goes out as a
    /// delta finds no prior cue, so the marked run is never scanned per key.
    #[test]
    fn false_keys_in_play_scan_no_marks_and_a_walk_back_scans_once() {
        const CUES: u64 = 4096;
        let mut demux = MkvDemux::with_parsed(std::sync::Arc::new(Parsed::default()));
        let cue = |n: u64| crate::mkv::reader::Cue {
            time_ns: n * 200 * MS,
            track: 1,
            byte: n * 4096,
            duration_ns: None,
            relative: None,
        };
        let cues: Vec<crate::mkv::reader::Cue> = (0..CUES).map(cue).collect();
        demux.seek.cues = std::sync::Arc::new(Cues::of(&cues));
        for n in 0..CUES {
            demux.rap_read = Some(n * 200 * MS);
            assert_eq!(demux.false_cue(Some(1), n * 200 * MS, MS, false), Some(None));
        }
        assert_eq!(demux.seek.false_cues.visited, 0, "no scan in play");
        assert!((0..CUES as usize).all(|at| demux.seek.false_cues.is_marked(1, at)));
        let back = demux.false_cue(Some(1), CUES * 200 * MS, MS, true);
        assert_eq!(back, None, "not cued");
        demux.rap_read = None;
        let back = demux.false_cue(Some(1), (CUES - 1) * 200 * MS, MS, true);
        assert_eq!(back, Some(None), "every cue before marked");
        assert!(demux.seek.false_cues.visited <= CUES / 64, "{}", demux.seek.false_cues.visited);
    }

    #[test]
    fn a_keyframe_gate_opens_on_the_first_keyframe_at_its_point() {
        let gate = Gate::Keyframe { from: 100 * MS };
        let frames =
            [(40 * MS, true), (60 * MS, false), (N, true), (99 * MS, true), (120 * MS, false)];
        let (verdicts, gate) = run(gate, Kind::Video, &frames);
        use Pass::{Drop, Out};
        assert_eq!(verdicts, [Drop, Drop, Drop, Out, Out], "a tick of slack, then open");
        assert_eq!(gate, Gate::Open);
    }

    /// Drives `pass` the way `next_frame` does, held frames kept by stamp.
    fn line(frames: &[u64]) -> (Vec<Pass>, Vec<u64>) {
        let (mut gate, mut held, mut verdicts) =
            (Gate::Line { line: 100 * MS }, Vec::new(), Vec::new());
        for &pts in frames {
            let v =
                pass(&mut gate, Kind::Audio, (pts, true), (held.first().copied(), held.len()), MS);
            match v {
                Pass::Hold => held.push(pts),
                Pass::Replace => held = vec![pts],
                _ => {}
            }
            verdicts.push(v);
        }
        (verdicts, held)
    }

    #[test]
    fn a_line_gate_holds_the_last_lace_at_or_before_its_line() {
        use Pass::{Drop, Hold, Out, Release, Replace};
        let (verdicts, held) = line(&[N, 60 * MS, N, N, 80 * MS, 80 * MS, N, 120 * MS, N]);
        assert_eq!(verdicts, [Drop, Replace, Hold, Hold, Replace, Hold, Hold, Release, Out]);
        assert_eq!(held, [80 * MS, 80 * MS, N], "the newest lace with its unstamped frames");
    }

    #[test]
    fn a_resume_gate_drops_what_went_out_and_passes_the_rest() {
        use Pass::{Drop, Out};
        // Two frames went out stamped 200 ms, the lace head and one unstamped frame after it.
        let gate = Gate::Resume { pts: 200 * MS, left: 2, inside: false };
        let frames = [(180 * MS, true), (N, false), (200 * MS, true), (N, false), (N, false)];
        let (verdicts, after) = run(gate, Kind::Video, &frames);
        assert_eq!(verdicts, [Drop, Drop, Drop, Drop, Out]);
        assert_eq!(after, Gate::Open);
        // Pictures run out of order, a later stamp within the slack was not proof of anything.
        let frames = [(260 * MS, false), (200 * MS, true), (220 * MS, false)];
        let (verdicts, _) =
            run(Gate::Resume { pts: 200 * MS, left: 1, inside: false }, Kind::Video, &frames);
        assert_eq!(verdicts, [Drop, Drop, Out]);
    }

    #[test]
    fn a_resume_gate_passes_the_first_frame_past_everything_put_out() {
        use Pass::{Drop, Out};
        let gate = Gate::Resume { pts: 200 * MS, left: 1, inside: false };
        let late = 200 * MS + RESUME_SLACK + 1;
        let (verdicts, after) = run(gate, Kind::Video, &[(100 * MS, true), (late, false)]);
        assert_eq!(verdicts, [Drop, Out], "the crossing picture goes out, its deltas need it");
        assert_eq!(after, Gate::Open);
        let (verdicts, _) =
            run(gate, Kind::Other, &[(150 * MS, true), (N, true), (201 * MS, true)]);
        assert_eq!(verdicts, [Drop, Drop, Out], "a sparse track passes anything later");
    }
}

#[cfg(all(test, feature = "mkv_demux", feature = "mkv_mux"))]
// Test fixtures allocate freely.
#[allow(clippy::disallowed_methods)]
pub(crate) mod annexb_tests {
    use super::*;
    use profluens_core::batch::Batch;
    use profluens_core::bus::Bus;
    use profluens_core::error::Scope;
    use profluens_core::harness::{bare_ctx, set_sink_format};
    use profluens_core::memory::Pool;

    pub(crate) const SPS: [u8; 23] = [
        0x67, 0x42, 0xC0, 0x0A, 0xD9, 0x02, 0x0D, 0xB0, 0x11, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00,
        0x00, 0x03, 0x00, 0x1E, 0x0F, 0x12, 0x26, 0x48,
    ];
    pub(crate) const PPS: [u8; 5] = [0x68, 0xCB, 0x83, 0xCB, 0x20];
    pub(crate) const IDR: [u8; 5] = [0x65, 0x88, 0x84, 0x00, 0x21];
    pub(crate) const P_SLICE: [u8; 4] = [0x41, 0x9A, 0x02, 0x03];
    /// A picture told apart from `P_SLICE` in the output.
    pub(crate) const P_REFUSED: [u8; 4] = [0x41, 0x9A, 0x05, 0x07];

    /// Each NAL behind a start code of `code` bytes.
    pub(crate) fn unit(code: usize, nals: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for nal in nals {
            out.extend_from_slice(&[0, 0, 0, 1][4 - code..]);
            out.extend_from_slice(nal);
        }
        out
    }

    /// `nal` behind its length, as a block carries it.
    pub(crate) fn length_prefixed(nal: &[u8]) -> Vec<u8> {
        [&(nal.len() as u32).to_be_bytes()[..], nal].concat()
    }

    /// A buffer of `bytes` at `pts`, a delta past zero.
    pub(crate) fn buffer(ctx: &mut Ctx, bytes: &[u8], pts: u64) -> Buffer {
        let mut buf = ctx.alloc_exact(bytes.len()).unwrap();
        buf.memory.as_mut_full()[..bytes.len()].copy_from_slice(bytes);
        buf.memory.set_len(bytes.len());
        buf.pts = Timestamp::from_nanos(pts);
        if pts != 0 {
            buf.flags |= BufferFlags::DELTA;
        }
        buf
    }

    /// A ctx with `sinks` sink pads negotiated.
    pub(crate) fn ctx_of(sinks: u32) -> Ctx {
        let (tx, _bus) = Bus::channel();
        let mut ctx = bare_ctx(Pool::new(4096), tx, 1, sinks as usize);
        for pad in 0..sinks {
            set_sink_format(&mut ctx, SinkPad(pad), FixedFormat::new(FormatId(1)));
        }
        ctx
    }

    pub(crate) const H264: BuiltVideo = BuiltVideo {
        framing: Framing::AnnexB(NalCodec::H264),
        width: 320,
        height: 240,
        duration_ns: None,
        colour: None,
    };

    fn send(mux: &mut MkvMux, ctx: &mut Ctx, bytes: &[u8], pts: u64) -> Result<Flow, Error> {
        let mut batch = Batch::new(FormatId(1));
        batch.push(buffer(ctx, bytes, pts));
        mux.process(ctx, Inputs::owned(&mut batch))
    }

    /// Every byte the mux put out, in order.
    fn written(ctx: &mut Ctx) -> Vec<u8> {
        let mut out = Vec::new();
        let mut batch = ctx.take_output(MkvMux::OUT);
        while let Some(buf) = batch.pop_front() {
            out.extend_from_slice(buf.memory.data());
        }
        out
    }

    fn count(haystack: &[u8], needle: &[u8]) -> usize {
        haystack.windows(needle.len()).filter(|window| *window == needle).count()
    }

    #[test]
    fn mkvmux_fails_on_a_refused_picture_copy_and_skips_lone_sets_quietly() {
        let mut ctx = ctx_of(1);
        let mut mux = MkvMux::from_caps();
        mux.start(&mut ctx).unwrap();
        mux.setup = Setup::Built { video: H264, sets: None };
        send(&mut mux, &mut ctx, &unit(4, &[&SPS, &PPS, &IDR]), 0).unwrap();
        send(&mut mux, &mut ctx, &unit(3, &[&SPS, &PPS]), 40_000_000).unwrap();
        send(&mut mux, &mut ctx, &unit(3, &[&P_SLICE]), 40_000_000).unwrap();
        REFUSE_SAMPLE_COPY.set(true);
        let sets = send(&mut mux, &mut ctx, &unit(3, &[&SPS, &PPS]), 80_000_000);
        let refused = send(&mut mux, &mut ctx, &unit(3, &[&P_REFUSED]), 80_000_000);
        REFUSE_SAMPLE_COPY.set(false);
        assert!(sets.is_ok(), "lone sets need no copy and stay quiet");
        let refused = refused.unwrap_err();
        assert_eq!(refused.scope(), Scope::Pipeline, "the run fails");
        let cause = match &refused {
            Error::ElementFailed { source, .. } => source.downcast_ref::<MkvError>(),
            _ => None,
        };
        let want = MuxError::PictureCopyRefused { track: TRACK, len: 4 + P_REFUSED.len() };
        assert_eq!(cause, Some(&MkvError::Mux(want)));
        mux.event(&mut ctx, &Event::Eos).unwrap();
        let file = written(&mut ctx);
        assert_eq!(count(&file, &length_prefixed(&P_SLICE)), 1, "copied and written");
        assert_eq!(count(&file, &P_REFUSED), 0, "nothing written for the refused picture");
        assert_eq!(count(&file, &SPS), 2, "the CodecPrivate and the first block, lone sets none");
    }
}
