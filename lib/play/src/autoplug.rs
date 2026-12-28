//! Codec autoplugging for permanent sink tails and swappable gapless item branches.

use std::sync::Arc;

use profluens_audio::{
    AudioConvert, AudioDownmix, AudioJoin, AudioResample, EqHandle, EqParams,
    FAMILY as AUDIO_RAW_FAMILY, SampleFormat, layout::STEREO,
};
#[cfg(feature = "pipewire")]
use profluens_audio::{AudioEq, AudioGain, AudioStretch};
use profluens_core::element::Element;
use profluens_core::id::{ElementId, SinkPad, SrcPad};
use profluens_core::level::Limit;
use profluens_core::pipeline::Pipeline;
#[cfg(feature = "pipewire")]
use profluens_core::time::Rate;
use profluens_core::time::Timestamp;
use profluens_core::topology::Leave;
use profluens_core_elements::flow::{PlaybackBuffer, PlaybackBufferConfig, PlaybackBufferHandle};
use profluens_libav::{
    LibavAudioDec, LibavFlv1Dec, LibavH264Dec, LibavH265Dec, LibavMpeg2Dec, LibavMpeg4Dec,
    LibavTheoraDec, LibavVp6Dec, LibavVp6aDec, LibavVp6fDec, LibavVp7Dec, LibavVp8Dec, LibavVp9Dec,
};
use profluens_libflac::{FlacDec, OggFlacDec};
use profluens_opus::OpusDec;
#[cfg(feature = "pipewire")]
use profluens_pipewire::{OutConfig, OutShared, PipeWireSink, Renderer};
use profluens_probe::{Chroma, TrackKind};
use profluens_subparse::SubParse;
use profluens_video::FAMILY as VIDEO_RAW_FAMILY;
use profluens_video::gpuframe::{DmabufFormat, GpuFrameChannel};

use crate::cuesink::{CueBoard, CueSink};
use crate::error::PlayError;
use crate::framesink::{FrameSink, FrameSlot};
use crate::gapless::BranchStamper;

const VIDEO_BUFFER_POOL_SLOT: usize = 256 << 10;
const VIDEO_BUFFER_POOL_SLOTS: u32 = 64;
const VIDEO_BUFFER_POOL_BYTES: u64 = 32 << 20;

/// Pluggable factory for external hardware video decoders (such as `pf-n100`).
pub trait VideoDecoderFactory: Send + Sync {
    fn create_video_decoder(
        &self,
        family: &str,
        gpu_channel: Option<&Arc<GpuFrameChannel>>,
    ) -> Option<Box<dyn Element>>;

    fn supports_video(&self, family: &str) -> bool {
        let _ = family;
        false
    }
}

/// Optional bitstream metadata used to verify hardware decoder profile support before autoplug.
#[derive(Clone, Copy, Debug, Default)]
pub struct VideoProfileHint<'a> {
    pub depth: u8,
    pub chroma: Chroma,
    pub codec_head: &'a [u8],
}

#[derive(Clone, Debug, Default)]
pub enum SinkChoice {
    #[default]
    Raw,
    Dmabuf(Vec<DmabufFormat>),
}

#[derive(Clone, Debug)]
pub enum AudioTarget {
    None,
    #[cfg(feature = "pipewire")]
    PipeWire {
        stream_name: String,
        config: OutConfig,
    },
    #[cfg(feature = "pipewire")]
    Capture(OutConfig),
}

impl Default for AudioTarget {
    // Cold default config constructor.
    #[allow(clippy::disallowed_methods)]
    fn default() -> Self {
        #[cfg(feature = "pipewire")]
        {
            AudioTarget::PipeWire {
                stream_name: String::from("profluens"),
                config: OutConfig::default(),
            }
        }
        #[cfg(not(feature = "pipewire"))]
        {
            AudioTarget::None
        }
    }
}

pub struct VideoTail {
    pub entry_id: ElementId,
    pub vpp_id: Option<ElementId>,
    pub sink_id: ElementId,
    pub frame_slot: FrameSlot,
    pub gpu_channel: Option<Arc<GpuFrameChannel>>,
}

pub struct AudioTail {
    pub join_id: ElementId,
    pub stretch_id: ElementId,
    pub eq_id: ElementId,
    pub gain_id: ElementId,
    pub sink_id: ElementId,
    pub eq_handle: EqHandle,
    #[cfg(feature = "pipewire")]
    pub shared: Arc<OutShared>,
    #[cfg(feature = "pipewire")]
    pub capture_renderer: Option<Renderer>,
}

pub struct SubtitleTail {
    pub sink_id: ElementId,
    pub cue_board: CueBoard,
}

pub struct AttachedBranch {
    pub elements: Vec<ElementId>,
    pub buffer_id: Option<ElementId>,
    pub buffer_handle: Option<PlaybackBufferHandle>,
}

pub struct VideoBranchSpec<'a> {
    pub src_element: ElementId,
    pub src_pad: SrcPad,
    pub family: &'static str,
    pub profile: VideoProfileHint<'a>,
    pub tail_sink_id: ElementId,
    pub gpu_channel: Option<&'a Arc<GpuFrameChannel>>,
    pub use_hardware: bool,
    pub custom_factory: Option<&'a Arc<dyn VideoDecoderFactory>>,
    pub buffer_config: PlaybackBufferConfig,
}

pub struct AudioBranchSpec {
    pub src_element: ElementId,
    pub src_pad: SrcPad,
    pub family: &'static str,
    pub tail_join_id: ElementId,
    pub target_rate: u32,
    pub buffer_config: PlaybackBufferConfig,
}

pub struct SubtitleBranchSpec {
    pub src_element: ElementId,
    pub src_pad: SrcPad,
    pub family: &'static str,
    pub tail_sink_id: ElementId,
}

pub fn can_decode_video(
    family: &str,
    use_hardware: bool,
    custom_factory: Option<&Arc<dyn VideoDecoderFactory>>,
) -> bool {
    if family == VIDEO_RAW_FAMILY || software_video_supported(family) {
        return true;
    }
    if use_hardware {
        if let Some(factory) = custom_factory
            && factory.supports_video(family)
        {
            return true;
        }
        #[cfg(feature = "video")]
        if let Some(caps) = profluens_vaapi::probe()
            && caps.supports(family)
        {
            return true;
        }
    }
    false
}

const AUDIO_CODED_FAMILIES: &[&str] = &[
    "opus", "flac", "flac/ogg", "aac", "ac3", "eac3", "mp3", "dts", "truehd", "mlp", "vorbis",
    "alac", "speex",
];

