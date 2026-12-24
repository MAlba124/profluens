//! Reusable profluens player library (`profluens-play`).
//! Provides codec autoplugging, zero-copy DMA-BUF video handoff, PipeWire audio integration,
//! sample-exact gapless playback, bidirectional packet buffering, parametric EQ, fine seeking,
//! subtitle cues, stream-mode rebuffering, and A/V sync offsets.

pub mod autoplug;
pub mod cuesink;
pub mod error;
pub mod framesink;
pub mod gapless;
pub mod player;
pub mod rebuffer;
pub mod scrub;
pub mod skip;
pub mod submux;
pub mod tracks;

pub use autoplug::{
    AttachedBranch, AudioBranchSpec, AudioTail, AudioTarget, SinkChoice, SubtitleBranchSpec,
    SubtitleTail, VideoBranchSpec, VideoDecoderFactory, VideoProfileHint, VideoTail,
    attach_audio_branch, attach_subtitle_branch, attach_video_branch, build_audio_decoder,
    build_audio_tail, build_subtitle_tail, build_video_decoder, build_video_decoder_with_profile,
    build_video_tail, can_decode, can_decode_audio, can_decode_subtitle, can_decode_video,
    default_audio_preroll_ns,
};
pub use cuesink::{ActiveCue, CueBoard, CueSink, MULTI_CUE_FAMILY};
pub use error::PlayError;
pub use framesink::{
    FrameSink, FrameSinkError, FrameSlot, PresentedFrame, PresentedGpuFrame, PresentedRawFrame,
};
pub use gapless::{
    AnchorState, BRANCH_AUDIO, BRANCH_TEXT, BRANCH_VIDEO, BranchStamper, EmptyBranch,
    GaplessAnchor, GaplessTimeline, ItemId, ItemLine, SilentBranch, SpliceSignal, StampKind,
    TimelineSegment,
};
pub use player::{
    BufferStats, CustomHandles, Player, PlayerConfig, PlayerEvent, SeekStatus, SmartSeekOutcome,
};
pub use profluens_audio::{Band, BandKind, EqHandle, EqParams};
pub use profluens_core_elements::flow::{
    BufferKeys, BufferSnapshot, PlaybackBuffer, PlaybackBufferConfig, PlaybackBufferHandle,
};
pub use rebuffer::{
    BufferSample, RebufferAction, RebufferConfig, RebufferConfigError, RebufferMachine,
    RebufferState,
};
pub use scrub::{ScrubMachine, ScrubState, SeekDispatch, SeekKind};
pub use skip::{
    DEFAULT_KEY_SPACING_NS, SeekSnap, SkipInput, SkipPlan, plan_skip, should_scrub_exact,
};
pub use submux::SubMux;
pub use tracks::{
    ChapterInfo, Crop, SelectedTracks, TrackChoice, TrackInfo, TrackKind, TrackSelection,
};