const SUBTITLE_FAMILIES: &[&str] =
    &["subtitle/srt", "subtitle/vtt", "subtitle/ass", "subtitle/cue-ir"];

const VIDEO_SOFTWARE_FAMILIES: &[&str] = &[
    #[cfg(feature = "video")]
    "av1",
    "h264/annexb",
    "h265/annexb",
    "vp8",
    "vp9",
    "mpeg1",
    "mpeg2",
    "mpeg4/asp",
    "flv1",
    "vp6",
    "vp6f",
    "vp6a",
    "vp7",
    "theora",
];

pub fn can_decode_audio(family: &str) -> bool {
    family == AUDIO_RAW_FAMILY || AUDIO_CODED_FAMILIES.contains(&family)
}

pub fn can_decode_subtitle(family: &str) -> bool {
    SUBTITLE_FAMILIES.contains(&family)
}

pub fn can_decode(
    kind: TrackKind,
    family: &str,
    use_hardware: bool,
    custom_factory: Option<&Arc<dyn VideoDecoderFactory>>,
) -> bool {
    match kind {
        TrackKind::Video => can_decode_video(family, use_hardware, custom_factory),
        TrackKind::Audio => can_decode_audio(family),
        TrackKind::Text => can_decode_subtitle(family),
        TrackKind::Other => false,
    }
}

fn software_video_supported(family: &str) -> bool {
    VIDEO_SOFTWARE_FAMILIES.contains(&family)
}

#[cfg(feature = "video")]
fn find_annexb_nal(head: &[u8], predicate: impl Fn(&[u8]) -> bool) -> Option<&[u8]> {
    let mut cursor = 0usize;
    let len = head.len();
    while cursor + 3 < len {
        let start = if head[cursor] == 0 && head[cursor + 1] == 0 && head[cursor + 2] == 1 {
            cursor + 3
        } else if cursor + 4 <= len
            && head[cursor] == 0
            && head[cursor + 1] == 0
            && head[cursor + 2] == 0
            && head[cursor + 3] == 1
        {
            cursor + 4
        } else {
            cursor += 1;
            continue;
        };
        let mut end = start;
        while end + 3 <= len {
            let is_three = head[end] == 0 && head[end + 1] == 0 && head[end + 2] == 1;
            let is_four = end + 4 <= len
                && head[end] == 0
                && head[end + 1] == 0
                && head[end + 2] == 0
                && head[end + 3] == 1;
            if is_three || is_four {
                break;
            }
            end += 1;
        }
        let nal = &head[start..end];
        if !nal.is_empty() && predicate(nal) {
            return Some(nal);
        }
        cursor = end;
    }
    None
}

#[cfg(feature = "video")]
fn vaapi_supports_profile(
    caps: &profluens_vaapi::VaCaps,
    family: &str,
    profile: VideoProfileHint<'_>,
) -> bool {
    if matches!(profile.chroma, Chroma::C422 | Chroma::C444 | Chroma::Mono) {
        return false;
    }
    match family {
        "h264/annexb" => {
            if profile.depth > 8 {
                return false;
            }
            if let Some(sps_nal) = find_annexb_nal(profile.codec_head, |nal| (nal[0] & 0x1f) == 7)
                && let Some(sps) = profluens_codec_parsers::h264parse::parse_sps(sps_nal)
            {
                if sps.chroma_format_idc != 1
                    || sps.bit_depth_luma_minus8 > 0
                    || sps.bit_depth_chroma_minus8 > 0
                {
                    return false;
                }
                return match sps.profile_idc {
                    66 => {
                        caps.decodes_profile("H264ConstrainedBaseline")
                            || caps.decodes_profile("H264Main")
                            || caps.decodes_profile("H264High")
                    }
                    77 | 88 => caps.decodes_profile("H264Main") || caps.decodes_profile("H264High"),
                    100 => caps.decodes_profile("H264High"),
                    _ => false,
                };
            }
            caps.supports("h264/annexb")
        }
        "h265/annexb" => {
            let mut bit_depth = if profile.depth == 0 { 8 } else { profile.depth };
            if let Some(sps_nal) =
                find_annexb_nal(profile.codec_head, |nal| ((nal[0] >> 1) & 0x3f) == 33)
                && let Some(sps) = profluens_codec_parsers::h265parse::parse_sps(sps_nal)
            {
                if sps.chroma_format_idc != 1 {
                    return false;
                }
                let parsed = 8 + sps.bit_depth_luma_minus8.max(sps.bit_depth_chroma_minus8) as u8;
                bit_depth = bit_depth.max(parsed);
            }
            match bit_depth {
                0..=8 => caps.decodes_profile("HEVCMain") || caps.decodes_profile("HEVCMain10"),
                9..=10 => caps.decodes_profile("HEVCMain10"),
                11..=12 => caps.decodes_profile("HEVCMain12"),
                _ => false,
            }
        }
        "vp9" => {
            if profile.depth >= 10 {
                caps.decodes_profile("VP9Profile2")
            } else {
                caps.decodes_profile("VP9Profile0")
            }
        }
        "av1" => profile.depth <= 10 && caps.decodes_profile("AV1Profile0"),
        _ => false,
    }
}

// Cold setup path, runs once per track open.
#[allow(clippy::disallowed_methods)]
pub fn build_video_decoder(
    family: &str,
    gpu_channel: Option<&Arc<GpuFrameChannel>>,
    use_hardware: bool,
    custom_factory: Option<&Arc<dyn VideoDecoderFactory>>,
) -> Option<Box<dyn Element>> {
    build_video_decoder_with_profile(
        family,
        VideoProfileHint::default(),
        gpu_channel,
        use_hardware,
        custom_factory,
    )
}

// Cold setup path, runs once per track open.
#[allow(clippy::disallowed_methods)]
pub fn build_video_decoder_with_profile(
    family: &str,
    profile: VideoProfileHint<'_>,
    gpu_channel: Option<&Arc<GpuFrameChannel>>,
    use_hardware: bool,
    custom_factory: Option<&Arc<dyn VideoDecoderFactory>>,
) -> Option<Box<dyn Element>> {
    if use_hardware
        && let Some(factory) = custom_factory
        && let Some(decoder) = factory.create_video_decoder(family, gpu_channel)
    {
        return Some(decoder);
    }

    #[cfg(feature = "video")]
    if use_hardware
        && let Some(caps) = profluens_vaapi::probe()
        && vaapi_supports_profile(caps, family, profile)
    {
        if let Some(channel) = gpu_channel {
            if let Some(decoder) =
                profluens_vaapi::video_decoder_zerocopy_for(family, Arc::clone(channel))
            {
                return Some(decoder);
            }
        } else if let Some(decoder) = profluens_vaapi::video_decoder_for(family) {
            return Some(decoder);
        }
    }

    #[cfg(not(feature = "video"))]
    let _ = (profile, gpu_channel, use_hardware);

    build_software_video_decoder(family)
}

// Cold setup path, runs once per track open.
#[allow(clippy::disallowed_methods)]
fn build_software_video_decoder(family: &str) -> Option<Box<dyn Element>> {
    match family {
        #[cfg(feature = "video")]
        "av1" => Some(Box::new(profluens_dav1d::Av1Dec::new())),
        "h264/annexb" => Some(Box::new(LibavH264Dec::new())),
        "h265/annexb" => Some(Box::new(LibavH265Dec::new())),
        "vp8" => Some(Box::new(LibavVp8Dec::new())),
        "vp9" => Some(Box::new(LibavVp9Dec::new())),
        "mpeg1" | "mpeg2" => Some(Box::new(LibavMpeg2Dec::new())),
        "mpeg4/asp" => Some(Box::new(LibavMpeg4Dec::new())),
        "flv1" => Some(Box::new(LibavFlv1Dec::new())),
        "vp6" => Some(Box::new(LibavVp6Dec::new())),
        "vp6f" => Some(Box::new(LibavVp6fDec::new())),
        "vp6a" => Some(Box::new(LibavVp6aDec::new())),
        "vp7" => Some(Box::new(LibavVp7Dec::new())),
        "theora" => Some(Box::new(LibavTheoraDec::new())),
        _ => None,
    }
}

// Cold setup path, runs once per track open.
#[allow(clippy::disallowed_methods)]
pub fn build_audio_decoder(family: &str) -> Option<Box<dyn Element>> {
    match family {
        "opus" => Some(Box::new(OpusDec::new())),
        "flac" => Some(Box::new(FlacDec::new())),
        "flac/ogg" => Some(Box::new(OggFlacDec::new())),
        "aac" => Some(Box::new(LibavAudioDec::aac())),
        "ac3" | "eac3" => Some(Box::new(LibavAudioDec::ac3().downmix(STEREO))),
        "mp3" => Some(Box::new(LibavAudioDec::mp3())),
        "dts" => Some(Box::new(LibavAudioDec::dts().downmix(STEREO))),
        "truehd" => Some(Box::new(LibavAudioDec::truehd().downmix(STEREO))),
        "mlp" => Some(Box::new(LibavAudioDec::mlp().downmix(STEREO))),
        "vorbis" => Some(Box::new(LibavAudioDec::vorbis())),
        "alac" => Some(Box::new(LibavAudioDec::alac())),
        "speex" => Some(Box::new(LibavAudioDec::speex())),
        _ => None,
    }
}

pub fn build_video_tail(pipeline: &mut Pipeline, sink_choice: &SinkChoice) -> VideoTail {
    let (gpu_channel, sink, frame_slot) = match sink_choice {
        SinkChoice::Raw => {
            let (frame_sink, slot) = FrameSink::raw();
            (None, frame_sink, slot)
        }
        SinkChoice::Dmabuf(formats) => {
            let channel = GpuFrameChannel::queued();
            let (frame_sink, slot) = FrameSink::dmabuf(Arc::clone(&channel), formats.clone());
            (Some(channel), frame_sink, slot)
        }
    };
    let sink_id = pipeline.add(sink);
    VideoTail { entry_id: sink_id, vpp_id: None, sink_id, frame_slot, gpu_channel }
}

/// Builds the permanent video tail, optionally placing VA-API VPP HQ scaling and HDR tone mapping
/// ahead of `FrameSink`.
pub fn build_video_tail_scaled(
    pipeline: &mut Pipeline,
    sink_choice: &SinkChoice,
    scale_target: Option<[u32; 2]>,
    hdr_tone_map: bool,
) -> Result<VideoTail, PlayError> {
    #[cfg(feature = "video")]
    if let (Some([target_w, target_h]), SinkChoice::Dmabuf(formats)) = (scale_target, sink_choice)
        && target_w >= 2
        && target_h >= 2
        && profluens_vaapi::probe().is_some_and(|caps| caps.video_proc)
    {
        let decode_channel = GpuFrameChannel::queued();
        let sink_channel = GpuFrameChannel::queued();
        let target = profluens_vaapi::Target {
            max_width: target_w & !1,
            max_height: target_h & !1,
            depth: 10,
        };
        let vpp = profluens_vaapi::VaapiPostProc::new(target)
            .with_dmabuf_input(Arc::clone(&decode_channel))
            .with_gpu_output(Arc::clone(&sink_channel))
            .with_fixed_size()
            .with_tone_map(hdr_tone_map);
        let vpp_id = pipeline.add(vpp);
        let (frame_sink, frame_slot) =
            FrameSink::dmabuf(Arc::clone(&sink_channel), formats.clone());
        let sink_id = pipeline.add(frame_sink);
        pipeline.preroll()?;
        pipeline
            .link(vpp_id.src(profluens_vaapi::VaapiPostProc::OUT), sink_id.sink(FrameSink::IN))?;
        return Ok(VideoTail {
            entry_id: vpp_id,
            vpp_id: Some(vpp_id),
            sink_id,
            frame_slot,
            gpu_channel: Some(decode_channel),
        });
    }
    #[cfg(not(feature = "video"))]
    let _ = (scale_target, hdr_tone_map);
    Ok(build_video_tail(pipeline, sink_choice))
}

/// The audio tail for a pipeline of the caller, the first sound of its run plays at once.
pub fn build_audio_tail(
    pipeline: &mut Pipeline,
    target: &AudioTarget,
    initial_eq: EqParams,
    initial_gain: f32,
) -> Result<Option<AudioTail>, PlayError> {
    audio_tail(pipeline, target, initial_eq, initial_gain, false)
}

/// The audio tail for a file, whose first sound may be due later than its first picture.
pub(crate) fn build_file_audio_tail(
    pipeline: &mut Pipeline,
    target: &AudioTarget,
    initial_eq: EqParams,
    initial_gain: f32,
) -> Result<Option<AudioTail>, PlayError> {
    audio_tail(pipeline, target, initial_eq, initial_gain, true)
}

#[cfg(feature = "pipewire")]
fn audio_tail(
    pipeline: &mut Pipeline,
    target: &AudioTarget,
    initial_eq: EqParams,
    initial_gain: f32,
    from_start: bool,
) -> Result<Option<AudioTail>, PlayError> {
    let (sink, shared, capture_renderer) = match target {
        AudioTarget::None => return Ok(None),
        AudioTarget::PipeWire { stream_name, config } => {
            let pw_sink = PipeWireSink::new(stream_name, *config);
            let shared = Arc::clone(pw_sink.shared());
            (pw_sink, shared, None)
        }
        AudioTarget::Capture(config) => {
            let (pw_sink, renderer) = PipeWireSink::capture(*config);
            let shared = Arc::clone(pw_sink.shared());
            (pw_sink, shared, Some(renderer))
        }
    };
    let sink = if from_start { sink.lead_from_start() } else { sink };

    let join_id = pipeline.add(AudioJoin::new());
    let stretch_id = pipeline.add(AudioStretch::new(Rate::ONE));
    let (eq_elem, eq_handle) = AudioEq::with_params(initial_eq);
    let eq_id = pipeline.add(eq_elem);
    let gain_id = pipeline.add(AudioGain::new(initial_gain));
    let sink_id = pipeline.add(sink);

    pipeline.link(join_id.src(AudioJoin::OUT), stretch_id.sink(AudioStretch::IN))?;
    pipeline.link(stretch_id.src(AudioStretch::OUT), eq_id.sink(AudioEq::IN))?;
    pipeline.link(eq_id.src(AudioEq::OUT), gain_id.sink(AudioGain::IN))?;
    pipeline.link(gain_id.src(AudioGain::OUT), sink_id.sink(PipeWireSink::IN))?;

    Ok(Some(AudioTail {
        join_id,
        stretch_id,
        eq_id,
        gain_id,
        sink_id,
        eq_handle,
        shared,
        capture_renderer,
    }))
}

#[cfg(not(feature = "pipewire"))]
fn audio_tail(
    _pipeline: &mut Pipeline,
    _target: &AudioTarget,
    _initial_eq: EqParams,
    _initial_gain: f32,
    _from_start: bool,
) -> Result<Option<AudioTail>, PlayError> {
    Ok(None)
}

pub fn build_subtitle_tail(pipeline: &mut Pipeline) -> SubtitleTail {
    let (cue_sink, cue_board) = CueSink::new();
    let sink_id = pipeline.add(cue_sink);
    SubtitleTail { sink_id, cue_board }
}

/// What each of the two links behind a picture decoder holds. Without it a decoder fills its pool,
/// 64 pictures decoded again behind every seek.
const PICTURES_AHEAD: Limit = Limit::time(Timestamp::from_millis(300));

fn rollback_elements(pipeline: &mut Pipeline, created: &[ElementId]) {
    for elem in created.iter().rev() {
        let _ = pipeline.remove(*elem, Leave::Cut);
    }
}

/// Attaches a swappable video decode branch with a bidirectional `PlaybackBuffer` ahead of decode.
pub fn attach_video_branch(
    pipeline: &mut Pipeline,
    spec: &VideoBranchSpec<'_>,
    stamper: BranchStamper,
) -> Result<AttachedBranch, PlayError> {
    // Resolve decoder before adding any element so unsupported codecs leave no dangling nodes.
    let decoder = if spec.family == VIDEO_RAW_FAMILY {
        None
    } else {
        let dec = build_video_decoder_with_profile(
            spec.family,
            spec.profile,
            spec.gpu_channel,
            spec.use_hardware,
            spec.custom_factory,
        )
        .ok_or(PlayError::UnsupportedCodec { kind: TrackKind::Video, family: spec.family })?;
        Some(dec)
    };

    #[allow(clippy::disallowed_methods)]
    let mut created = Vec::with_capacity(3);
    let (buf_elem, buffer_handle) = PlaybackBuffer::new(PlaybackBufferConfig {
        all_keyframes: false,
        preroll_ns: 0,
        ..spec.buffer_config
    });
    let buf_id = pipeline.add(buf_elem);
    pipeline.set_element_pool_bytes(
        buf_id,
        VIDEO_BUFFER_POOL_SLOT,
        VIDEO_BUFFER_POOL_SLOTS,
        VIDEO_BUFFER_POOL_BYTES,
    );
    let stamper_id = pipeline.add(stamper);
    created.push(buf_id);
    created.push(stamper_id);
    let dec_id = decoder.map(|dec| {
        let id = pipeline.add_boxed(dec);
        created.push(id);
        id
    });

    let linked = (|| -> Result<(), PlayError> {
        if spec.gpu_channel.is_some() {
            pipeline.preroll()?;
        }
        pipeline.link(spec.src_element.src(spec.src_pad), buf_id.sink(PlaybackBuffer::IN))?;
        if let Some(id) = dec_id {
            pipeline.link(buf_id.src(PlaybackBuffer::OUT), id.sink(SinkPad(0)))?;
            pipeline.link(id.src(SrcPad(0)), stamper_id.sink(BranchStamper::IN))?;
        } else {
            pipeline.link(buf_id.src(PlaybackBuffer::OUT), stamper_id.sink(BranchStamper::IN))?;
        }
        pipeline.set_link_limit(stamper_id, PICTURES_AHEAD)?;
        pipeline.set_link_limit(spec.tail_sink_id, PICTURES_AHEAD)?;
        pipeline.link(stamper_id.src(BranchStamper::OUT), spec.tail_sink_id.sink(FrameSink::IN))?;
        Ok(())
    })();

    if let Err(err) = linked {
        rollback_elements(pipeline, &created);
        return Err(err);
    }

    Ok(AttachedBranch {
        elements: created,
        buffer_id: Some(buf_id),
        buffer_handle: Some(buffer_handle),
    })
}

/// Default local-seek preroll in nanoseconds for audio codecs with bit-reservoir or MDCT overlap.
pub fn default_audio_preroll_ns(family: &str) -> u64 {
    match family {
        "opus" => 80_000_000,
        "mp3" | "aac" => 50_000_000,
        "vorbis" => 60_000_000,
        _ => 0,
    }
}

/// Attaches a swappable audio decode and normalization branch with a bidirectional
/// `PlaybackBuffer`.
pub fn attach_audio_branch(
    pipeline: &mut Pipeline,
    spec: &AudioBranchSpec,
    stamper: BranchStamper,
) -> Result<AttachedBranch, PlayError> {
    // Resolve decoder before mutating pipeline so unsupported codecs leave no dangling nodes.
    let decoder = if spec.family == AUDIO_RAW_FAMILY {
        None
    } else {
        let dec = build_audio_decoder(spec.family)
            .ok_or(PlayError::UnsupportedCodec { kind: TrackKind::Audio, family: spec.family })?;
        Some(dec)
    };

    #[allow(clippy::disallowed_methods)]
    let mut created = Vec::with_capacity(6);
    let preroll_ns = if spec.buffer_config.preroll_ns > 0 {
        spec.buffer_config.preroll_ns
    } else {
        default_audio_preroll_ns(spec.family)
    };
    let (buf_elem, buffer_handle) = PlaybackBuffer::new(PlaybackBufferConfig {
        all_keyframes: true,
        preroll_ns,
        ..spec.buffer_config
    });
    let buf_id = pipeline.add(buf_elem);
    created.push(buf_id);
    let dec_id = decoder.map(|dec| {
        let id = pipeline.add_boxed(dec);
        created.push(id);
        id
    });
    let convert_id = pipeline.add(AudioConvert::new(SampleFormat::F32));
    let downmix_id = pipeline.add(AudioDownmix::new());
    let resample_id = pipeline.add(AudioResample::new(spec.target_rate));
    let stamper_id = pipeline.add(stamper);
    created.push(convert_id);
    created.push(downmix_id);
    created.push(resample_id);
    created.push(stamper_id);

    let linked = (|| -> Result<(), PlayError> {
        pipeline.link(spec.src_element.src(spec.src_pad), buf_id.sink(PlaybackBuffer::IN))?;
        let (upstream_id, upstream_pad) = if let Some(id) = dec_id {
            pipeline.link(buf_id.src(PlaybackBuffer::OUT), id.sink(SinkPad(0)))?;
            (id, SrcPad(0))
        } else {
            (buf_id, PlaybackBuffer::OUT)
        };
        pipeline.link(upstream_id.src(upstream_pad), convert_id.sink(AudioConvert::IN))?;
        pipeline.link(convert_id.src(AudioConvert::OUT), downmix_id.sink(AudioDownmix::IN))?;
        pipeline.link(downmix_id.src(AudioDownmix::OUT), resample_id.sink(AudioResample::IN))?;
        pipeline.link(resample_id.src(AudioResample::OUT), stamper_id.sink(BranchStamper::IN))?;
        pipeline.link(stamper_id.src(BranchStamper::OUT), spec.tail_join_id.sink(AudioJoin::IN))?;
        Ok(())
    })();

    if let Err(err) = linked {
        rollback_elements(pipeline, &created);
        return Err(err);
    }

    Ok(AttachedBranch {
        elements: created,
        buffer_id: Some(buf_id),
        buffer_handle: Some(buffer_handle),
    })
}

/// Attaches a swappable subtitle branch into a permanent `CueSink` tail.
pub fn attach_subtitle_branch(
    pipeline: &mut Pipeline,
    spec: &SubtitleBranchSpec,
    stamper: BranchStamper,
) -> Result<Option<AttachedBranch>, PlayError> {
    if !can_decode_subtitle(spec.family) {
        return Ok(None);
    }
    #[allow(clippy::disallowed_methods)]
    let mut created = Vec::with_capacity(2);
    let stamper_id = pipeline.add(stamper);
    created.push(stamper_id);
    let parse_id = if spec.family == profluens_subparse::CUE_IR_FAMILY {
        None
    } else {
        let id = pipeline.add(SubParse::new());
        created.push(id);
        Some(id)
    };

    let linked = (|| -> Result<(), PlayError> {
        if let Some(id) = parse_id {
            pipeline.link(spec.src_element.src(spec.src_pad), id.sink(SinkPad(0)))?;
            pipeline.link(id.src(SrcPad(0)), stamper_id.sink(BranchStamper::IN))?;
        } else {
            pipeline
                .link(spec.src_element.src(spec.src_pad), stamper_id.sink(BranchStamper::IN))?;
        }
        pipeline.link(stamper_id.src(BranchStamper::OUT), spec.tail_sink_id.sink(CueSink::IN))?;
        Ok(())
    })();

    if let Err(err) = linked {
        rollback_elements(pipeline, &created);
        return Err(err);
    }

    Ok(Some(AttachedBranch { elements: created, buffer_id: None, buffer_handle: None }))
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::expect_used, clippy::panic, clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::gapless::{
        BRANCH_AUDIO, BRANCH_TEXT, BRANCH_VIDEO, GaplessAnchor, GaplessTimeline, ItemId, StampKind,
        TimelineSegment,
    };
    use profluens_core::clock::MockClock;
    use profluens_core::time::Rational;
    use profluens_core_elements::testing::TestSrc;
    use profluens_video::{PixelFormat, VideoFormat, VideoTestSrc};

    fn dummy_timeline() -> Arc<GaplessTimeline> {
        GaplessTimeline::new(TimelineSegment {
            item_id: ItemId(1),
            base_pts: Timestamp::ZERO,
            start_pts: Timestamp::ZERO,
            duration: None,
            tracks: Vec::new(),
            elements: Vec::new(),
        })
    }

    struct DummyFactory;
    impl VideoDecoderFactory for DummyFactory {
        fn create_video_decoder(
            &self,
            family: &str,
            _gpu_channel: Option<&Arc<GpuFrameChannel>>,
        ) -> Option<Box<dyn Element>> {
            if family == "custom/test" { Some(Box::new(LibavH264Dec::new())) } else { None }
        }

        fn supports_video(&self, family: &str) -> bool {
            family == "custom/test"
        }
    }

    #[test]
    fn codec_tables_classify_supported_and_unsupported_families() {
        for family in [
            "h264/annexb",
            "h265/annexb",
            "vp8",
            "vp9",
            "mpeg1",
            "mpeg2",
            "mpeg4/asp",
            "flv1",
            "vp6",
            "vp6f",
            "vp6a",
            "vp7",
            "theora",
            VIDEO_RAW_FAMILY,
        ] {
            assert!(can_decode_video(family, false, None), "video {family}");
        }
        for unsupported in ["vfw", "h264/avcc", "unknown/video"] {
            assert!(!can_decode_video(unsupported, false, None), "video {unsupported}");
        }

        for family in [
            "opus",
            "flac",
            "flac/ogg",
            "aac",
            "ac3",
            "eac3",
            "mp3",
            "dts",
            "truehd",
            "mlp",
            "vorbis",
            "alac",
            "speex",
            AUDIO_RAW_FAMILY,
        ] {
            assert!(can_decode_audio(family), "audio {family}");
        }
        assert!(!can_decode_audio("ogg/flac"));
        assert!(!can_decode_audio("audio/unknown"));

        for family in ["subtitle/srt", "subtitle/vtt", "subtitle/ass", "subtitle/cue-ir"] {
            assert!(can_decode_subtitle(family), "subtitle {family}");
        }
        for unsupported in ["subtitle/pgs", "subtitle/vobsub", "subtitle/dvb"] {
            assert!(!can_decode_subtitle(unsupported), "subtitle {unsupported}");
        }
    }

    #[test]
    fn custom_factory_is_only_consulted_when_hardware_enabled() {
        let factory: Arc<dyn VideoDecoderFactory> = Arc::new(DummyFactory);
        assert!(build_video_decoder("custom/test", None, false, Some(&factory)).is_none());
        assert!(build_video_decoder("custom/test", None, true, Some(&factory)).is_some());
        assert!(!can_decode_video("custom/test", false, Some(&factory)));
        assert!(can_decode_video("custom/test", true, Some(&factory)));
    }

    #[test]
    fn an_empty_picture_branch_links_to_the_plain_and_to_the_gpu_tail() {
        let nv12 = DmabufFormat {
            fourcc: profluens_video::gpuframe::DRM_FORMAT_NV12,
            modifiers: vec![profluens_video::gpuframe::DRM_FORMAT_MOD_LINEAR],
        };
        for choice in [SinkChoice::Raw, SinkChoice::Dmabuf(vec![nv12])] {
            let mut pipeline = Pipeline::new();
            let tail = build_video_tail(&mut pipeline, &choice);
            pipeline.preroll().unwrap();
            let anchor = GaplessAnchor::new(BRANCH_AUDIO, false);
            let empty = pipeline.add(crate::gapless::EmptyBranch::new(anchor));
            let src = empty.src(crate::gapless::EmptyBranch::OUT);
            pipeline.link(src, tail.entry_id.sink(FrameSink::IN)).unwrap();
        }
    }

    #[test]
    fn unsupported_codec_leaves_no_dangling_elements() {
        let mut pipeline = Pipeline::new();
        let src = pipeline.add(TestSrc::new(1));
        let vtail = build_video_tail(&mut pipeline, &SinkChoice::Raw);
        let join = pipeline.add(AudioJoin::new());
        let anchor = GaplessAnchor::new(BRANCH_VIDEO | BRANCH_AUDIO, false);
        let timeline = dummy_timeline();

        let before = pipeline.element_count();
        let v_stamper = BranchStamper::new(
            ItemId(1),
            StampKind::Video,
            None,
            Arc::clone(&anchor),
            Arc::clone(&timeline),
        );
        let v_err = attach_video_branch(
            &mut pipeline,
            &VideoBranchSpec {
                src_element: src,
                src_pad: SrcPad(0),
                family: "vfw",
                profile: VideoProfileHint::default(),
                tail_sink_id: vtail.sink_id,
                gpu_channel: None,
                use_hardware: false,
                custom_factory: None,
                buffer_config: PlaybackBufferConfig::default(),
            },
            v_stamper,
        );
        assert!(matches!(
            v_err,
            Err(PlayError::UnsupportedCodec { kind: TrackKind::Video, family: "vfw" })
        ));
        assert_eq!(pipeline.element_count(), before);

        let a_stamper = BranchStamper::new(ItemId(1), StampKind::Audio, None, anchor, timeline);
        let a_err = attach_audio_branch(
            &mut pipeline,
            &AudioBranchSpec {
                src_element: src,
                src_pad: SrcPad(0),
                family: "audio/unknown",
                tail_join_id: join,
                target_rate: 48_000,
                buffer_config: PlaybackBufferConfig::default(),
            },
            a_stamper,
        );
        assert!(matches!(
            a_err,
            Err(PlayError::UnsupportedCodec { kind: TrackKind::Audio, family: "audio/unknown" })
        ));
        assert_eq!(pipeline.element_count(), before);
    }

    #[test]
    fn the_links_behind_every_picture_branch_are_bounded_by_time() {
        let mut pipeline = Pipeline::new();
        let vtail = build_video_tail(&mut pipeline, &SinkChoice::Raw);
        let format = VideoFormat::new(16, 16, PixelFormat::I420, Rational { num: 24, den: 1 });
        let src = pipeline.add(VideoTestSrc::new(format, 1, 1));
        let anchor = GaplessAnchor::new(BRANCH_VIDEO, false);
        let own = Arc::clone(&anchor);
        let stamper = BranchStamper::new(ItemId(1), StampKind::Video, None, own, dummy_timeline());
        let spec = VideoBranchSpec {
            src_element: src,
            src_pad: SrcPad(0),
            family: VIDEO_RAW_FAMILY,
            profile: VideoProfileHint::default(),
            tail_sink_id: vtail.entry_id,
            gpu_channel: None,
            use_hardware: false,
            custom_factory: None,
            buffer_config: PlaybackBufferConfig::default(),
        };
        let branch = attach_video_branch(&mut pipeline, &spec, stamper).expect("a branch");
        let tap = pipeline.tap_handle();
        let _run = pipeline.step(Arc::new(MockClock::new())).expect("a run");
        for (element, pad) in
            [(branch.elements[1], BranchStamper::IN), (vtail.entry_id, FrameSink::IN)]
        {
            assert_eq!(tap.link_limit(element, pad), Some(PICTURES_AHEAD));
        }
    }

    #[test]
    fn raw_audio_and_subtitle_branches_attach_cleanly() {
        let mut pipeline = Pipeline::new();
        let src_a = pipeline.add(TestSrc::new(1));
        let src_s1 = pipeline.add(TestSrc::new(1));
        let src_s2 = pipeline.add(TestSrc::new(1));
        let join = pipeline.add(AudioJoin::new());
        let stail = build_subtitle_tail(&mut pipeline);
        let anchor = GaplessAnchor::new(BRANCH_AUDIO | BRANCH_TEXT, false);
        let timeline = dummy_timeline();

        let audio = attach_audio_branch(
            &mut pipeline,
            &AudioBranchSpec {
                src_element: src_a,
                src_pad: SrcPad(0),
                family: AUDIO_RAW_FAMILY,
                tail_join_id: join,
                target_rate: 48_000,
                buffer_config: PlaybackBufferConfig::default(),
            },
            BranchStamper::new(
                ItemId(1),
                StampKind::Audio,
                None,
                Arc::clone(&anchor),
                Arc::clone(&timeline),
            ),
        )
        .unwrap();
        assert_eq!(audio.elements.len(), 5);

        let cue_ir = attach_subtitle_branch(
            &mut pipeline,
            &SubtitleBranchSpec {
                src_element: src_s1,
                src_pad: SrcPad(0),
                family: "subtitle/cue-ir",
                tail_sink_id: stail.sink_id,
            },
            BranchStamper::new(
                ItemId(1),
                StampKind::Text,
                None,
                Arc::clone(&anchor),
                Arc::clone(&timeline),
            ),
        )
        .unwrap()
        .unwrap();
        assert_eq!(cue_ir.elements.len(), 1);
        assert!(cue_ir.buffer_id.is_none());

        let parsed = attach_subtitle_branch(
            &mut pipeline,
            &SubtitleBranchSpec {
                src_element: src_s2,
                src_pad: SrcPad(0),
                family: "subtitle/srt",
                tail_sink_id: stail.sink_id,
            },
            BranchStamper::new(ItemId(1), StampKind::Text, None, anchor, timeline),
        )
        .unwrap()
        .unwrap();
        assert_eq!(parsed.elements.len(), 2);
        assert!(parsed.buffer_id.is_none());
    }

    #[test]
    fn default_audio_preroll_matches_decoder_families() {
        assert_eq!(default_audio_preroll_ns("opus"), 80_000_000);
        assert_eq!(default_audio_preroll_ns("mp3"), 50_000_000);
        assert_eq!(default_audio_preroll_ns("aac"), 50_000_000);
        assert_eq!(default_audio_preroll_ns("vorbis"), 60_000_000);
        for zero_family in ["flac", "flac/ogg", "ac3", "eac3", "dts", "alac", "speex"] {
            assert!(build_audio_decoder(zero_family).is_some());
            assert_eq!(default_audio_preroll_ns(zero_family), 0, "{zero_family}");
        }
        for preroll_family in ["opus", "mp3", "aac", "vorbis"] {
            assert!(build_audio_decoder(preroll_family).is_some());
            assert!(default_audio_preroll_ns(preroll_family) > 0, "{preroll_family}");
        }
    }

    #[cfg(feature = "video")]
    #[test]
    fn vaapi_profile_check_rejects_high10_and_422() {
        use profluens_vaapi::probe::ProfileCaps;
        use std::path::PathBuf;

        let caps = profluens_vaapi::VaCaps {
            device: PathBuf::from("/dev/dri/renderD128"),
            vendor: String::from("test"),
            version: (1, 0),
            decode_families: vec!["h264/annexb", "h265/annexb", "vp9", "av1"],
            encode_families: Vec::new(),
            profiles: vec![
                ProfileCaps {
                    name: "H264High",
                    vld: true,
                    enc: false,
                    enc_lp: false,
                    dec_proc: false,
                    enc_refs: Default::default(),
                    enc_min: (0, 0),
                },
                ProfileCaps {
                    name: "HEVCMain",
                    vld: true,
                    enc: false,
                    enc_lp: false,
                    dec_proc: false,
                    enc_refs: Default::default(),
                    enc_min: (0, 0),
                },
                ProfileCaps {
                    name: "VP9Profile0",
                    vld: true,
                    enc: false,
                    enc_lp: false,
                    dec_proc: false,
                    enc_refs: Default::default(),
                    enc_min: (0, 0),
                },
            ],
            video_proc: false,
        };

        assert!(vaapi_supports_profile(
            &caps,
            "h264/annexb",
            VideoProfileHint { depth: 8, chroma: Chroma::C420, codec_head: &[] }
        ));
        assert!(!vaapi_supports_profile(
            &caps,
            "h264/annexb",
            VideoProfileHint { depth: 10, chroma: Chroma::C420, codec_head: &[] }
        ));
        assert!(!vaapi_supports_profile(
            &caps,
            "h265/annexb",
            VideoProfileHint { depth: 10, chroma: Chroma::C420, codec_head: &[] }
        ));
        assert!(!vaapi_supports_profile(
            &caps,
            "h265/annexb",
            VideoProfileHint { depth: 8, chroma: Chroma::C422, codec_head: &[] }
        ));
        assert!(!vaapi_supports_profile(
            &caps,
            "vp9",
            VideoProfileHint { depth: 10, chroma: Chroma::C420, codec_head: &[] }
        ));
        assert!(!vaapi_supports_profile(
            &caps,
            "av1",
            VideoProfileHint { depth: 8, chroma: Chroma::C420, codec_head: &[] }
        ));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn decoder_tables_match_element_sink_offers_and_ogg_flac_demuxer() {
        use profluens_core::fetch::drive_slice;
        use profluens_probe::{Caps, OpenAt, Want};
        use profluens_registry::{Elements, Raw, decoder_for, raw_of};

        // Derive every family from the demuxers' EMITS lists instead of hardcoding them (R3-7).
        let demuxer_emits: [&[&str]; 7] = [
            profluens_containers::avi::EMITS,
            profluens_containers::flv::EMITS,
            profluens_containers::mkv::EMITS,
            profluens_containers::mp4::EMITS,
            profluens_containers::ogg::EMITS,
            profluens_containers::ps::EMITS,
            profluens_containers::tsdemux::EMITS,
        ];
        let decoder_sets: &[Elements] = &[
            profluens_opus::ELEMENTS,
            profluens_libflac::ELEMENTS,
            #[cfg(feature = "video")]
            profluens_dav1d::ELEMENTS,
            profluens_libav::ELEMENTS,
        ];

        let mut emitted: Vec<&'static str> =
            demuxer_emits.into_iter().flat_map(|list| list.iter().copied()).collect();
        // Include bare-stream audio families from profluens_containers::bare as well (R3-7).
        emitted.extend(
            profluens_containers::bare::ELEMENTS[0].srcs[0].offers.iter().map(|offer| offer.family),
        );
        emitted.sort_unstable();
        emitted.dedup();

        let subparse_sinks = profluens_subparse::ELEMENTS[0].sinks[0].offers;
        let mut checked_audio = 0usize;
        let mut checked_video = 0usize;
        let mut checked_text = 0usize;
        for family in emitted {
            if family == AUDIO_RAW_FAMILY {
                checked_audio += 1;
                assert!(can_decode_audio(family), "R3-7 regression: {family} not decodable");
                continue;
            }
            if family == profluens_subparse::CUE_IR_FAMILY
                || subparse_sinks.iter().any(|offer| offer.family == family)
            {
                checked_text += 1;
                assert!(
                    can_decode_subtitle(family),
                    "R3-7 regression: can_decode_subtitle({family}) returned false"
                );
                continue;
            }
            if decoder_for(decoder_sets, family).is_none() {
                continue;
            }
            match raw_of(decoder_sets, family) {
                Some(Raw::Audio) => {
                    checked_audio += 1;
                    assert!(
                        can_decode_audio(family),
                        "R3-7 regression: can_decode_audio({family}) returned false for demuxer-emitted family"
                    );
                    let dec = build_audio_decoder(family)
                        .unwrap_or_else(|| panic!("build_audio_decoder({family}) returned None"));
                    let offers = dec.desc().sinks[0].offers;
                    assert!(
                        offers.iter().any(|offer| offer.family == family),
                        "R3-7 regression: decoder {} sink offers do not declare family {family}",
                        dec.desc().name
                    );
                }
                Some(Raw::Video) => {
                    checked_video += 1;
                    assert!(
                        can_decode_video(family, false, None),
                        "R3-7 regression: can_decode_video({family}) returned false for demuxer-emitted family"
                    );
                    let dec = build_video_decoder(family, None, false, None)
                        .unwrap_or_else(|| panic!("build_video_decoder({family}) returned None"));
                    let offers = dec.desc().sinks[0].offers;
                    assert!(
                        offers.iter().any(|offer| offer.family == family),
                        "video decoder {} sink offers do not declare family {family}",
                        dec.desc().name
                    );
                }
                _ => {}
            }
        }
        assert!(checked_audio >= 13, "expected >=13 audio families, checked {checked_audio}");
        assert!(checked_video >= 12, "expected >=12 video families, checked {checked_video}");
        assert!(checked_text >= 3, "expected >=3 text families, checked {checked_text}");

        // Reverse direction (R3-7, C6-N7): every family claimed by can_decode_* must actually be
        // backed by a real decoder element or profluens_subparse sink offer.
        for &family in SUBTITLE_FAMILIES {
            assert!(
                family == profluens_subparse::CUE_IR_FAMILY
                    || subparse_sinks.iter().any(|offer| offer.family == family),
                "R3-7/C6-N7 regression: can_decode_subtitle claims {family}, but profluens_subparse does not accept it"
            );
        }
        for &family in AUDIO_CODED_FAMILIES {
            assert!(
                decoder_for(decoder_sets, family).is_some(),
                "R3-7/C6-N7 regression: can_decode_audio claims {family}, but registry has no decoder"
            );
            let dec = build_audio_decoder(family).unwrap_or_else(|| {
                panic!("R3-7/C6-N7 regression: build_audio_decoder({family}) returned None")
            });
            assert!(
                dec.desc().sinks[0].offers.iter().any(|offer| offer.family == family),
                "R3-7/C6-N7 regression: audio decoder {} does not offer {family}",
                dec.desc().name
            );
        }
        for &family in VIDEO_SOFTWARE_FAMILIES {
            assert!(
                decoder_for(decoder_sets, family).is_some(),
                "R3-7/C6-N7 regression: can_decode_video claims {family}, but registry has no decoder"
            );
            let dec = build_video_decoder(family, None, false, None).unwrap_or_else(|| {
                panic!("R3-7/C6-N7 regression: build_video_decoder({family}) returned None")
            });
            assert!(
                dec.desc().sinks[0].offers.iter().any(|offer| offer.family == family),
                "R3-7/C6-N7 regression: video decoder {} does not offer {family}",
                dec.desc().name
            );
        }

        // Synthesize a minimal Ogg FLAC BOS page and verify profluens_probe's emitted family is
        // playable (R3-7).
        let mut flac_bos = Vec::with_capacity(51);
        flac_bos.extend_from_slice(&[0x7F, b'F', b'L', b'A', b'C', 1, 0, 0, 0]);
        flac_bos.extend_from_slice(b"fLaC");
        // Last-metadata-block flag (0x80) | STREAMINFO (0), length = 34.
        flac_bos.extend_from_slice(&[0x80, 0x00, 0x00, 34]);
        let mut streaminfo = [0u8; 34];
        streaminfo[0..2].copy_from_slice(&4096u16.to_be_bytes());
        streaminfo[2..4].copy_from_slice(&4096u16.to_be_bytes());
        // 48000 Hz (20 bits), 2 channels (3 bits: ch-1=1), 16 bps (5 bits: bps-1=15).
        let packed: u32 = (48_000u32 << 12) | (1u32 << 9) | (15u32 << 4);
        streaminfo[10..14].copy_from_slice(&packed.to_be_bytes());
        flac_bos.extend_from_slice(&streaminfo);

        let mut page = Vec::with_capacity(28 + flac_bos.len());
        page.extend_from_slice(b"OggS");
        page.push(0); // version
        page.push(0x02); // BOS
        page.extend_from_slice(&0u64.to_le_bytes()); // granule
        page.extend_from_slice(&1u32.to_le_bytes()); // serial
        page.extend_from_slice(&0u32.to_le_bytes()); // seq
        page.extend_from_slice(&0u32.to_le_bytes()); // crc placeholder
        page.push(1); // 1 segment
        page.push(flac_bos.len() as u8);
        page.extend_from_slice(&flac_bos);
        // Ogg CRC-32 (polynomial 0x04C11DB7, MSB-first, no reflect/xor).
        let mut crc = 0u32;
        for &byte in &page {
            crc ^= u32::from(byte) << 24;
            for _ in 0..8 {
                crc = if (crc & 0x8000_0000) != 0 { (crc << 1) ^ 0x04C1_1DB7 } else { crc << 1 };
            }
        }
        page[22..26].copy_from_slice(&crc.to_le_bytes());

        let mut machine = OpenAt::new(page.len() as u64, Want::TRACKS, Caps::default());
        let opened = drive_slice(&mut machine, &page).expect("open ogg flac");
        assert_eq!(opened.tracks.len(), 1);
        let family = opened.tracks[0].family;
        assert_eq!(family, "flac/ogg");
        assert!(can_decode_audio(family), "R3-7 regression: Ogg FLAC not decodable");
        assert!(build_audio_decoder(family).is_some());
    }
}
