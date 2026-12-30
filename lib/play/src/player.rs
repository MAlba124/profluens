//! High-level media player orchestrating profluens pipelines, gapless transitions,
//! bidirectional playback buffering, EQ/gain filtering, smart seeking, and A/V sync offsets.

use std::collections::VecDeque;
// App-side file open before passing ownership to FileSrc/BareSrc.
#[allow(clippy::disallowed_types)]
use std::fs::File;
use std::io::{Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use profluens_audio::{
    AudioFormat, AudioJoin, EqHandle, EqParams, GAIN_MAX, GAIN_MIN, SampleFormat,
};
use profluens_core::bus::{Bus, BusMessage, State as PipelineState};
use profluens_core::command::{BranchScope, CommandError, Control, Request};
use profluens_core::error::{Error as CoreError, TopologyError};
use profluens_core::fetch::{FileError, drive_file};
use profluens_core::format::Value;
use profluens_core::id::{ElementId, SinkPad};
use profluens_core::pipeline::{Pipeline, SeekMode, SeekPlan as CoreSeekPlan};
use profluens_core::props::PropHandle;
use profluens_core::time::{Rate, Timestamp};
use profluens_core::topology::Leave;
use profluens_core_elements::flow::{
    BufferKeys, BufferSnapshot, PlaybackBufferConfig, PlaybackBufferHandle,
};
#[cfg(feature = "pipewire")]
use profluens_pipewire::{DEFAULT_RATE, OutShared, Renderer};
use profluens_probe::{Caps, OpenAt, Opened, TrackDesc, TrackKind, Want};
use profluens_video::gpuframe::GpuFrameChannel;

use crate::autoplug::{
    AudioBranchSpec, AudioTarget, SinkChoice, VideoBranchSpec, VideoDecoderFactory,
    VideoProfileHint, attach_audio_branch, attach_video_branch, build_audio_tail,
    build_file_audio_tail, build_subtitle_tail, build_video_tail_scaled, can_decode,
    can_decode_subtitle,
};
use crate::cuesink::{ActiveCue, CueBoard, CueSink};
use crate::error::PlayError;
use crate::framesink::{FrameSink, FrameSlot};
use crate::gapless::{
    BRANCH_AUDIO, BRANCH_TEXT, BRANCH_VIDEO, BranchStamper, EmptyBranch, GaplessAnchor,
    GaplessTimeline, ItemId, ItemLine, SilentBranch, SpliceSignal, StampKind, TimelineSegment,
};
use crate::rebuffer::{BufferSample, RebufferAction, RebufferConfig, RebufferMachine};
use crate::scrub::{ScrubMachine, SeekDispatch, SeekKind};
use crate::skip::{SeekSnap, SkipInput, SkipPlan, plan_skip, should_scrub_exact};
use crate::submux::SubMux;
use crate::tracks::{ChapterInfo, SelectedTracks, TrackChoice, TrackInfo, TrackSelection};

#[cfg(not(feature = "pipewire"))]
const DEFAULT_AUDIO_RATE: u32 = 48_000;
#[cfg(feature = "pipewire")]
const DEFAULT_AUDIO_RATE: u32 = DEFAULT_RATE;

const MAX_ITEM_BUFFER_ENTRIES: usize = 8;
const GAIN_SCALE: i32 = 100_000;
const PENDING_CMD_NONE: u8 = 0;
const PENDING_CMD_PAUSE: u8 = 1;
const PENDING_CMD_RESUME: u8 = 2;

#[derive(Clone)]
pub struct PlayerConfig {
    pub sink: SinkChoice,
    pub video_scale: Option<[u32; 2]>,
    pub hdr_tone_map: bool,
    pub audio: AudioTarget,
    pub use_hardware_decode: bool,
    pub video_decoder_factory: Option<Arc<dyn VideoDecoderFactory>>,
    pub start_paused: bool,
    pub volume: f32,
    pub muted: bool,
    pub gain: f32,
    pub eq: EqParams,
    pub audio_sample_rate: u32,
    pub buffer_config: PlaybackBufferConfig,
    pub rebuffer: RebufferConfig,
    pub enable_rebuffer: bool,
    pub initial_next: Option<PathBuf>,
    pub tracks: TrackSelection,
}

impl Default for PlayerConfig {
    fn default() -> Self {
        Self {
            sink: SinkChoice::Raw,
            video_scale: None,
            hdr_tone_map: true,
            audio: AudioTarget::default(),
            use_hardware_decode: true,
            video_decoder_factory: None,
            start_paused: false,
            volume: 1.0,
            muted: false,
            gain: 1.0,
            eq: EqParams::default(),
            audio_sample_rate: DEFAULT_AUDIO_RATE,
            buffer_config: PlaybackBufferConfig::default(),
            rebuffer: RebufferConfig::default(),
            enable_rebuffer: false,
            initial_next: None,
            tracks: TrackSelection::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BufferStats {
    pub video: Option<BufferSnapshot>,
    pub audio: Option<BufferSnapshot>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeekStatus {
    Dispatched,
    Coalesced,
    Deferred,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmartSeekOutcome {
    Planned(SkipPlan),
    Coalesced { target_pts: Timestamp },
    Deferred { target_pts: Timestamp },
}

#[derive(Debug)]
pub enum PlayerEvent {
    TrackChanged { item_id: ItemId, tracks: Vec<TrackInfo>, duration: Option<Timestamp> },
    QueueReplaced { old: ItemId, new: ItemId },
    QueueDropped { item_id: ItemId },
    SpliceFailed(Arc<PlayError>),
    SeekFailed(Arc<PlayError>),
    Eos,
    Error(Arc<PlayError>),
    Warning { element: ElementId, error: CoreError },
    DurationChanged(Timestamp),
    Buffering { buffering: bool, buffered_ms: u64 },
}

pub struct CustomHandles {
    pub tracks: Vec<TrackInfo>,
    pub duration: Option<Timestamp>,
    pub frame_slot: Option<FrameSlot>,
    pub cue_board: Option<CueBoard>,
    pub eq_handle: Option<EqHandle>,
    pub gain_element: Option<ElementId>,
    pub audio_sink_element: Option<ElementId>,
    pub subtitle_sink_element: Option<ElementId>,
    pub video_buffer: Option<PlaybackBufferHandle>,
    pub audio_buffer: Option<PlaybackBufferHandle>,
    #[cfg(feature = "pipewire")]
    pub audio_shared: Option<Arc<OutShared>>,
    #[cfg(feature = "pipewire")]
    pub capture_renderer: Option<Renderer>,
    pub rebuffer: RebufferConfig,
}

#[derive(Clone)]
struct TailIds {
    video_entry: Option<ElementId>,
    video_vpp: Option<ElementId>,
    video_sink: Option<ElementId>,
    gpu_channel: Option<Arc<GpuFrameChannel>>,
    audio_join: Option<ElementId>,
    audio_stretch: Option<ElementId>,
    audio_eq: Option<ElementId>,
    audio_gain: Option<ElementId>,
    audio_sink: Option<ElementId>,
    subtitle_sink: Option<ElementId>,
}

impl TailIds {
    #[allow(clippy::disallowed_methods)]
    fn media_tail_elements(&self) -> Vec<ElementId> {
        let mut out = Vec::with_capacity(7);
        for id in [
            self.video_vpp,
            self.video_sink,
            self.audio_join,
            self.audio_stretch,
            self.audio_eq,
            self.audio_gain,
            self.audio_sink,
        ]
        .into_iter()
        .flatten()
        {
            out.push(id);
        }
        out
    }
}

#[derive(Clone)]
struct BranchBuildConfig {
    use_hardware_decode: bool,
    video_decoder_factory: Option<Arc<dyn VideoDecoderFactory>>,
    audio_sample_rate: u32,
    buffer_config: PlaybackBufferConfig,
    tracks: TrackSelection,
}

// Holds an opened file descriptor for the pre-opened next gapless item.
#[allow(clippy::disallowed_types)]
struct PreparedFile {
    item_id: ItemId,
    file: File,
    path: PathBuf,
    opened: Opened,
    tracks: Vec<TrackInfo>,
    chapters: Vec<ChapterInfo>,
}

#[derive(Clone)]
struct ItemBuffers {
    video: Option<PlaybackBufferHandle>,
    audio: Option<PlaybackBufferHandle>,
    branch_scope: Arc<BranchScope>,
}

impl Default for ItemBuffers {
    fn default() -> Self {
        Self { video: None, audio: None, branch_scope: BranchScope::new([], []) }
    }
}

type ItemBufferStore = Arc<Mutex<Vec<(ItemId, Arc<ItemBuffers>)>>>;

const MAX_FAILED_SPLICE_ELEMENTS: usize = 64;

struct PendingSplice {
    change_id: u32,
    old_item_id: ItemId,
    old_elements: Vec<ElementId>,
    old_anchor: Arc<GaplessAnchor>,
    /// What a seek of the new item takes off the timeline.
    old_segment: Option<TimelineSegment>,
    old_chapters: Vec<ChapterInfo>,
    /// The newest seek as the change was committed.
    seek_gen: u64,
    new_item_id: ItemId,
    new_elements: Vec<ElementId>,
}

struct PendingRebase {
    item_id: ItemId,
    anchor: Arc<GaplessAnchor>,
    pre_seek_gen: u64,
    same_item: bool,
}

struct SpliceState {
    tails: TailIds,
    build_config: BranchBuildConfig,
    control: Arc<Control>,
    timeline: Arc<GaplessTimeline>,
    active_item_id: ItemId,
    active_elements: Vec<ElementId>,
    active_anchor: Arc<GaplessAnchor>,
    buffers_by_item: ItemBufferStore,
    pending_splices: VecDeque<PendingSplice>,
    queued_next: Option<PreparedFile>,
    deferred_queued_next: Option<PreparedFile>,
    has_deferred_splice: Arc<AtomicBool>,
    pending_events: VecDeque<PlayerEvent>,
    pending_failed_errors: Vec<(u32, Arc<PlayError>)>,
    failed_elements: Vec<ElementId>,
    splice_in_edit: bool,
    /// `clear_next` was called for the item the edit is for.
    edit_cleared: bool,
    pending_commit_anchor: Option<Arc<GaplessAnchor>>,
    signal: Option<Arc<SpliceSignal>>,
    next_item_seq: u64,
    #[cfg(test)]
    pre_commit_hook: Option<Box<dyn FnOnce() + Send>>,
    #[cfg(test)]
    #[cfg_attr(not(feature = "pipewire"), allow(dead_code))]
    post_commit_before_swap_hook: Option<Box<dyn FnOnce() + Send>>,
    #[cfg(test)]
    last_splice_thread: Option<thread::ThreadId>,
    #[cfg(test)]
    fail_next_splice_start: bool,
    #[cfg(test)]
    hold_next_splice_start_ms: u64,
    #[cfg(test)]
    #[cfg_attr(not(feature = "pipewire"), allow(dead_code))]
    skip_driver_splice: Arc<AtomicBool>,
    #[cfg(test)]
    #[cfg_attr(not(feature = "pipewire"), allow(dead_code))]
    skip_driver_changing_once: Arc<AtomicBool>,
    #[cfg(test)]
    force_busy_on_item: Option<ItemId>,
    /// The active item says once more that its index is coming, and never publishes it.
    #[cfg(test)]
    withhold_index: bool,
}

impl SpliceState {
    /// Nothing holds the end of an item whose next one could not be put back.
    fn let_go_without_next(&self) {
        if self.queued_next.is_none() {
            self.active_anchor.clear_has_next();
            self.active_anchor.release_hold();
        }
    }

    /// Ends an edit that was given up. What was stashed in it is next, else its own item goes back
    /// in the queue unless `clear_next` took it out. True where the end is still held for the
    /// next one, a splice is then marked as put off.
    fn put_back_edit(
        &mut self,
        item_id: ItemId,
        restored: Result<PreparedFile, Arc<PlayError>>,
    ) -> bool {
        self.splice_in_edit = false;
        self.pending_commit_anchor = None;
        let cleared = std::mem::replace(&mut self.edit_cleared, false);
        let next = match (self.deferred_queued_next.take(), restored) {
            (Some(stashed), _) => {
                if !cleared {
                    let new = stashed.item_id;
                    self.pending_events.push_back(PlayerEvent::QueueReplaced { old: item_id, new });
                }
                Some(stashed)
            }
            (None, _) if cleared => None,
            (None, Ok(prepared)) => Some(prepared),
            (None, Err(err)) => {
                self.pending_events.push_back(PlayerEvent::SpliceFailed(err));
                None
            }
        };
        if let Some(next) = next {
            if self.active_anchor.force_has_next() {
                self.queued_next = Some(next);
            } else {
                let dropped = PlayerEvent::QueueDropped { item_id: next.item_id };
                self.pending_events.push_back(dropped);
            }
        }
        self.let_go_without_next();
        let held = self.active_anchor.held_under() == Some(self.control.seek_gen());
        if held {
            self.has_deferred_splice.store(true, Ordering::Release);
        }
        held
    }

    fn clear_deferred_splice(&mut self) {
        self.has_deferred_splice.store(false, Ordering::Release);
    }

    fn record_failed_elements(&mut self, elements: &[ElementId]) {
        for &elem in elements {
            if !self.failed_elements.contains(&elem) {
                self.failed_elements.push(elem);
            }
        }
        if self.failed_elements.len() > MAX_FAILED_SPLICE_ELEMENTS {
            let excess = self.failed_elements.len() - MAX_FAILED_SPLICE_ELEMENTS;
            self.failed_elements.drain(0..excess);
        }
    }
}

struct PlayerParts {
    control: Arc<Control>,
    props: PropHandle,
    bus: Bus,
    timeline: Arc<GaplessTimeline>,
    selected_tracks: SelectedTracks,
    frame_slot: Option<FrameSlot>,
    video_vpp_element: Option<ElementId>,
    cue_board: Option<CueBoard>,
    eq_handle: Option<EqHandle>,
    gain_element: Option<ElementId>,
    audio_sink_element: Option<ElementId>,
    subtitle_sink_element: Option<ElementId>,
    buffers_by_item: ItemBufferStore,
    #[cfg(feature = "pipewire")]
    audio_shared: Option<Arc<OutShared>>,
    #[cfg(feature = "pipewire")]
    capture_renderer: Option<Renderer>,
    splice: Option<Arc<Mutex<SpliceState>>>,
    rebuffer: RebufferConfig,
    drive_rebuffer: bool,
    start_paused: bool,
    run_error: RunErrorSlot,
    run_finished: Arc<AtomicBool>,
    run_thread: JoinHandle<()>,
}

pub struct Player {
    control: Arc<Control>,
    props: PropHandle,
    bus: Bus,
    timeline: Arc<GaplessTimeline>,
    announced_item: ItemId,
    selected_tracks: SelectedTracks,
    frame_slot: Option<FrameSlot>,
    video_vpp_element: Option<ElementId>,
    cue_board: Option<CueBoard>,
    eq_handle: Option<EqHandle>,
    gain_element: Option<ElementId>,
    audio_sink_element: Option<ElementId>,
    subtitle_sink_element: Option<ElementId>,
    pending_audio_offset_ns: AtomicI64,
    pending_audio_offset_dirty: AtomicBool,
    pending_subtitle_offset_ns: AtomicI64,
    pending_subtitle_offset_dirty: AtomicBool,
    pending_pause_cmd: AtomicU8,
    awaiting_initial_pause: AtomicBool,
    pending_rate: Mutex<Option<Rate>>,
    pending_initial_seek: Option<SeekDispatch>,
    pending_rebase: Option<PendingRebase>,
    pending_through: Option<(ItemId, Timestamp)>,
    buffers_by_item: ItemBufferStore,
    #[cfg(feature = "pipewire")]
    audio_shared: Option<Arc<OutShared>>,
    #[cfg(feature = "pipewire")]
    capture_renderer: Option<Renderer>,
    splice: Option<Arc<Mutex<SpliceState>>>,
    scrub: ScrubMachine,
    rebuffer: RebufferMachine,
    drive_rebuffer: bool,
    user_paused: AtomicBool,
    buffering_paused: AtomicBool,
    run_error: RunErrorSlot,
    run_finished: Arc<AtomicBool>,
    run_thread: Option<JoinHandle<()>>,
    #[cfg(test)]
    next_seek_override: Option<Result<CoreSeekPlan, CommandError>>,
    #[cfg(test)]
    pre_seek_hook: Option<Box<dyn FnOnce() + Send>>,
}

struct AudioTailHandles {
    join_id: Option<ElementId>,
    stretch_id: Option<ElementId>,
    eq_id: Option<ElementId>,
    gain_id: Option<ElementId>,
    sink_id: Option<ElementId>,
    eq_handle: Option<EqHandle>,
    #[cfg(feature = "pipewire")]
    shared: Option<Arc<OutShared>>,
    #[cfg(feature = "pipewire")]
    capture_renderer: Option<Renderer>,
}

impl AudioTailHandles {
    fn from_tail(tail: Option<crate::autoplug::AudioTail>, config: &PlayerConfig) -> Self {
        let Some(audio) = tail else {
            return Self {
                join_id: None,
                stretch_id: None,
                eq_id: None,
                gain_id: None,
                sink_id: None,
                eq_handle: None,
                #[cfg(feature = "pipewire")]
                shared: None,
                #[cfg(feature = "pipewire")]
                capture_renderer: None,
            };
        };
        #[cfg(feature = "pipewire")]
        {
            audio.shared.set_volume(config.volume);
            audio.shared.set_muted(config.muted);
            audio.shared.set_paused(config.start_paused);
        }
        #[cfg(not(feature = "pipewire"))]
        let _ = config;
        Self {
            join_id: Some(audio.join_id),
            stretch_id: Some(audio.stretch_id),
            eq_id: Some(audio.eq_id),
            gain_id: Some(audio.gain_id),
            sink_id: Some(audio.sink_id),
            eq_handle: Some(audio.eq_handle),
            #[cfg(feature = "pipewire")]
            shared: Some(audio.shared),
            #[cfg(feature = "pipewire")]
            capture_renderer: audio.capture_renderer,
        }
    }
}

fn push_item_buffers(store: &ItemBufferStore, item_id: ItemId, entry: ItemBuffers) {
    let wrapped = Arc::new(entry);
    let mut guard = store.lock().unwrap_or_else(|err| err.into_inner());
    if let Some((_, existing)) = guard.iter_mut().find(|(id, _)| *id == item_id) {
        *existing = wrapped;
        return;
    }
    guard.push((item_id, wrapped));
    if guard.len() > MAX_ITEM_BUFFER_ENTRIES {
        guard.remove(0);
    }
}

fn remove_item_buffers(store: &ItemBufferStore, item_id: ItemId) {
    let mut guard = store.lock().unwrap_or_else(|err| err.into_inner());
    guard.retain(|(id, _)| *id != item_id);
}

fn lookup_item_buffers(store: &ItemBufferStore, item_id: ItemId) -> Option<Arc<ItemBuffers>> {
    let guard = store.lock().unwrap_or_else(|err| err.into_inner());
    guard.iter().find(|(id, _)| *id == item_id).map(|(_, bufs)| Arc::clone(bufs))
}

type RunErrorSlot = Arc<Mutex<Option<PlayError>>>;
type SpawnedRun = (JoinHandle<()>, RunErrorSlot, Arc<AtomicBool>);
#[cfg(test)]
type SpliceSetupFn<'a> = Box<dyn FnOnce(&Arc<Mutex<SpliceState>>) + 'a>;

// Cold setup path, runs once per player start.
fn spawn_run_thread(mut pipeline: Pipeline) -> Result<SpawnedRun, PlayError> {
    let run_error = Arc::new(Mutex::new(None));
    let run_finished = Arc::new(AtomicBool::new(false));
    let slot = Arc::clone(&run_error);
    let done = Arc::clone(&run_finished);
    let handle = thread::Builder::new()
        .name(String::from("pf-play-run"))
        .spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| pipeline.run()));
            match outcome {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    let mut guard = slot.lock().unwrap_or_else(|lock_err| lock_err.into_inner());
                    *guard = Some(PlayError::Core(err));
                }
                Err(_) => {
                    let mut guard = slot.lock().unwrap_or_else(|lock_err| lock_err.into_inner());
                    *guard = Some(PlayError::RunPanicked);
                }
            }
            done.store(true, Ordering::Release);
        })
        .map_err(PlayError::ThreadSpawn)?;
    Ok((handle, run_error, run_finished))
}

impl Player {
    fn from_parts(parts: PlayerParts) -> Self {
        let awaiting_initial_pause = parts.start_paused && !parts.control.is_paused();
        Self {
            control: parts.control,
            props: parts.props,
            bus: parts.bus,
            timeline: parts.timeline,
            announced_item: ItemId(1),
            selected_tracks: parts.selected_tracks,
            frame_slot: parts.frame_slot,
            video_vpp_element: parts.video_vpp_element,
            cue_board: parts.cue_board,
            eq_handle: parts.eq_handle,
            gain_element: parts.gain_element,
            audio_sink_element: parts.audio_sink_element,
            subtitle_sink_element: parts.subtitle_sink_element,
            pending_audio_offset_ns: AtomicI64::new(0),
            pending_audio_offset_dirty: AtomicBool::new(false),
            pending_subtitle_offset_ns: AtomicI64::new(0),
            pending_subtitle_offset_dirty: AtomicBool::new(false),
            pending_pause_cmd: AtomicU8::new(PENDING_CMD_NONE),
            awaiting_initial_pause: AtomicBool::new(awaiting_initial_pause),
            pending_rate: Mutex::new(None),
            pending_initial_seek: None,
            pending_rebase: None,
            pending_through: None,
            buffers_by_item: parts.buffers_by_item,
            #[cfg(feature = "pipewire")]
            audio_shared: parts.audio_shared,
            #[cfg(feature = "pipewire")]
            capture_renderer: parts.capture_renderer,
            splice: parts.splice,
            scrub: ScrubMachine::new(),
            rebuffer: RebufferMachine::new(parts.rebuffer),
            drive_rebuffer: parts.drive_rebuffer,
            user_paused: AtomicBool::new(parts.start_paused),
            buffering_paused: AtomicBool::new(false),
            run_error: parts.run_error,
            run_finished: parts.run_finished,
            run_thread: Some(parts.run_thread),
            #[cfg(test)]
            next_seek_override: None,
            #[cfg(test)]
            pre_seek_hook: None,
        }
    }

    /// Opens a local media file with gapless-ready permanent output tails, bidirectional
    /// `PlaybackBuffer`s, EQ, and gain stages, then starts playback on a background thread.
    // Cold setup path, runs once per opened file.
    #[allow(clippy::disallowed_types)]
    pub fn open_file(path: &Path, config: PlayerConfig) -> Result<Self, PlayError> {
        Self::open_file_inner(
            path,
            config,
            #[cfg(test)]
            None,
        )
    }

    #[cfg(test)]
    #[cfg_attr(not(feature = "pipewire"), allow(dead_code))]
    #[allow(clippy::disallowed_types, clippy::disallowed_methods)]
    fn open_file_with_splice_setup<F>(
        path: &Path,
        config: PlayerConfig,
        setup: F,
    ) -> Result<Self, PlayError>
    where
        F: FnOnce(&Arc<Mutex<SpliceState>>),
    {
        Self::open_file_inner(path, config, Some(Box::new(setup)))
    }

    #[allow(clippy::disallowed_types, clippy::too_many_lines)]
    fn open_file_inner(
        path: &Path,
        config: PlayerConfig,
        #[cfg(test)] splice_setup: Option<SpliceSetupFn<'_>>,
    ) -> Result<Self, PlayError> {
        config.rebuffer.validate()?;
        let prepared = prepare_file(path, ItemId(1))?;
        let duration = (prepared.opened.duration_ns > 0)
            .then(|| Timestamp::from_nanos(prepared.opened.duration_ns));

        let mut pipeline = profluens_reactor::pipeline();
        if config.start_paused {
            pipeline.start_paused(true);
        }

        let has_video = pick_track(
            &prepared.opened.tracks,
            TrackKind::Video,
            config.tracks.video,
            config.use_hardware_decode,
            config.video_decoder_factory.as_ref(),
        )
        .is_some();
        let has_audio_track = pick_track(
            &prepared.opened.tracks,
            TrackKind::Audio,
            config.tracks.audio,
            config.use_hardware_decode,
            config.video_decoder_factory.as_ref(),
        )
        .is_some();
        let has_text = pick_track(
            &prepared.opened.tracks,
            TrackKind::Text,
            TrackChoice::Auto,
            config.use_hardware_decode,
            config.video_decoder_factory.as_ref(),
        )
        .is_some();

        let video_tail = if has_video {
            Some(build_video_tail_scaled(
                &mut pipeline,
                &config.sink,
                config.video_scale,
                config.hdr_tone_map,
            )?)
        } else {
            None
        };
        // Sound alone has no picture to wait for.
        let audio_tail = match (has_audio_track, has_video) {
            (true, true) => {
                build_file_audio_tail(&mut pipeline, &config.audio, config.eq, config.gain)?
            }
            (true, false) => {
                build_audio_tail(&mut pipeline, &config.audio, config.eq, config.gain)?
            }
            (false, _) => None,
        };
        let subtitle_tail = has_text.then(|| build_subtitle_tail(&mut pipeline));

        if video_tail.is_none() && audio_tail.is_none() {
            return Err(PlayError::NoPlayableTracks);
        }

        let audio_handles = AudioTailHandles::from_tail(audio_tail, &config);
        let (video_entry, video_vpp, video_sink, frame_slot, gpu_channel) = match video_tail {
            Some(tail) => (
                Some(tail.entry_id),
                tail.vpp_id,
                Some(tail.sink_id),
                Some(tail.frame_slot),
                tail.gpu_channel,
            ),
            None => (None, None, None, None, None),
        };
        let (subtitle_sink, cue_board) = match subtitle_tail {
            Some(tail) => (Some(tail.sink_id), Some(tail.cue_board)),
            None => (None, None),
        };

        let tails = TailIds {
            video_entry,
            video_vpp,
            video_sink,
            gpu_channel,
            audio_join: audio_handles.join_id,
            audio_stretch: audio_handles.stretch_id,
            audio_eq: audio_handles.eq_id,
            audio_gain: audio_handles.gain_id,
            audio_sink: audio_handles.sink_id,
            subtitle_sink,
        };
        let build_config = BranchBuildConfig {
            use_hardware_decode: config.use_hardware_decode,
            video_decoder_factory: config.video_decoder_factory,
            audio_sample_rate: config.audio_sample_rate,
            buffer_config: config.buffer_config,
            tracks: config.tracks,
        };

        let start_pts = item_start(&prepared.opened, false);
        let initial_tracks = prepared.tracks.clone();
        #[allow(clippy::disallowed_methods)]
        let empty_initial_elements = Vec::new();
        let timeline = GaplessTimeline::new(TimelineSegment {
            item_id: ItemId(1),
            base_pts: Timestamp::ZERO,
            start_pts,
            duration,
            tracks: initial_tracks,
            elements: empty_initial_elements,
        });
        let queued_next = match &config.initial_next {
            Some(next_path) => Some(prepare_file(next_path, ItemId(2))?),
            None => None,
        };
        let next_item_seq = if queued_next.is_some() { 3 } else { 2 };
        let initial_has_next = queued_next.is_some();

        #[allow(clippy::disallowed_methods)]
        let mut built_elements = Vec::with_capacity(10);
        let built = build_item_branches(
            &mut pipeline,
            prepared,
            &tails,
            &build_config,
            None,
            initial_has_next,
            Arc::clone(&timeline),
            Timestamp::ZERO,
            &mut built_elements,
        )?;
        let selected_tracks = built.selected_tracks;
        if let Some(board) = &cue_board {
            board.set_active_track(selected_tracks.subtitle);
        }
        timeline.register_segment(TimelineSegment {
            item_id: ItemId(1),
            base_pts: Timestamp::ZERO,
            start_pts,
            duration,
            tracks: built.tracks,
            elements: built.elements.clone(),
        });

        pipeline.preroll()?;
        let control = pipeline.control();
        let props = pipeline.prop_handle();
        let bus = pipeline.bus().clone();

        #[allow(clippy::disallowed_methods)]
        let buffers_by_item = Arc::new(Mutex::new(Vec::with_capacity(4)));
        push_item_buffers(&buffers_by_item, ItemId(1), built.item_buffers);

        let signal = SpliceSignal::new(Arc::clone(&control));
        let has_deferred_splice = Arc::new(AtomicBool::new(false));
        #[cfg(test)]
        let skip_driver_splice = Arc::new(AtomicBool::new(false));
        #[cfg(test)]
        let skip_driver_changing_once = Arc::new(AtomicBool::new(false));
        #[allow(clippy::disallowed_methods)]
        let pending_failed_errors = Vec::new();
        #[allow(clippy::disallowed_methods)]
        let failed_elements = Vec::new();
        let splice = Arc::new(Mutex::new(SpliceState {
            tails,
            build_config,
            control: Arc::clone(&control),
            timeline: Arc::clone(&timeline),
            active_item_id: ItemId(1),
            active_elements: built.elements,
            active_anchor: Arc::clone(&built.anchor),
            buffers_by_item: Arc::clone(&buffers_by_item),
            pending_splices: VecDeque::new(),
            queued_next,
            deferred_queued_next: None,
            has_deferred_splice: Arc::clone(&has_deferred_splice),
            pending_events: VecDeque::new(),
            pending_failed_errors,
            failed_elements,
            splice_in_edit: false,
            edit_cleared: false,
            pending_commit_anchor: None,
            signal: Some(Arc::clone(&signal)),
            next_item_seq,
            #[cfg(test)]
            pre_commit_hook: None,
            #[cfg(test)]
            post_commit_before_swap_hook: None,
            #[cfg(test)]
            last_splice_thread: None,
            #[cfg(test)]
            fail_next_splice_start: false,
            #[cfg(test)]
            hold_next_splice_start_ms: 0,
            #[cfg(test)]
            skip_driver_splice: Arc::clone(&skip_driver_splice),
            #[cfg(test)]
            skip_driver_changing_once: Arc::clone(&skip_driver_changing_once),
            #[cfg(test)]
            force_busy_on_item: None,
            #[cfg(test)]
            withhold_index: false,
        }));
        built.anchor.set_signal(Arc::clone(&signal));

        let weak_for_driver = Arc::downgrade(&splice);
        pipeline.set_driver_hook(move |pipe| {
            run_driver_hook(
                pipe,
                &weak_for_driver,
                &signal,
                &has_deferred_splice,
                #[cfg(test)]
                &skip_driver_splice,
                #[cfg(test)]
                &skip_driver_changing_once,
            );
        });

        let weak_for_hook = Arc::downgrade(&splice);
        pipeline.set_change_hook(move |change_id, succeeded| {
            if let Some(splice_arc) = weak_for_hook.upgrade() {
                settle_pending_change(&splice_arc, change_id, succeeded);
            }
        });

        #[cfg(test)]
        if let Some(setup) = splice_setup {
            setup(&splice);
        }

        let (run_thread, run_error, run_finished) = spawn_run_thread(pipeline)?;
        let rebuffer_cfg =
            config.rebuffer.clamped_for_buffer_ms(config.buffer_config.max_ahead_ns / 1_000_000);

        Ok(Self::from_parts(PlayerParts {
            control,
            props,
            bus,
            timeline,
            selected_tracks,
            frame_slot,
            video_vpp_element: video_vpp,
            cue_board,
            eq_handle: audio_handles.eq_handle,
            gain_element: audio_handles.gain_id,
            audio_sink_element: audio_handles.sink_id,
            subtitle_sink_element: subtitle_sink,
            buffers_by_item,
            #[cfg(feature = "pipewire")]
            audio_shared: audio_handles.shared,
            #[cfg(feature = "pipewire")]
            capture_renderer: audio_handles.capture_renderer,
            splice: Some(splice),
            rebuffer: rebuffer_cfg,
            drive_rebuffer: config.enable_rebuffer,
            start_paused: config.start_paused,
            run_error,
            run_finished,
            run_thread,
        }))
    }

    /// Launches a caller-constructed pipeline (for network, HLS, DASH, RAOP, or AirPlay sources).
    pub fn start_pipeline(pipeline: Pipeline, handles: CustomHandles) -> Result<Self, PlayError> {
        let drive_rebuffer = handles.video_buffer.is_some() || handles.audio_buffer.is_some();
        Self::start_pipeline_with_scope(pipeline, handles, BranchScope::new([], []), drive_rebuffer)
    }

    /// Launches a caller-constructed pipeline with an explicit local-seek `branch_scope`
    /// and rebuffer-loop toggle.
    pub fn start_pipeline_with_scope(
        mut pipeline: Pipeline,
        handles: CustomHandles,
        branch_scope: Arc<BranchScope>,
        drive_rebuffer: bool,
    ) -> Result<Self, PlayError> {
        handles.rebuffer.validate()?;
        pipeline.preroll()?;
        let control = pipeline.control();
        let initial_paused = pipeline.is_initial_paused() || control.is_paused();
        let props = pipeline.prop_handle();
        let bus = pipeline.bus().clone();
        #[allow(clippy::disallowed_methods)]
        let empty_elements = Vec::new();
        let timeline = GaplessTimeline::new(TimelineSegment {
            item_id: ItemId(1),
            base_pts: Timestamp::ZERO,
            start_pts: Timestamp::ZERO,
            duration: handles.duration,
            tracks: handles.tracks,
            elements: empty_elements,
        });
        #[allow(clippy::disallowed_methods)]
        let buffers_by_item = Arc::new(Mutex::new(Vec::with_capacity(2)));
        push_item_buffers(
            &buffers_by_item,
            ItemId(1),
            ItemBuffers { video: handles.video_buffer, audio: handles.audio_buffer, branch_scope },
        );
        let (run_thread, run_error, run_finished) = spawn_run_thread(pipeline)?;

        Ok(Self::from_parts(PlayerParts {
            control,
            props,
            bus,
            timeline,
            selected_tracks: SelectedTracks::default(),
            frame_slot: handles.frame_slot,
            video_vpp_element: None,
            cue_board: handles.cue_board,
            eq_handle: handles.eq_handle,
            gain_element: handles.gain_element,
            audio_sink_element: handles.audio_sink_element,
            subtitle_sink_element: handles.subtitle_sink_element,
            buffers_by_item,
            #[cfg(feature = "pipewire")]
            audio_shared: handles.audio_shared,
            #[cfg(feature = "pipewire")]
            capture_renderer: handles.capture_renderer,
            splice: None,
            rebuffer: handles.rebuffer,
            drive_rebuffer,
            start_paused: initial_paused,
            run_error,
            run_finished,
            run_thread,
        }))
    }

    /// Pre-opens `path` and queues it for sample-continuous gapless playback behind the current
    /// item. When called while a splice edit is in flight, the item is stashed for the incoming
    /// item. If a seek cancels that splice, the stashed item replaces the cancelled next item via
    /// `PlayerEvent::QueueReplaced`.
    pub fn queue_next_file(&self, path: &Path) -> Result<ItemId, PlayError> {
        let Some(splice_arc) = &self.splice else {
            return Err(PlayError::GaplessUnsupported);
        };
        let mut prepared = prepare_file(path, ItemId(0))?;
        let mut state = splice_arc.lock().unwrap_or_else(|err| err.into_inner());
        if state.splice_in_edit {
            // Stash queue request while a splice edit is in flight and arm the incoming anchor
            // atomically if commit_at is already running. Reject with TooLate when the incoming
            // anchor already reached EOS (A-N5, A7-N4).
            let replaced_old = state.deferred_queued_next.as_ref().map(|prev| prev.item_id);
            if let Some(incoming_anchor) = &state.pending_commit_anchor {
                if replaced_old.is_some() {
                    if incoming_anchor.is_ended() || incoming_anchor.is_retired() {
                        return Err(PlayError::TooLate);
                    }
                } else if !incoming_anchor.try_mark_has_next() {
                    return Err(PlayError::TooLate);
                }
            }
            let item_id = ItemId(state.next_item_seq);
            state.next_item_seq = state.next_item_seq.saturating_add(1);
            prepared.item_id = item_id;
            state.deferred_queued_next = Some(prepared);
            if let Some(old_id) = replaced_old {
                state
                    .pending_events
                    .push_back(PlayerEvent::QueueReplaced { old: old_id, new: item_id });
            }
            return Ok(item_id);
        }
        let replaced_old = if let Some(prev) = &state.queued_next {
            if state.active_anchor.is_ended() || state.active_anchor.is_retired() {
                return Err(PlayError::TooLate);
            }
            Some(prev.item_id)
        } else if !state.active_anchor.try_mark_has_next() {
            return Err(PlayError::TooLate);
        } else {
            None
        };
        let item_id = ItemId(state.next_item_seq);
        state.next_item_seq = state.next_item_seq.saturating_add(1);
        prepared.item_id = item_id;
        state.queued_next = Some(prepared);
        if let Some(old_id) = replaced_old {
            state
                .pending_events
                .push_back(PlayerEvent::QueueReplaced { old: old_id, new: item_id });
        }
        Ok(item_id)
    }

    /// Cancels an unstarted queued next item without disturbing any already-committed splice.
    pub fn clear_next(&self) {
        let Some(splice_arc) = &self.splice else {
            return;
        };
        let control = {
            let mut guard = splice_arc.lock().unwrap_or_else(|err| err.into_inner());
            guard.queued_next = None;
            guard.deferred_queued_next = None;
            guard.edit_cleared = guard.splice_in_edit;
            guard.clear_deferred_splice();
            guard.active_anchor.clear_has_next();
            if let Some(incoming_anchor) = &guard.pending_commit_anchor {
                incoming_anchor.clear_has_next();
                incoming_anchor.release_hold();
            }
            if !guard.splice_in_edit {
                guard.active_anchor.release_hold();
            }
            Arc::clone(&guard.control)
        };
        control.wake();
    }

    fn send_pause_command(&self, pause: bool) {
        if self.awaiting_initial_pause.load(Ordering::Acquire) {
            if self.control.is_paused() {
                self.awaiting_initial_pause.store(false, Ordering::Release);
            } else if !pause {
                // Before begin_run applies start_paused, Resume sees !is_paused() and returns
                // Redundant, so park Resume until begin_run flips paused true.
                self.pending_pause_cmd.store(PENDING_CMD_RESUME, Ordering::Release);
                return;
            }
        }
        let cmd = if pause { Request::Pause } else { Request::Resume };
        match self.control.append(cmd) {
            Ok(_) | Err(CommandError::Redundant) => {
                self.pending_pause_cmd.store(PENDING_CMD_NONE, Ordering::Release);
            }
            Err(CommandError::NotRunning | CommandError::Full) => {
                self.pending_pause_cmd.store(
                    if pause { PENDING_CMD_PAUSE } else { PENDING_CMD_RESUME },
                    Ordering::Release,
                );
            }
            Err(_) => {
                self.pending_pause_cmd.store(PENDING_CMD_NONE, Ordering::Release);
            }
        }
    }

    /// Resumes playback. If the command log is full, audio unpauses immediately while the
    /// core resume command is retried on the next `poll_event`.
    pub fn play(&self) {
        self.user_paused.store(false, Ordering::Release);
        if !self.buffering_paused.load(Ordering::Acquire) {
            #[cfg(feature = "pipewire")]
            if let Some(shared) = &self.audio_shared {
                shared.set_paused(false);
            }
            self.send_pause_command(false);
        }
    }

    /// Pauses playback. If the command log is full, audio mutes immediately while the
    /// core pause command (video and clock) is retried on the next `poll_event`.
    pub fn pause(&self) {
        self.user_paused.store(true, Ordering::Release);
        #[cfg(feature = "pipewire")]
        if let Some(shared) = &self.audio_shared {
            shared.set_paused(true);
        }
        self.send_pause_command(true);
    }

    /// Toggles pause state. Uses the same non-blocking command retry behavior as `play` and
    /// `pause`. For custom pipelines opened with `start_pipeline`, derives the target state from
    /// `control.is_paused()` so pauses applied through an app-retained `Control` flip in one call.
    pub fn toggle_pause(&self) -> bool {
        let now_paused = if self.splice.is_none()
            && !self.buffering_paused.load(Ordering::Acquire)
            && !self.awaiting_initial_pause.load(Ordering::Acquire)
            && self.pending_pause_cmd.load(Ordering::Acquire) == PENDING_CMD_NONE
        {
            let next_paused = !self.control.is_paused();
            self.user_paused.store(next_paused, Ordering::Release);
            next_paused
        } else {
            !self.user_paused.fetch_xor(true, Ordering::AcqRel)
        };
        if now_paused {
            #[cfg(feature = "pipewire")]
            if let Some(shared) = &self.audio_shared {
                shared.set_paused(true);
            }
            self.send_pause_command(true);
        } else if !self.buffering_paused.load(Ordering::Acquire) {
            #[cfg(feature = "pipewire")]
            if let Some(shared) = &self.audio_shared {
                shared.set_paused(false);
            }
            self.send_pause_command(false);
        }
        now_paused
    }

    pub fn stop(&mut self) {
        self.pending_through = None;
        if let Some(splice_arc) = &self.splice {
            let mut guard = splice_arc.lock().unwrap_or_else(|err| err.into_inner());
            guard.queued_next = None;
            guard.deferred_queued_next = None;
            guard.clear_deferred_splice();
            guard.active_anchor.retire();
            guard.active_anchor.release_hold();
            while let Some(pending) = guard.pending_splices.pop_front() {
                pending.old_anchor.retire();
                pending.old_anchor.release_hold();
            }
        }
        self.control.stop();
        if let Some(handle) = self.run_thread.take()
            && handle.join().is_err()
        {
            let mut guard = self.run_error.lock().unwrap_or_else(|err| err.into_inner());
            guard.get_or_insert(PlayError::RunPanicked);
            self.run_finished.store(true, Ordering::Release);
        }
    }

    pub fn seek(&mut self, target: Timestamp, mode: SeekMode) -> Result<SeekStatus, PlayError> {
        self.pending_through = None;
        self.rebuffer.reset_for_seek();
        let snap = match mode {
            SeekMode::Key => SeekSnap::KeyPreview,
            SeekMode::Keyframe => SeekSnap::SnapBefore,
            SeekMode::Preview => SeekSnap::Preview,
            SeekMode::Accurate => SeekSnap::Accurate,
        };
        let Some(dispatch) = self.scrub.request(target, snap, SeekKind::Source) else {
            return Ok(SeekStatus::Coalesced);
        };
        match self.dispatch_source_seek(dispatch) {
            Ok(status) => Ok(status),
            Err(err) => {
                self.scrub.on_dispatch_failed();
                Err(err)
            }
        }
    }

    /// Smart seek using `PlaybackBuffer` backward/forward RAM history before falling back
    /// to a full source seek. All requests route through `ScrubMachine` so rapid drags stay
    /// coalesced and never collide with in-flight flushes.
    pub fn seek_smart(
        &mut self,
        target: Timestamp,
        snap: SeekSnap,
    ) -> Result<SmartSeekOutcome, PlayError> {
        let Some(dispatch) = self.scrub.request(target, snap, SeekKind::Smart) else {
            return Ok(SmartSeekOutcome::Coalesced { target_pts: target });
        };
        self.execute_smart_dispatch(dispatch, None)
    }

    fn check_splice_gate(&self, item_id: ItemId) -> SpliceSeekGate {
        let Some(splice_arc) = &self.splice else {
            return SpliceSeekGate::Ready;
        };
        let guard = splice_arc.lock().unwrap_or_else(|err| err.into_inner());
        if guard.splice_in_edit {
            SpliceSeekGate::InEdit
        } else if !guard.pending_splices.is_empty() || guard.active_item_id != item_id {
            SpliceSeekGate::CommittedAhead
        } else {
            SpliceSeekGate::Ready
        }
    }

    fn has_pending_splice(&self) -> bool {
        let Some(splice_arc) = &self.splice else {
            return false;
        };
        let guard = splice_arc.lock().unwrap_or_else(|err| err.into_inner());
        !guard.pending_splices.is_empty()
    }

    fn is_failed_splice_element(&self, element: ElementId) -> bool {
        let Some(splice_arc) = &self.splice else {
            return false;
        };
        let guard = splice_arc.lock().unwrap_or_else(|err| err.into_inner());
        guard.failed_elements.contains(&element)
    }

    #[allow(clippy::too_many_lines)]
    fn execute_smart_dispatch(
        &mut self,
        dispatch: SeekDispatch,
        cached_ctx: Option<CachedSeekContext>,
    ) -> Result<SmartSeekOutcome, PlayError> {
        self.apply_pending_rebase();
        self.rebuffer.reset_for_seek();
        let target = dispatch.target;
        let snap = dispatch.snap;
        let (item_id, position_pts, shown_pts, line, frame_ns, maybe_bufs, cached_video_keys) =
            match cached_ctx {
                Some(ctx) => (
                    ctx.item_id,
                    ctx.position_pts,
                    ctx.shown_pts,
                    ctx.line,
                    ctx.frame_ns,
                    ctx.item_bufs,
                    ctx.video_keys,
                ),
                None => {
                    let (resolved_id, pos, line, frame) = self.current_seek_timeline();
                    let shown = self.shown_pts_on(line).unwrap_or(pos);
                    let bufs = lookup_item_buffers(&self.buffers_by_item, resolved_id);
                    (resolved_id, pos, shown, line, frame, bufs, None)
                }
            };

        // Route the seeks of an item moved on the timeline through SourceSeek so decoders rebase
        // cleanly onto its own stamps (NF1).
        if line.is_moved() {
            self.pending_through = None;
            let source_dispatch = SeekDispatch { target, snap, kind: SeekKind::Source };
            return match self.dispatch_source_seek(source_dispatch) {
                Ok(SeekStatus::Deferred) => Ok(SmartSeekOutcome::Deferred { target_pts: target }),
                Ok(_) => Ok(SmartSeekOutcome::Planned(SkipPlan::SourceSeek {
                    target_pts: target,
                    mode: snap.to_core_mode(),
                })),
                Err(err) => {
                    self.scrub.on_dispatch_failed();
                    Err(err)
                }
            };
        }

        let item_bufs = maybe_bufs.unwrap_or_default();
        let mut effective_position_pts = position_pts;
        if let Some((active_item, active_land)) = self.pending_through {
            let still_advancing = active_item == item_id
                && item_bufs.video.is_some()
                && (shown_pts.is_none() || shown_pts < active_land);
            if !still_advancing || target < active_land {
                self.pending_through = None;
            } else if snap.is_exact() && target == active_land {
                return self.handle_already_shown(item_id, dispatch, active_land);
            } else if snap.is_exact() && target > active_land && item_bufs.audio.is_none() {
                effective_position_pts = position_pts.min(active_land);
            }
        }

        let video_keys = match cached_video_keys {
            Some(keys) => keys,
            None => item_bufs
                .video
                .as_ref()
                .map_or_else(BufferKeys::default, |handle| handle.query_keys(target)),
        };
        let audio_keys = item_bufs
            .audio
            .as_ref()
            .map_or_else(BufferKeys::default, |handle| handle.query_keys(target));

        let input = SkipInput {
            position_pts: effective_position_pts,
            shown_pts,
            target_pts: target,
            frame_ns,
            snap,
            still: self.is_paused(),
            has_video: item_bufs.video.is_some(),
            has_audio: item_bufs.audio.is_some(),
            video_keys,
            audio_keys,
        };
        let plan = plan_skip(&input, &self.rebuffer);

        match plan {
            SkipPlan::AlreadyShown { land_pts } => {
                return self.handle_already_shown(item_id, dispatch, land_pts);
            }
            SkipPlan::LocalThrough { land_pts } => {
                let pipeline_land = line.to_pipeline(land_pts);
                let append_outcome = self.with_local_seek_guard(item_id, || {
                    self.control.append(Request::SkipTo { to_time: pipeline_land })
                });
                match append_outcome {
                    LocalPost::DeferredByEdit => {
                        self.pending_initial_seek = Some(dispatch);
                        self.scrub.mark_immediate_done();
                        return Ok(SmartSeekOutcome::Deferred { target_pts: target });
                    }
                    LocalPost::SpliceCommitted => {
                        self.pending_through = None;
                        let source_dispatch = SeekDispatch { target, snap, kind: SeekKind::Source };
                        return match self.dispatch_source_seek(source_dispatch) {
                            Ok(SeekStatus::Deferred) => {
                                Ok(SmartSeekOutcome::Deferred { target_pts: target })
                            }
                            Ok(_) => Ok(SmartSeekOutcome::Planned(SkipPlan::SourceSeek {
                                target_pts: target,
                                mode: snap.to_core_mode(),
                            })),
                            Err(err) => {
                                self.scrub.on_dispatch_failed();
                                Err(err)
                            }
                        };
                    }
                    LocalPost::Posted(Ok(_)) => {
                        self.pending_initial_seek = None;
                        if item_bufs.video.is_some() {
                            self.pending_through = Some((item_id, land_pts));
                        }
                        self.scrub.mark_immediate_done();
                    }
                    LocalPost::Posted(Err(CommandError::NotRunning)) => {
                        self.pending_initial_seek = Some(dispatch);
                        self.scrub.mark_immediate_done();
                        return Ok(SmartSeekOutcome::Deferred { target_pts: target });
                    }
                    LocalPost::Posted(Err(err)) => {
                        self.scrub.on_dispatch_failed();
                        return Err(PlayError::Command(err));
                    }
                }
            }
            SkipPlan::LocalBack { cut_pts, land_pts }
            | SkipPlan::LocalCut { cut_pts, land_pts } => {
                self.pending_through = None;
                return self.execute_local_cut_seek(
                    item_id, dispatch, plan, &item_bufs, audio_keys, line, cut_pts, land_pts,
                );
            }
            SkipPlan::SourceSeek { target_pts, .. } => {
                self.pending_through = None;
                let source_dispatch =
                    SeekDispatch { target: target_pts, snap, kind: SeekKind::Source };
                return match self.dispatch_source_seek(source_dispatch) {
                    Ok(SeekStatus::Deferred) => Ok(SmartSeekOutcome::Deferred { target_pts }),
                    Ok(_) => Ok(SmartSeekOutcome::Planned(plan)),
                    Err(err) => {
                        self.scrub.on_dispatch_failed();
                        Err(err)
                    }
                };
            }
        }
        Ok(SmartSeekOutcome::Planned(plan))
    }

    fn handle_already_shown(
        &mut self,
        item_id: ItemId,
        dispatch: SeekDispatch,
        land_pts: Timestamp,
    ) -> Result<SmartSeekOutcome, PlayError> {
        let target = dispatch.target;
        let snap = dispatch.snap;
        match self.check_splice_gate(item_id) {
            SpliceSeekGate::InEdit => {
                self.pending_initial_seek = Some(dispatch);
                self.scrub.mark_immediate_done();
                return Ok(SmartSeekOutcome::Deferred { target_pts: target });
            }
            SpliceSeekGate::CommittedAhead => {
                self.pending_through = None;
                let source_dispatch = SeekDispatch { target, snap, kind: SeekKind::Source };
                return match self.dispatch_source_seek(source_dispatch) {
                    Ok(SeekStatus::Deferred) => {
                        Ok(SmartSeekOutcome::Deferred { target_pts: target })
                    }
                    Ok(_) => Ok(SmartSeekOutcome::Planned(SkipPlan::SourceSeek {
                        target_pts: target,
                        mode: snap.to_core_mode(),
                    })),
                    Err(err) => {
                        self.scrub.on_dispatch_failed();
                        Err(err)
                    }
                };
            }
            SpliceSeekGate::Ready => {}
        }
        self.pending_initial_seek = None;
        self.scrub.mark_immediate_done();
        Ok(SmartSeekOutcome::Planned(SkipPlan::AlreadyShown { land_pts }))
    }

    fn with_local_seek_guard<T>(
        &self,
        item_id: ItemId,
        post: impl FnOnce() -> Result<T, CommandError>,
    ) -> LocalPost<T> {
        let Some(splice_arc) = &self.splice else {
            return LocalPost::Posted(post());
        };
        let guard = splice_arc.lock().unwrap_or_else(|err| err.into_inner());
        if guard.splice_in_edit {
            return LocalPost::DeferredByEdit;
        }
        if !guard.pending_splices.is_empty() || guard.active_item_id != item_id {
            return LocalPost::SpliceCommitted;
        }
        // Hold splice lock across posting so a commit cannot interleave with local flush (R3-9,
        // PL-P17).
        LocalPost::Posted(post())
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn execute_local_cut_seek(
        &mut self,
        item_id: ItemId,
        dispatch: SeekDispatch,
        plan: SkipPlan,
        item_bufs: &ItemBuffers,
        audio_keys_at_target: BufferKeys,
        line: ItemLine,
        cut_pts: Timestamp,
        land_pts: Timestamp,
    ) -> Result<SmartSeekOutcome, PlayError> {
        let audio_cut = if let Some(handle) = &item_bufs.audio {
            // Reuse audio_keys queried at target when land_pts == target (PL-P17).
            let at_land = if land_pts == dispatch.target {
                audio_keys_at_target
            } else {
                handle.query_keys(land_pts)
            };
            let cut = match (at_land.kept_by_pts.is_some(), at_land.ahead_by_pts.is_some()) {
                (true, true) => at_land.kept_by_pts.max(at_land.ahead_by_pts),
                (true, false) => at_land.kept_by_pts,
                (false, true) => at_land.ahead_by_pts,
                (false, false) => Timestamp::NONE,
            };
            if cut.is_none() || cut > land_pts {
                // Audio keys no longer cover land_pts, fall back cleanly to source seek.
                let fallback_snap = if dispatch.snap == SeekSnap::Preview {
                    SeekSnap::Preview
                } else {
                    SeekSnap::Accurate
                };
                let fallback =
                    SeekDispatch { target: land_pts, snap: fallback_snap, kind: SeekKind::Source };
                return match self.dispatch_source_seek(fallback) {
                    Ok(SeekStatus::Deferred) => {
                        Ok(SmartSeekOutcome::Deferred { target_pts: land_pts })
                    }
                    Ok(_) => Ok(SmartSeekOutcome::Planned(SkipPlan::SourceSeek {
                        target_pts: land_pts,
                        mode: fallback_snap.to_core_mode(),
                    })),
                    Err(err) => {
                        self.scrub.on_dispatch_failed();
                        Err(err)
                    }
                };
            }
            Some(cut)
        } else {
            None
        };

        let pipeline_land = line.to_pipeline(land_pts);
        let arm_buffers = || {
            if let Some(handle) = &item_bufs.video {
                handle.request_local_seek_for(cut_pts, land_pts, pipeline_land);
            }
            if let (Some(handle), Some(cut)) = (&item_bufs.audio, audio_cut) {
                handle.request_local_seek_for(cut, land_pts, pipeline_land);
            }
        };
        let cancel_pending = || {
            if let Some(handle) = &item_bufs.video {
                handle.cancel_pending_seek();
            }
            if let Some(handle) = &item_bufs.audio {
                handle.cancel_pending_seek();
            }
        };

        if !item_bufs.branch_scope.pivots().is_empty() {
            let outcome = self.with_local_seek_guard(item_id, || {
                arm_buffers();
                self.control.branch_flush_scope(pipeline_land, Arc::clone(&item_bufs.branch_scope))
            });
            match outcome {
                LocalPost::DeferredByEdit => {
                    self.pending_initial_seek = Some(dispatch);
                    self.scrub.mark_immediate_done();
                    return Ok(SmartSeekOutcome::Deferred { target_pts: dispatch.target });
                }
                LocalPost::SpliceCommitted => {
                    let source_dispatch = SeekDispatch {
                        target: dispatch.target,
                        snap: dispatch.snap,
                        kind: SeekKind::Source,
                    };
                    return match self.dispatch_source_seek(source_dispatch) {
                        Ok(SeekStatus::Deferred) => {
                            Ok(SmartSeekOutcome::Deferred { target_pts: dispatch.target })
                        }
                        Ok(_) => Ok(SmartSeekOutcome::Planned(SkipPlan::SourceSeek {
                            target_pts: dispatch.target,
                            mode: dispatch.snap.to_core_mode(),
                        })),
                        Err(err) => {
                            self.scrub.on_dispatch_failed();
                            Err(err)
                        }
                    };
                }
                LocalPost::Posted(Ok(_)) => {
                    self.pending_initial_seek = None;
                    let seek_gen = self.control.seek_gen();
                    self.scrub.mark_dispatched(dispatch, seek_gen);
                }
                LocalPost::Posted(Err(CommandError::NotRunning)) => {
                    cancel_pending();
                    self.pending_initial_seek = Some(dispatch);
                    self.scrub.mark_immediate_done();
                    return Ok(SmartSeekOutcome::Deferred { target_pts: dispatch.target });
                }
                LocalPost::Posted(Err(err)) => {
                    cancel_pending();
                    self.scrub.on_dispatch_failed();
                    return Err(PlayError::Command(err));
                }
            }
        } else {
            let outcome = self.with_local_seek_guard(item_id, || {
                arm_buffers();
                self.control.append(Request::SkipTo { to_time: pipeline_land })
            });
            match outcome {
                LocalPost::DeferredByEdit => {
                    self.pending_initial_seek = Some(dispatch);
                    self.scrub.mark_immediate_done();
                    return Ok(SmartSeekOutcome::Deferred { target_pts: dispatch.target });
                }
                LocalPost::SpliceCommitted => {
                    let source_dispatch = SeekDispatch {
                        target: dispatch.target,
                        snap: dispatch.snap,
                        kind: SeekKind::Source,
                    };
                    return match self.dispatch_source_seek(source_dispatch) {
                        Ok(SeekStatus::Deferred) => {
                            Ok(SmartSeekOutcome::Deferred { target_pts: dispatch.target })
                        }
                        Ok(_) => Ok(SmartSeekOutcome::Planned(SkipPlan::SourceSeek {
                            target_pts: dispatch.target,
                            mode: dispatch.snap.to_core_mode(),
                        })),
                        Err(err) => {
                            self.scrub.on_dispatch_failed();
                            Err(err)
                        }
                    };
                }
                LocalPost::Posted(Ok(_)) => {
                    self.pending_initial_seek = None;
                    self.control.wake();
                    self.scrub.mark_immediate_done();
                }
                LocalPost::Posted(Err(CommandError::NotRunning)) => {
                    cancel_pending();
                    self.pending_initial_seek = Some(dispatch);
                    self.scrub.mark_immediate_done();
                    return Ok(SmartSeekOutcome::Deferred { target_pts: dispatch.target });
                }
                LocalPost::Posted(Err(err)) => {
                    cancel_pending();
                    self.scrub.on_dispatch_failed();
                    return Err(PlayError::Command(err));
                }
            }
        }
        Ok(SmartSeekOutcome::Planned(plan))
    }

    /// Adaptive scrub gesture using fine (`Accurate`) seeking within one keyframe interval
    /// of the displayed frame and coarse (`KeyPreview`) seeking for larger timeline jumps.
    /// Call [`scrub_end`](Self::scrub_end) when the drag is released so any `KeyPreview`
    /// still seek finishes with an accurate seek.
    pub fn scrub_to(&mut self, target: Timestamp) -> Result<SmartSeekOutcome, PlayError> {
        self.apply_pending_rebase();
        let (item_id, position_pts, line, frame_ns) = self.current_seek_timeline();
        let maybe_bufs = lookup_item_buffers(&self.buffers_by_item, item_id);
        // Query video keys once to obtain both key_spacing_ns and keyframe bounds (PL-P17).
        let video_keys = maybe_bufs
            .as_ref()
            .and_then(|bufs| bufs.video.as_ref())
            .map(|handle| handle.query_keys(target));
        let key_spacing_ns = video_keys.map_or(0, |keys| keys.snapshot.key_spacing_ns);
        let shown_pts = self.shown_pts_on(line).unwrap_or(position_pts);
        let snap = if should_scrub_exact(target, shown_pts, key_spacing_ns) {
            SeekSnap::Accurate
        } else {
            SeekSnap::KeyPreview
        };
        let Some(dispatch) = self.scrub.request(target, snap, SeekKind::Smart) else {
            return Ok(SmartSeekOutcome::Coalesced { target_pts: target });
        };
        self.execute_smart_dispatch(
            dispatch,
            Some(CachedSeekContext {
                item_id,
                position_pts,
                shown_pts,
                line,
                frame_ns,
                item_bufs: maybe_bufs,
                video_keys,
            }),
        )
    }

    /// Completes a scrub drag. If the last drag seek was a coarse `KeyPreview` still seek,
    /// dispatches an `Accurate` seek to that target so audio and continuous playback resume.
    pub fn scrub_end(&mut self) -> Result<Option<SmartSeekOutcome>, PlayError> {
        let Some(target) = self.scrub.finish_scrub() else {
            return Ok(None);
        };
        self.seek_smart(target, SeekSnap::Accurate).map(Some)
    }

    pub fn set_volume(&self, volume: f32) {
        #[cfg(feature = "pipewire")]
        if let Some(shared) = &self.audio_shared {
            shared.set_volume(volume);
        }
        #[cfg(not(feature = "pipewire"))]
        let _ = volume;
    }

    pub fn set_muted(&self, muted: bool) {
        #[cfg(feature = "pipewire")]
        if let Some(shared) = &self.audio_shared {
            shared.set_muted(muted);
        }
        #[cfg(not(feature = "pipewire"))]
        let _ = muted;
    }

    /// Updates the live parametric EQ without pausing or glitching playback.
    pub fn set_eq(&self, params: EqParams) {
        if let Some(handle) = &self.eq_handle {
            handle.set_params(params);
        }
    }

    pub fn eq_params(&self) -> EqParams {
        self.eq_handle.as_ref().map_or_else(EqParams::default, EqHandle::params)
    }

    /// Updates the VA-API VPP HQ scaler target size live without restarting playback.
    pub fn set_video_size(&self, width: u32, height: u32) -> Result<(), PlayError> {
        let Some(vpp_id) = self.video_vpp_element else {
            return Ok(());
        };
        let clamped_w = (width & !1).max(2);
        let clamped_h = (height & !1).max(2);
        self.props.set(vpp_id, "max-width", Value::Int(i64::from(clamped_w)))?;
        self.props.set(vpp_id, "max-height", Value::Int(i64::from(clamped_h)))?;
        Ok(())
    }

    /// Toggles VA-API HDR-to-SDR tone mapping live without restarting playback.
    pub fn set_hdr_tone_map(&self, enabled: bool) -> Result<(), PlayError> {
        let Some(vpp_id) = self.video_vpp_element else {
            return Ok(());
        };
        self.props.set(vpp_id, "tone-map", Value::Int(i64::from(enabled)))?;
        Ok(())
    }

    /// Updates linear track gain (for ReplayGain or loudness normalization) via ramped `AudioGain`.
    pub fn set_gain(&self, linear_gain: f32) -> Result<(), PlayError> {
        if !linear_gain.is_finite() || linear_gain < 0.0 {
            return Err(PlayError::InvalidGain(linear_gain));
        }
        let Some(gain_id) = self.gain_element else {
            return Ok(());
        };
        let clamped = linear_gain.clamp(GAIN_MIN, GAIN_MAX);
        let scaled = (clamped * GAIN_SCALE as f32).round() as i32;
        self.props.set(gain_id, "gain", Value::Rat(scaled, GAIN_SCALE))?;
        Ok(())
    }

    /// Shifts audio presentation relative to video in nanoseconds (positive delays audio).
    pub fn set_audio_offset_ns(&self, offset_ns: i64) -> Result<(), PlayError> {
        let Some(sink_id) = self.audio_sink_element else {
            return Ok(());
        };
        match self.control.append(Request::SetOffset { element: sink_id, by: offset_ns }) {
            Ok(_) => {
                self.pending_audio_offset_dirty.store(false, Ordering::Release);
                Ok(())
            }
            Err(CommandError::NotRunning) => {
                self.pending_audio_offset_ns.store(offset_ns, Ordering::Release);
                self.pending_audio_offset_dirty.store(true, Ordering::Release);
                Ok(())
            }
            Err(err) => Err(PlayError::Command(err)),
        }
    }

    /// Shifts subtitle presentation relative to video in nanoseconds (positive delays cues).
    pub fn set_subtitle_offset_ns(&self, offset_ns: i64) -> Result<(), PlayError> {
        let Some(sink_id) = self.subtitle_sink_element else {
            return Ok(());
        };
        match self.control.append(Request::SetOffset { element: sink_id, by: offset_ns }) {
            Ok(_) => {
                self.pending_subtitle_offset_dirty.store(false, Ordering::Release);
                Ok(())
            }
            Err(CommandError::NotRunning) => {
                self.pending_subtitle_offset_ns.store(offset_ns, Ordering::Release);
                self.pending_subtitle_offset_dirty.store(true, Ordering::Release);
                Ok(())
            }
            Err(err) => Err(PlayError::Command(err)),
        }
    }

    pub fn set_speed(&self, speed: f64) -> Result<(), PlayError> {
        if !speed.is_finite() || speed <= 0.0 {
            return Err(PlayError::InvalidRate(speed));
        }
        let scaled = (speed * 1000.0).round() as i64;
        let rate = Rate::new(scaled, 1000).map_err(|_| PlayError::InvalidRate(speed))?;
        match self.control.append(Request::SetRate { rate }) {
            Ok(_) | Err(CommandError::Redundant) => {
                *self.pending_rate.lock().unwrap_or_else(|err| err.into_inner()) = None;
                Ok(())
            }
            Err(CommandError::NotRunning) => {
                *self.pending_rate.lock().unwrap_or_else(|err| err.into_inner()) = Some(rate);
                Ok(())
            }
            Err(err) => Err(PlayError::Command(err)),
        }
    }

    pub fn buffer_stats(&self) -> BufferStats {
        let item_id = self.current_item();
        let Some(bufs) = lookup_item_buffers(&self.buffers_by_item, item_id) else {
            return BufferStats::default();
        };
        BufferStats {
            video: bufs.video.as_ref().map(PlaybackBufferHandle::snapshot),
            audio: bufs.audio.as_ref().map(PlaybackBufferHandle::snapshot),
        }
    }

    fn current_seek_timeline(&self) -> (ItemId, Timestamp, ItemLine, u64) {
        self.timeline.resolve_with_line(self.control.position()).unwrap_or((
            self.announced_item,
            Timestamp::ZERO,
            ItemLine::OWN,
            0,
        ))
    }

    fn current_item_and_position(&self) -> (ItemId, Timestamp) {
        self.timeline
            .resolve(self.control.position())
            .map_or((self.announced_item, Timestamp::ZERO), |(item_id, pos, _)| (item_id, pos))
    }

    pub fn current_item(&self) -> ItemId {
        self.current_item_and_position().0
    }

    pub fn position(&self) -> Timestamp {
        self.current_item_and_position().1
    }

    fn shown_pts_on(&self, line: ItemLine) -> Option<Timestamp> {
        let slot = self.frame_slot.as_ref()?;
        let raw = slot.last_presented_pts();
        if raw.is_none() {
            return None;
        }
        (raw >= line.base).then(|| line.to_item(raw))
    }

    fn shown_pts_for(&self, item_id: ItemId) -> Option<Timestamp> {
        self.shown_pts_on(self.timeline.line_of(item_id))
    }

    /// Item-relative timestamp of the last presented video frame, if any.
    pub fn shown_pts(&self) -> Option<Timestamp> {
        self.shown_pts_for(self.current_item())
    }

    /// Returns subtitle cues active at the current pipeline presentation position.
    #[allow(clippy::disallowed_methods)]
    pub fn active_cues(&self) -> Vec<ActiveCue> {
        let mut out = Vec::new();
        self.fill_active_cues(&mut out);
        out
    }

    /// Fills `out` with subtitle cues active at the current pipeline position without allocating
    /// a new `Vec`.
    pub fn fill_active_cues(&self, out: &mut Vec<ActiveCue>) {
        out.clear();
        let Some(board) = &self.cue_board else {
            return;
        };
        let pipeline_pos = self.control.position();
        if pipeline_pos.is_some() {
            board.fill_active(pipeline_pos, out);
        }
    }

    pub fn duration(&self) -> Option<Timestamp> {
        self.timeline
            .resolve(self.control.position())
            .and_then(|(_, _, duration)| duration)
            .or_else(|| self.control.duration())
    }

    pub fn is_paused(&self) -> bool {
        self.control.is_paused()
    }

    pub fn is_finished(&self) -> bool {
        self.control.is_finished() || self.run_finished.load(Ordering::Acquire)
    }

    // Cold UI query, not on media thread.
    #[allow(clippy::disallowed_methods)]
    pub fn tracks(&self) -> Vec<TrackInfo> {
        let item_id = self.current_item();
        self.timeline.segment_for(item_id).map_or_else(Vec::new, |seg| seg.tracks)
    }

    // Cold UI query, not on media thread.
    #[allow(clippy::disallowed_methods)]
    pub fn chapters(&self) -> Vec<ChapterInfo> {
        let item_id = self.current_item();
        self.timeline.chapters_for(item_id)
    }

    pub fn selected_tracks(&self) -> SelectedTracks {
        self.selected_tracks
    }

    /// Switches the active subtitle track in-place without seeking or disturbing video/audio.
    pub fn select_subtitle(&mut self, choice: TrackChoice) -> Option<u32> {
        let tracks = self.tracks();
        let resolved = match choice {
            TrackChoice::Off => None,
            TrackChoice::Id(target_id) => tracks
                .iter()
                .find(|track| {
                    track.kind == TrackKind::Text
                        && track.id == target_id
                        && can_decode_subtitle(track.family)
                })
                .map(|track| track.id),
            TrackChoice::Auto => tracks
                .iter()
                .find(|track| {
                    track.kind == TrackKind::Text
                        && can_decode_subtitle(track.family)
                        && track.default
                })
                .or_else(|| {
                    tracks.iter().find(|track| {
                        track.kind == TrackKind::Text && can_decode_subtitle(track.family)
                    })
                })
                .map(|track| track.id),
        };
        self.selected_tracks.subtitle = resolved;
        if let Some(board) = &self.cue_board {
            board.set_active_track(resolved);
        }
        resolved
    }

    pub fn frame_slot(&self) -> Option<&FrameSlot> {
        self.frame_slot.as_ref()
    }

    pub fn cue_board(&self) -> Option<&CueBoard> {
        self.cue_board.as_ref()
    }

    pub fn rebuffer_machine(&mut self) -> &mut RebufferMachine {
        &mut self.rebuffer
    }

    #[cfg(all(test, feature = "pipewire"))]
    pub(crate) fn control(&self) -> &Arc<Control> {
        &self.control
    }

    #[cfg(feature = "pipewire")]
    pub fn take_capture_renderer(&mut self) -> Option<Renderer> {
        self.capture_renderer.take()
    }

    fn flush_deferred_commands(&mut self) -> Option<PlayerEvent> {
        if self.awaiting_initial_pause.load(Ordering::Acquire) && self.control.is_paused() {
            self.awaiting_initial_pause.store(false, Ordering::Release);
        }
        let pause_cmd = self.pending_pause_cmd.swap(PENDING_CMD_NONE, Ordering::AcqRel);
        // Only replay Player-originated deferred pause/resume commands so an app pausing directly
        // via its own retained Control after start_pipeline is never overridden (C4-N4).
        if !self.control.is_finished() && pause_cmd != PENDING_CMD_NONE {
            let want_paused = self.user_paused.load(Ordering::Acquire)
                || self.buffering_paused.load(Ordering::Acquire);
            if !want_paused && self.awaiting_initial_pause.load(Ordering::Acquire) {
                self.pending_pause_cmd.store(PENDING_CMD_RESUME, Ordering::Release);
            } else {
                let cmd = if want_paused { Request::Pause } else { Request::Resume };
                match self.control.append(cmd) {
                    Ok(_) | Err(CommandError::Redundant | CommandError::Finished) => {}
                    Err(CommandError::NotRunning | CommandError::Full) => {
                        self.pending_pause_cmd.store(
                            if want_paused { PENDING_CMD_PAUSE } else { PENDING_CMD_RESUME },
                            Ordering::Release,
                        );
                    }
                    Err(err) => {
                        return Some(PlayerEvent::Error(Arc::new(PlayError::Command(err))));
                    }
                }
            }
        }
        if self.pending_audio_offset_dirty.swap(false, Ordering::AcqRel) {
            let offset = self.pending_audio_offset_ns.load(Ordering::Acquire);
            if let Some(sink_id) = self.audio_sink_element {
                match self.control.append(Request::SetOffset { element: sink_id, by: offset }) {
                    Ok(_) => {}
                    Err(CommandError::NotRunning | CommandError::Full) => {
                        self.pending_audio_offset_dirty.store(true, Ordering::Release);
                    }
                    Err(err) => {
                        return Some(PlayerEvent::Error(Arc::new(PlayError::Command(err))));
                    }
                }
            }
        }
        if self.pending_subtitle_offset_dirty.swap(false, Ordering::AcqRel) {
            let offset = self.pending_subtitle_offset_ns.load(Ordering::Acquire);
            if let Some(sink_id) = self.subtitle_sink_element {
                match self.control.append(Request::SetOffset { element: sink_id, by: offset }) {
                    Ok(_) => {}
                    Err(CommandError::NotRunning | CommandError::Full) => {
                        self.pending_subtitle_offset_dirty.store(true, Ordering::Release);
                    }
                    Err(err) => {
                        return Some(PlayerEvent::Error(Arc::new(PlayError::Command(err))));
                    }
                }
            }
        }
        let pending_rate = self.pending_rate.lock().unwrap_or_else(|err| err.into_inner()).take();
        if let Some(rate) = pending_rate {
            match self.control.append(Request::SetRate { rate }) {
                Ok(_) | Err(CommandError::Redundant) => {}
                Err(CommandError::NotRunning | CommandError::Full) => {
                    *self.pending_rate.lock().unwrap_or_else(|err| err.into_inner()) = Some(rate);
                }
                Err(err) => {
                    return Some(PlayerEvent::Error(Arc::new(PlayError::Command(err))));
                }
            }
        }
        if let Some(deferred) = self.pending_initial_seek.take() {
            let res = match deferred.kind {
                SeekKind::Source => self.dispatch_source_seek(deferred).map(|_| ()),
                SeekKind::Smart => self.execute_smart_dispatch(deferred, None).map(|_| ()),
            };
            if let Err(err) = res {
                self.scrub.on_dispatch_failed();
                return Some(PlayerEvent::SeekFailed(Arc::new(err)));
            }
        }
        None
    }

    fn step_rebuffer(&mut self) -> Option<PlayerEvent> {
        if !self.drive_rebuffer {
            return None;
        }
        let stats = self.buffer_stats();
        let (buffered_ms, source_eos) = match (stats.video, stats.audio) {
            (Some(vid), Some(aud)) => {
                let ahead_ns = match (vid.eos, aud.eos) {
                    (true, false) => aud.ahead_ns,
                    (false, true) => vid.ahead_ns,
                    _ => vid.ahead_ns.min(aud.ahead_ns),
                };
                // Any full buffer blocks the shared demuxer so recovery must unblock (R3-8).
                let capped_or_eos = (vid.eos && aud.eos) || vid.ahead_full || aud.ahead_full;
                (ahead_ns / 1_000_000, capped_or_eos)
            }
            (Some(vid), None) => (vid.ahead_ns / 1_000_000, vid.eos || vid.ahead_full),
            (None, Some(aud)) => (aud.ahead_ns / 1_000_000, aud.eos || aud.ahead_full),
            (None, None) => return None,
        };
        let action = self.rebuffer.step(BufferSample {
            buffered_ms,
            fill_rate_milli: 1000,
            source_eos,
            user_paused: self.user_paused.load(Ordering::Acquire),
        });
        match action {
            RebufferAction::PauseForBuffer if !self.buffering_paused.load(Ordering::Acquire) => {
                self.buffering_paused.store(true, Ordering::Release);
                self.send_pause_command(true);
                Some(PlayerEvent::Buffering { buffering: true, buffered_ms })
            }
            RebufferAction::ResumePlayback if self.buffering_paused.load(Ordering::Acquire) => {
                self.buffering_paused.store(false, Ordering::Release);
                if !self.user_paused.load(Ordering::Acquire) {
                    #[cfg(feature = "pipewire")]
                    if let Some(shared) = &self.audio_shared {
                        shared.set_paused(false);
                    }
                    self.send_pause_command(false);
                }
                Some(PlayerEvent::Buffering { buffering: false, buffered_ms })
            }
            _ => None,
        }
    }

    fn commit_rebase_entry(&mut self, pending: PendingRebase) {
        pending.anchor.clear_latched_base();
        if self.timeline.rebase(pending.item_id) && pending.same_item {
            self.announced_item = pending.item_id;
        }
    }

    /// The seek the rebase was armed for never came. A flush for an older one may have taken it.
    fn drop_rebase_entry(&mut self, pending: PendingRebase) {
        if !pending.anchor.arm_rebase_on_flush(false) {
            self.commit_rebase_entry(pending);
        }
    }

    fn apply_pending_rebase(&mut self) {
        let first_gen = self.control.seek_gen();
        self.apply_pending_rebase_observed(first_gen);
    }

    fn apply_pending_rebase_observed(&mut self, first_gen: u64) {
        let Some(pending) = self.pending_rebase.take() else {
            return;
        };
        if first_gen > pending.pre_seek_gen {
            self.commit_rebase_entry(pending);
        } else if self.control.pending().is_none() {
            // Re-read seek_gen after pending() (which locks the pending mutex) so a commit
            // racing between the first read and pending() is never lost (R3-4).
            if self.control.seek_gen() > pending.pre_seek_gen {
                self.commit_rebase_entry(pending);
            } else {
                self.drop_rebase_entry(pending);
            }
        } else {
            self.pending_rebase = Some(pending);
        }
    }

    /// Polls bus events, detects audible gapless track boundary crossings, reports run-thread
    /// failures, drives rebuffer hysteresis, and advances coalesced scrub seeks once settled.
    #[allow(clippy::too_many_lines)]
    pub fn poll_event(&mut self) -> Option<PlayerEvent> {
        if let Some(play_err) = self.run_error.lock().unwrap_or_else(|err| err.into_inner()).take()
        {
            return Some(PlayerEvent::Error(Arc::new(play_err)));
        }

        self.apply_pending_rebase();

        let current_gen = self.control.seek_gen();
        if self.control.settled()
            && let Some(next_seek) = self.scrub.on_settled(current_gen)
        {
            let res = match next_seek.kind {
                SeekKind::Source => self.dispatch_source_seek(next_seek).map(|_| ()),
                SeekKind::Smart => self.execute_smart_dispatch(next_seek, None).map(|_| ()),
            };
            if let Err(err) = res {
                self.scrub.on_dispatch_failed();
                return Some(PlayerEvent::SeekFailed(Arc::new(err)));
            }
        }

        if let Some(splice_arc) = &self.splice {
            let queued_event = {
                let mut guard = splice_arc.lock().unwrap_or_else(|err| err.into_inner());
                guard.pending_events.pop_front().or_else(|| {
                    if self.control.is_finished() && !guard.pending_failed_errors.is_empty() {
                        let (_, err) = guard.pending_failed_errors.remove(0);
                        Some(PlayerEvent::SpliceFailed(err))
                    } else {
                        None
                    }
                })
            };
            if let Some(event) = queued_event {
                return Some(event);
            }
        }

        let pipeline_pos = self.control.position();
        if (pipeline_pos.is_some() || self.control.is_paused())
            && let Some(event) = self.flush_deferred_commands()
        {
            return Some(event);
        }
        if let Some((active_item, _, _)) = self.timeline.resolve(pipeline_pos)
            && active_item != self.announced_item
            && let Some(segment) =
                self.timeline.next_segment_toward(self.announced_item, active_item)
        {
            self.announced_item = segment.item_id;
            self.rebuffer.reset_for_seek();
            return Some(PlayerEvent::TrackChanged {
                item_id: segment.item_id,
                tracks: segment.tracks,
                duration: segment.duration,
            });
        }

        while let Some(msg) = self.bus.try_recv() {
            match msg {
                BusMessage::StateChanged { new: PipelineState::Playing, .. } => {
                    self.awaiting_initial_pause.store(false, Ordering::Release);
                    if let Some(event) = self.flush_deferred_commands() {
                        return Some(event);
                    }
                }
                BusMessage::ChangeFailed { change, error } => {
                    let play_err = Arc::new(PlayError::Core(error));
                    if let Some(splice_arc) = &self.splice {
                        let mut guard = splice_arc.lock().unwrap_or_else(|err| err.into_inner());
                        if guard.pending_splices.iter().any(|entry| entry.change_id == change)
                            && !self.control.is_finished()
                        {
                            // Wait for the run-thread change hook so core has reverted and
                            // republished the topology view before SpliceFailed reaches the app.
                            guard.pending_failed_errors.push((change, play_err));
                            continue;
                        }
                    }
                    return Some(PlayerEvent::SpliceFailed(play_err));
                }
                BusMessage::Eos => return Some(PlayerEvent::Eos),
                BusMessage::Error { error, .. } | BusMessage::BranchSealed { error, .. } => {
                    return Some(PlayerEvent::Error(Arc::new(PlayError::Core(error))));
                }
                BusMessage::Warning { element, error } => {
                    return Some(PlayerEvent::Warning { element, error });
                }
                BusMessage::DurationChanged { element, ns } => {
                    if self.is_failed_splice_element(element) {
                        continue;
                    }
                    let duration = Timestamp::from_nanos(ns);
                    let owner = match self.timeline.item_for_element(element) {
                        Some(id) => id,
                        None if self.has_pending_splice() => continue,
                        None => self.announced_item,
                    };
                    self.timeline.update_duration(owner, duration);
                    if owner == self.announced_item {
                        return Some(PlayerEvent::DurationChanged(duration));
                    }
                }
                BusMessage::Buffering { fill, .. } => {
                    return Some(PlayerEvent::Buffering {
                        buffering: !matches!(fill, profluens_core::level::Fill::High),
                        buffered_ms: 0,
                    });
                }
                _ => {}
            }
        }

        self.step_rebuffer()
    }

    fn dispatch_source_seek(&mut self, dispatch: SeekDispatch) -> Result<SeekStatus, PlayError> {
        // Locked until the seek is in the log, a splice in between would put it on another item.
        let splice = self.splice.clone();
        let guard = splice.as_ref().map(|arc| arc.lock().unwrap_or_else(|err| err.into_inner()));
        if guard.as_ref().is_some_and(|state| state.splice_in_edit) {
            self.pending_initial_seek = Some(dispatch);
            self.scrub.mark_immediate_done();
            return Ok(SeekStatus::Deferred);
        }
        let live = guard.as_ref().map(|state| (state.active_item_id, &state.active_anchor));
        self.post_source_seek(dispatch, live)
    }

    #[allow(clippy::too_many_lines)]
    fn post_source_seek(
        &mut self,
        dispatch: SeekDispatch,
        live: Option<(ItemId, &Arc<GaplessAnchor>)>,
    ) -> Result<SeekStatus, PlayError> {
        // Commit any already-landed deferred rebase BEFORE reading current_line and live_line,
        // while keeping pending_rebase intact if core is still holding a seek so an early ItemLeft
        // return does not disarm the held seek (R3-5, A4-N7, R6-2).
        self.apply_pending_rebase();
        let (current_item, _, current_line, _) = self.current_seek_timeline();
        let live_item = live.map_or(current_item, |(item_id, _)| item_id);
        let live_anchor = live.map(|(_, anchor)| anchor);
        let live_line =
            if live_item == current_item { current_line } else { self.timeline.line_of(live_item) };
        let live_target = if live_item == current_item {
            dispatch.target
        } else {
            let pipeline_target = current_line.to_pipeline(dispatch.target);
            if pipeline_target < live_line.base {
                return Err(PlayError::ItemLeft { item_id: current_item, target: dispatch.target });
            }
            live_line.to_item(pipeline_target)
        };
        // Nothing is played ahead of the item's start, the clock would run through it.
        let begins = live_anchor.map_or(Timestamp::ZERO, |anchor| anchor.begins());
        let live_target = live_target.max(begins);
        let needs_rebase = live_line.is_moved() || live_item != current_item;
        let held_on_live_anchor = self.pending_rebase.as_ref().is_some_and(|pending| {
            live_anchor.is_some_and(|anchor| Arc::ptr_eq(&pending.anchor, anchor))
        });

        if needs_rebase && let Some(anchor) = live_anchor {
            anchor.arm_rebase_on_flush(true);
        }
        let armed_here = live_anchor.filter(|_| needs_rebase && !held_on_live_anchor);
        let refused_rebase = armed_here.map(|anchor| PendingRebase {
            item_id: live_item,
            anchor: Arc::clone(anchor),
            pre_seek_gen: 0,
            same_item: live_item == current_item,
        });

        #[cfg(test)]
        if let Some(run_hook) = self.pre_seek_hook.take() {
            run_hook();
        }
        let pre_seek_gen = self.control.seek_gen();
        #[cfg(test)]
        let seek_result = if let Some(override_result) = self.next_seek_override.take() {
            override_result
        } else if needs_rebase {
            self.control.seek_from(Timestamp::NONE, live_target, dispatch.mode())
        } else {
            self.control.seek(live_target, dispatch.mode())
        };
        #[cfg(not(test))]
        let seek_result = if needs_rebase {
            self.control.seek_from(Timestamp::NONE, live_target, dispatch.mode())
        } else {
            self.control.seek(live_target, dispatch.mode())
        };
        let plan = match seek_result {
            Ok(plan) => plan,
            Err(CommandError::NotRunning) => {
                if let Some(refused) = refused_rebase {
                    self.drop_rebase_entry(refused);
                }
                self.pending_initial_seek = Some(dispatch);
                self.scrub.mark_immediate_done();
                return Ok(SeekStatus::Deferred);
            }
            Err(err) => {
                if let Some(refused) = refused_rebase {
                    self.drop_rebase_entry(refused);
                }
                return Err(PlayError::Command(err));
            }
        };

        if matches!(plan, CoreSeekPlan::Unseekable) {
            if let Some(refused) = refused_rebase {
                self.drop_rebase_entry(refused);
            }
            return Err(PlayError::Unseekable);
        }

        // Only supersede a still-held pending_rebase once core accepts the new seek so failed or
        // unseekable seeks never drop or disarm a held rebase (R6-2, A7-N2, A7-N3).
        if let Some(prev_pending) = self.pending_rebase.take() {
            let keep_same_anchor_armed = needs_rebase
                && !matches!(plan, CoreSeekPlan::Skip { .. })
                && live_anchor
                    .as_ref()
                    .is_some_and(|anchor| Arc::ptr_eq(&prev_pending.anchor, anchor));
            if pre_seek_gen > prev_pending.pre_seek_gen {
                self.commit_rebase_entry(prev_pending);
            } else if !keep_same_anchor_armed {
                self.drop_rebase_entry(prev_pending);
            }
        }

        match plan {
            CoreSeekPlan::Seek { .. } => {
                self.pending_initial_seek = None;
                if needs_rebase {
                    if let Some(anchor) = live_anchor {
                        // Only the base and start on the app side so freshly stamped end trackers
                        // stay intact (A-N6).
                        anchor.clear_latched_base();
                    }
                    self.timeline.rebase(live_item);
                    if live_item == current_item {
                        self.announced_item = live_item;
                    }
                }
                let seek_gen = self.control.seek_gen();
                self.scrub.mark_dispatched(dispatch, seek_gen);
                Ok(SeekStatus::Dispatched)
            }
            CoreSeekPlan::Skip { .. } => {
                self.pending_initial_seek = None;
                if let Some(anchor) = live_anchor {
                    anchor.arm_rebase_on_flush(false);
                }
                self.scrub.mark_immediate_done();
                Ok(SeekStatus::Dispatched)
            }
            CoreSeekPlan::Deferred => {
                self.pending_initial_seek = None;
                if needs_rebase && let Some(anchor) = live_anchor {
                    self.pending_rebase = Some(PendingRebase {
                        item_id: live_item,
                        anchor: Arc::clone(anchor),
                        pre_seek_gen,
                        same_item: live_item == current_item,
                    });
                }
                self.scrub.mark_immediate_done();
                Ok(SeekStatus::Deferred)
            }
            CoreSeekPlan::Unseekable => Err(PlayError::Unseekable),
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop();
    }
}

enum SpliceSeekGate {
    Ready,
    InEdit,
    CommittedAhead,
}

struct CachedSeekContext {
    item_id: ItemId,
    position_pts: Timestamp,
    shown_pts: Timestamp,
    line: ItemLine,
    frame_ns: u64,
    item_bufs: Option<Arc<ItemBuffers>>,
    video_keys: Option<BufferKeys>,
}

enum LocalPost<T> {
    DeferredByEdit,
    SpliceCommitted,
    Posted(Result<T, CommandError>),
}

#[cfg(test)]
thread_local! {
    static RUN_THREAD_HOLDS_SPLICE_LOCK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
struct RunThreadSpliceGuard<'a>(std::sync::MutexGuard<'a, SpliceState>);

#[cfg(test)]
impl std::ops::Deref for RunThreadSpliceGuard<'_> {
    type Target = SpliceState;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[cfg(test)]
impl std::ops::DerefMut for RunThreadSpliceGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

#[cfg(test)]
impl Drop for RunThreadSpliceGuard<'_> {
    fn drop(&mut self) {
        RUN_THREAD_HOLDS_SPLICE_LOCK.with(|flag| flag.set(false));
    }
}

#[cfg(test)]
fn lock_splice_on_run_thread(splice: &Arc<Mutex<SpliceState>>) -> RunThreadSpliceGuard<'_> {
    let guard = splice.lock().unwrap_or_else(|err| err.into_inner());
    RUN_THREAD_HOLDS_SPLICE_LOCK.with(|flag| flag.set(true));
    RunThreadSpliceGuard(guard)
}

#[cfg(not(test))]
fn lock_splice_on_run_thread(
    splice: &Arc<Mutex<SpliceState>>,
) -> std::sync::MutexGuard<'_, SpliceState> {
    splice.lock().unwrap_or_else(|err| err.into_inner())
}

#[inline]
#[allow(clippy::disallowed_methods)]
fn commit_at_from_run_thread(
    pipeline: &mut Pipeline,
    to_time: Timestamp,
    targets: &[profluens_core::command::Target],
) -> Result<u32, CoreError> {
    #[cfg(test)]
    assert!(
        !RUN_THREAD_HOLDS_SPLICE_LOCK.with(std::cell::Cell::get),
        "R4-1 regression: pipeline.commit_at called while run thread holds splice lock"
    );
    pipeline.commit_at(to_time, targets)
}

#[inline]
#[allow(clippy::disallowed_methods)]
fn changing_from_run_thread(pipeline: &mut Pipeline) -> bool {
    #[cfg(test)]
    assert!(
        !RUN_THREAD_HOLDS_SPLICE_LOCK.with(std::cell::Cell::get),
        "R5-4 regression: pipeline.changing called while run thread holds splice lock"
    );
    pipeline.changing()
}

fn run_driver_hook(
    pipe: &mut Pipeline,
    weak_for_driver: &std::sync::Weak<Mutex<SpliceState>>,
    signal: &Arc<SpliceSignal>,
    has_deferred_splice: &Arc<AtomicBool>,
    #[cfg(test)] skip_driver_splice: &Arc<AtomicBool>,
    #[cfg(test)] skip_driver_changing_once: &Arc<AtomicBool>,
) {
    let Some(splice_arc) = weak_for_driver.upgrade() else {
        return;
    };
    #[cfg(test)]
    {
        let mut guard = lock_splice_on_run_thread(&splice_arc);
        if std::mem::replace(&mut guard.withhold_index, false) {
            for element in &guard.active_elements {
                pipe.will_index(*element);
            }
        }
    }
    if signal.take() {
        #[cfg(test)]
        if skip_driver_splice.load(Ordering::Acquire) {
            return;
        }
        #[cfg(test)]
        let bypass_changing = skip_driver_changing_once.swap(false, Ordering::AcqRel);
        #[cfg(not(test))]
        let bypass_changing = false;
        if !bypass_changing && changing_from_run_thread(pipe) {
            has_deferred_splice.store(true, Ordering::Release);
            return;
        }
        splice_next_on_run_thread(pipe, &splice_arc);
        return;
    }
    #[cfg(test)]
    if skip_driver_splice.load(Ordering::Acquire) {
        return;
    }
    // Idle ticks never settle or lock (A5-N6, C5-N2).
    if has_deferred_splice.load(Ordering::Acquire)
        && !changing_from_run_thread(pipe)
        && has_deferred_splice.swap(false, Ordering::AcqRel)
    {
        splice_next_on_run_thread(pipe, &splice_arc);
    }
}

struct BuiltItem {
    elements: Vec<ElementId>,
    start_pts: Timestamp,
    anchor: Arc<GaplessAnchor>,
    item_buffers: ItemBuffers,
    tracks: Vec<TrackInfo>,
    selected_tracks: SelectedTracks,
}

enum SpliceOutcome {
    Committed,
    /// By a seek or `clear_next`.
    Cancelled,
    Busy,
    Failed(PlayError),
}

// Cold gapless splice edit on the run thread, once per track boundary.
#[allow(clippy::too_many_lines)]
fn splice_next_on_run_thread(pipeline: &mut Pipeline, splice: &Arc<Mutex<SpliceState>>) {
    let (
        prepared,
        tails,
        build_config,
        old_item_id,
        old_elements,
        old_anchor,
        timeline,
        control,
        signal,
        held_gen,
    ) = {
        let mut guard = lock_splice_on_run_thread(splice);
        #[cfg(test)]
        {
            guard.last_splice_thread = Some(thread::current().id());
        }
        let held_gen = guard.control.seek_gen();
        if guard.active_anchor.held_under() != Some(held_gen) {
            // It plays, or a seek on its way is about to end the hold. The end behind that asks
            // anew (NF9).
            return;
        }
        if guard.queued_next.is_some() {
            // The index it waits for may never come. It would be planned on the next item, so it
            // goes with the end of this one, as at the end of a run.
            let left = guard.control.drop_held();
            if guard.control.seek_gen() != held_gen {
                return;
            }
            if let Some((target, _)) = left {
                let item_id = guard.active_item_id;
                let err = Arc::new(PlayError::ItemLeft { item_id, target });
                guard.pending_events.push_back(PlayerEvent::SeekFailed(err));
            }
        }
        let Some(prepared) = guard.queued_next.take() else {
            guard.let_go_without_next();
            let ctrl = Arc::clone(&guard.control);
            drop(guard);
            ctrl.wake();
            return;
        };
        // The item goes on holding, a seek that cancels the edit may bring it to its end in here.
        guard.splice_in_edit = true;
        guard.edit_cleared = false;
        (
            prepared,
            guard.tails.clone(),
            guard.build_config.clone(),
            guard.active_item_id,
            guard.active_elements.clone(),
            Arc::clone(&guard.active_anchor),
            Arc::clone(&guard.timeline),
            Arc::clone(&guard.control),
            guard.signal.clone(),
            held_gen,
        )
    };

    let next_id = prepared.item_id;
    // Clone original file handle and parsed metadata before build_item_branches consumes it (R3-6).
    let backup_file = prepared.file.try_clone();
    let backup_path = prepared.path.clone();
    let backup_opened = prepared.opened.clone();
    let backup_tracks = prepared.tracks.clone();
    let backup_chapters = prepared.chapters.clone();
    let next_duration = (prepared.opened.duration_ns > 0)
        .then(|| Timestamp::from_nanos(prepared.opened.duration_ns));
    let expected_base = old_anchor.end_pts();
    #[allow(clippy::disallowed_methods)]
    let mut created_elements = Vec::with_capacity(10);

    let outcome = (|| -> SpliceOutcome {
        for element in &old_elements {
            if let Err(err) = pipeline.remove(*element, Leave::Drain) {
                return SpliceOutcome::Failed(PlayError::Core(err));
            }
        }
        let built = match build_item_branches(
            pipeline,
            prepared,
            &tails,
            &build_config,
            Some(Arc::clone(&old_anchor)),
            false,
            Arc::clone(&timeline),
            expected_base,
            &mut created_elements,
        ) {
            Ok(built) => built,
            Err(err) => return SpliceOutcome::Failed(err),
        };
        #[cfg(test)]
        {
            let (inject_start_fail, hold_ms) = {
                let mut guard = lock_splice_on_run_thread(splice);
                (
                    std::mem::replace(&mut guard.fail_next_splice_start, false),
                    std::mem::replace(&mut guard.hold_next_splice_start_ms, 0),
                )
            };
            if inject_start_fail {
                let [fail_src, fail_sink] = add_start_failing_test_element(pipeline, hold_ms);
                created_elements.push(fail_src);
                created_elements.push(fail_sink);
            }
            if hold_ms > 0 {
                let [hold_src, hold_sink] = add_start_holding_test_element(pipeline, hold_ms);
                created_elements.push(hold_src);
                created_elements.push(hold_sink);
            }
        }
        // Preroll newly added elements (including probed VA-API zero-copy decoders) before commit.
        if let Err(err) = pipeline.preroll() {
            return SpliceOutcome::Failed(PlayError::Core(err));
        }

        #[cfg(test)]
        {
            let hook = lock_splice_on_run_thread(splice).pre_commit_hook.take();
            if let Some(run_hook) = hook {
                run_hook();
            }
        }

        // Attach signal and pre-arm has_next BEFORE commit_at spawns the new item's threads so a
        // 1-frame or short item cannot reach EOS and mark Ended before the post-commit lock runs.
        if let Some(sig) = signal {
            built.anchor.set_signal(sig);
        }

        // Recheck the hold and seek_gen under the splice lock, then drop the lock before
        // commit_at so inline settle/change hooks never deadlock on splice.lock() (R2-5, R4-1,
        // R5-4). splice_in_edit remains true across commit_at so local and source seeks defer.
        let force_busy = {
            let mut guard = lock_splice_on_run_thread(splice);
            let sought =
                old_anchor.held_under() != Some(held_gen) || control.seek_gen() != held_gen;
            if sought || guard.edit_cleared {
                return SpliceOutcome::Cancelled;
            }
            if guard.deferred_queued_next.is_some() {
                built.anchor.force_has_next();
            }
            guard.pending_commit_anchor = Some(Arc::clone(&built.anchor));
            #[cfg(test)]
            {
                if guard.force_busy_on_item == Some(next_id) {
                    guard.force_busy_on_item = None;
                    true
                } else {
                    false
                }
            }
            #[cfg(not(test))]
            {
                false
            }
        };
        if force_busy {
            return SpliceOutcome::Busy;
        }
        // Commit with item-local presentation point 0 so item 2+ decoders do not drop their
        // opening.
        let change_id = match commit_at_from_run_thread(pipeline, Timestamp::ZERO, &[]) {
            Ok(change_id) => change_id,
            Err(CoreError::Topology(TopologyError::Busy)) => return SpliceOutcome::Busy,
            Err(err) => return SpliceOutcome::Failed(PlayError::Core(err)),
        };

        #[cfg(test)]
        {
            let post_hook = lock_splice_on_run_thread(splice).post_commit_before_swap_hook.take();
            if let Some(run_hook) = post_hook {
                run_hook();
            }
        }

        let mut guard = lock_splice_on_run_thread(splice);
        guard.pending_commit_anchor = None;
        timeline.register_segment(TimelineSegment {
            item_id: next_id,
            base_pts: expected_base,
            start_pts: built.start_pts,
            duration: next_duration,
            tracks: built.tracks,
            elements: built.elements.clone(),
        });
        old_anchor.retire();
        let new_elements = built.elements.clone();
        push_item_buffers(&guard.buffers_by_item, next_id, built.item_buffers);
        guard.active_item_id = next_id;
        guard.active_elements = built.elements;
        guard.active_anchor = built.anchor;
        guard.splice_in_edit = false;
        if let Some(deferred) = guard.deferred_queued_next.take() {
            if guard.active_anchor.is_ended() || guard.active_anchor.is_retired() {
                guard
                    .pending_events
                    .push_back(PlayerEvent::QueueDropped { item_id: deferred.item_id });
            } else if guard.active_anchor.force_has_next() {
                guard.queued_next = Some(deferred);
            } else {
                guard
                    .pending_events
                    .push_back(PlayerEvent::QueueDropped { item_id: deferred.item_id });
            }
        }
        guard.pending_splices.push_back(PendingSplice {
            change_id,
            old_item_id,
            old_elements,
            old_anchor: Arc::clone(&old_anchor),
            old_segment: timeline.segment_for(old_item_id),
            old_chapters: timeline.chapters_for(old_item_id),
            seek_gen: held_gen,
            new_item_id: next_id,
            new_elements,
        });
        SpliceOutcome::Committed
    })();

    match outcome {
        SpliceOutcome::Committed => {
            control.wake();
        }
        SpliceOutcome::Cancelled | SpliceOutcome::Busy => {
            pipeline.abandon();
            timeline.remove(next_id);
            let restored = backup_file.and_then(|mut file| {
                file.seek(SeekFrom::Start(0))?;
                Ok(PreparedFile {
                    item_id: next_id,
                    file,
                    path: backup_path.clone(),
                    opened: backup_opened,
                    tracks: backup_tracks,
                    chapters: backup_chapters,
                })
            });
            let restored = restored
                .map_err(|source| Arc::new(PlayError::FileOpen { path: backup_path, source }));
            // Drop splice lock BEFORE calling pipeline.changing() because changing() runs settle()
            // inline and can invoke settle_pending_change (R5-4).
            let can_retry = {
                let mut guard = lock_splice_on_run_thread(splice);
                guard.record_failed_elements(&created_elements);
                guard.put_back_edit(next_id, restored)
            };
            control.wake();
            if can_retry && !changing_from_run_thread(pipeline) {
                control.wake_driver();
            }
        }
        SpliceOutcome::Failed(err) => {
            pipeline.abandon();
            timeline.remove(next_id);
            {
                let mut guard = lock_splice_on_run_thread(splice);
                guard.record_failed_elements(&created_elements);
                guard.splice_in_edit = false;
                guard.pending_commit_anchor = None;
                if let Some(stashed) = guard.deferred_queued_next.take() {
                    guard
                        .pending_events
                        .push_back(PlayerEvent::QueueDropped { item_id: stashed.item_id });
                }
                guard.pending_events.push_back(PlayerEvent::SpliceFailed(Arc::new(err)));
                // Under the lock, an item queued after it marks the anchor for itself.
                guard.let_go_without_next();
            }
            control.wake();
        }
    }
}

fn settle_pending_change(splice: &Arc<Mutex<SpliceState>>, change_id: u32, succeeded: bool) {
    #[cfg(test)]
    assert!(
        !RUN_THREAD_HOLDS_SPLICE_LOCK.with(std::cell::Cell::get),
        "R4-1/R5-4 regression: settle_pending_change ran while run thread held splice lock"
    );
    let action = {
        let mut guard = lock_splice_on_run_thread(splice);
        let pos = guard.pending_splices.iter().position(|entry| entry.change_id == change_id);
        let Some(idx) = pos else {
            return;
        };
        let Some(pending) = guard.pending_splices.remove(idx) else {
            return;
        };
        if !succeeded {
            guard.record_failed_elements(&pending.new_elements);
            guard.timeline.remove(pending.new_item_id);
            remove_item_buffers(&guard.buffers_by_item, pending.new_item_id);
            if guard.active_item_id == pending.new_item_id {
                // Drop any item queued against the failed branch and revive old anchor (R3-3, R4-6,
                // A4-N3, A5-N5).
                guard.clear_deferred_splice();
                if let Some(stranded) = guard.queued_next.take() {
                    guard
                        .pending_events
                        .push_back(PlayerEvent::QueueDropped { item_id: stranded.item_id });
                }
                // A seek of the new item took the old one off the timeline and put the pipeline on
                // item time, which is where the old one is given back.
                if guard.control.seek_gen() > pending.seek_gen {
                    pending.old_anchor.reset_base_to_zero();
                    if let Some(segment) = pending.old_segment {
                        guard.timeline.register_segment(segment);
                        guard.timeline.set_chapters(pending.old_item_id, pending.old_chapters);
                        guard.timeline.rebase(pending.old_item_id);
                    }
                }
                pending.old_anchor.revive();
                guard.active_item_id = pending.old_item_id;
                guard.active_elements = pending.old_elements;
                guard.active_anchor = Arc::clone(&pending.old_anchor);
            }
            if let Some(err_idx) =
                guard.pending_failed_errors.iter().position(|(id, _)| *id == change_id)
            {
                let (_, play_err) = guard.pending_failed_errors.remove(err_idx);
                guard.pending_events.push_back(PlayerEvent::SpliceFailed(play_err));
            }
        }
        let wake_driver = succeeded && guard.has_deferred_splice.load(Ordering::Acquire);
        (pending.old_anchor, Arc::clone(&guard.control), wake_driver)
    };
    if succeeded {
        action.0.release_hold();
    }
    action.1.wake();
    if action.2 {
        action.1.wake_driver();
    }
}

// Cold setup path, runs once per item.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn build_item_branches(
    pipeline: &mut Pipeline,
    prepared: PreparedFile,
    tails: &TailIds,
    build_config: &BranchBuildConfig,
    prev_anchor: Option<Arc<GaplessAnchor>>,
    initial_has_next: bool,
    timeline: Arc<GaplessTimeline>,
    expected_base: Timestamp,
    created_out: &mut Vec<ElementId>,
) -> Result<BuiltItem, PlayError> {
    let demux_id = profluens_probe::pipeline::demuxer(
        pipeline,
        prepared.file,
        &prepared.path,
        &prepared.opened,
        false,
    )?;
    let duration = (prepared.opened.duration_ns > 0)
        .then(|| Timestamp::from_nanos(prepared.opened.duration_ns));
    let start_pts = item_start(&prepared.opened, prev_anchor.is_some());
    if let Some((_, file_src_id, _)) = pipeline.link_into(demux_id, SinkPad(0)) {
        created_out.push(file_src_id);
    }
    created_out.push(demux_id);
    // Register demuxer ownership before preroll so DurationChanged attributes to this item (PL-P9).
    timeline.register_segment(TimelineSegment {
        item_id: prepared.item_id,
        base_pts: expected_base,
        start_pts,
        duration,
        tracks: prepared.tracks.clone(),
        elements: created_out.clone(),
    });
    timeline.set_chapters(prepared.item_id, prepared.chapters);
    pipeline.preroll()?;

    let video_track = tails.video_sink.and_then(|_| {
        pick_track(
            &prepared.opened.tracks,
            TrackKind::Video,
            build_config.tracks.video,
            build_config.use_hardware_decode,
            build_config.video_decoder_factory.as_ref(),
        )
    });
    let audio_track = tails.audio_join.and_then(|_| {
        pick_track(
            &prepared.opened.tracks,
            TrackKind::Audio,
            build_config.tracks.audio,
            build_config.use_hardware_decode,
            build_config.video_decoder_factory.as_ref(),
        )
    });
    let text_track = tails.subtitle_sink.and_then(|_| {
        pick_track(
            &prepared.opened.tracks,
            TrackKind::Text,
            build_config.tracks.subtitle,
            build_config.use_hardware_decode,
            build_config.video_decoder_factory.as_ref(),
        )
    });

    let line = ItemLine { base: Timestamp::NONE, start: start_pts };
    let own_anchor = GaplessAnchor::with_line(0, initial_has_next, line);
    let mut attached_mask = 0u8;
    let mut selected_tracks = SelectedTracks::default();
    let mut video_buffer = None;
    let mut audio_buffer = None;
    #[allow(clippy::disallowed_methods)]
    let mut pivots = Vec::with_capacity(2);
    let mut downstream_flush = tails.media_tail_elements();

    if let (Some(track), Some(video_entry_id)) = (video_track, tails.video_entry)
        && let Some(route) =
            profluens_probe::pipeline::route(pipeline, demux_id, &prepared.opened, track)
    {
        let pad = route.pad(pipeline, demux_id)?;
        let stamper = BranchStamper::new(
            prepared.item_id,
            StampKind::Video,
            prev_anchor.clone(),
            Arc::clone(&own_anchor),
            Arc::clone(&timeline),
        )
        .with_frame_ns(track.frame_ns);
        let attached = attach_video_branch(
            pipeline,
            &VideoBranchSpec {
                src_element: demux_id,
                src_pad: pad,
                family: track.family,
                profile: VideoProfileHint {
                    depth: track.depth,
                    chroma: track.chroma,
                    codec_head: prepared.opened.codec_head(track),
                },
                tail_sink_id: video_entry_id,
                gpu_channel: tails.gpu_channel.as_ref(),
                use_hardware: build_config.use_hardware_decode,
                custom_factory: build_config.video_decoder_factory.as_ref(),
                buffer_config: build_config.buffer_config,
            },
            stamper,
        )?;
        attached_mask |= BRANCH_VIDEO;
        selected_tracks.video = Some(track.id);
        if let Some(buf_id) = attached.buffer_id {
            pivots.push(buf_id);
        }
        for &elem in &attached.elements {
            if Some(elem) != attached.buffer_id {
                downstream_flush.push(elem);
            }
        }
        video_buffer = attached.buffer_handle;
        created_out.extend(attached.elements);
    }

    if let (Some(track), Some(audio_join_id)) = (audio_track, tails.audio_join)
        && let Some(route) =
            profluens_probe::pipeline::route(pipeline, demux_id, &prepared.opened, track)
    {
        let pad = route.pad(pipeline, demux_id)?;
        let stamper = BranchStamper::new(
            prepared.item_id,
            StampKind::Audio,
            prev_anchor.clone(),
            Arc::clone(&own_anchor),
            Arc::clone(&timeline),
        )
        .with_sound_end(prepared.opened.sound_end_ns(track));
        let mut audio_buf_cfg = build_config.buffer_config;
        if audio_buf_cfg.preroll_ns == 0 {
            audio_buf_cfg.preroll_ns = track.seek_preroll_ns;
        }
        let attached = attach_audio_branch(
            pipeline,
            &AudioBranchSpec {
                src_element: demux_id,
                src_pad: pad,
                family: track.family,
                tail_join_id: audio_join_id,
                target_rate: build_config.audio_sample_rate,
                buffer_config: audio_buf_cfg,
            },
            stamper,
        )?;
        attached_mask |= BRANCH_AUDIO;
        selected_tracks.audio = Some(track.id);
        if let Some(buf_id) = attached.buffer_id {
            pivots.push(buf_id);
        }
        for &elem in &attached.elements {
            if Some(elem) != attached.buffer_id {
                downstream_flush.push(elem);
            }
        }
        audio_buffer = attached.buffer_handle;
        created_out.extend(attached.elements);
    }

    if let Some(audio_join_id) = tails.audio_join
        && attached_mask == BRANCH_VIDEO
    {
        // An item without sound keeps the sound tail fed, a tail without a link ends for good.
        let format = AudioFormat::new(build_config.audio_sample_rate, 2, SampleFormat::F32);
        let silence = SilentBranch::new(prev_anchor.clone(), Arc::clone(&own_anchor), format);
        let silence_id = pipeline.add(silence);
        created_out.push(silence_id);
        pipeline.link(silence_id.src(SilentBranch::OUT), audio_join_id.sink(AudioJoin::IN))?;
        downstream_flush.push(silence_id);
        attached_mask |= BRANCH_AUDIO;
    }

    if let Some(video_entry_id) = tails.video_entry
        && attached_mask == BRANCH_AUDIO
    {
        let empty_id = pipeline.add(EmptyBranch::new(Arc::clone(&own_anchor)));
        created_out.push(empty_id);
        pipeline.link(empty_id.src(EmptyBranch::OUT), video_entry_id.sink(FrameSink::IN))?;
    }

    if let Some(subtitle_sink_id) = tails.subtitle_sink {
        #[allow(clippy::disallowed_methods)]
        let mut sub_routes = Vec::new();
        for track in &prepared.opened.tracks {
            if track.kind == TrackKind::Text
                && can_decode_subtitle(track.family)
                && let Some(route) =
                    profluens_probe::pipeline::route(pipeline, demux_id, &prepared.opened, track)
            {
                let pad = route.pad(pipeline, demux_id)?;
                sub_routes.push((track.id, track.family, pad));
            }
        }
        if !sub_routes.is_empty() {
            #[allow(clippy::disallowed_methods)]
            let specs: Vec<(u32, &'static str)> =
                sub_routes.iter().map(|&(id, family, _)| (id, family)).collect();
            let submux_id = pipeline.add(SubMux::new(specs));
            created_out.push(submux_id);
            pipeline.preroll()?;
            let stamper = BranchStamper::new(
                prepared.item_id,
                StampKind::Text,
                prev_anchor,
                Arc::clone(&own_anchor),
                Arc::clone(&timeline),
            );
            let stamper_id = pipeline.add(stamper);
            created_out.push(stamper_id);
            for (index, &(_, _, src_pad)) in sub_routes.iter().enumerate() {
                pipeline.link(demux_id.src(src_pad), submux_id.sink(SinkPad(index as u32)))?;
            }
            pipeline.link(submux_id.src(SubMux::OUT), stamper_id.sink(BranchStamper::IN))?;
            pipeline
                .link(stamper_id.src(BranchStamper::OUT), subtitle_sink_id.sink(CueSink::IN))?;
            attached_mask |= BRANCH_TEXT;
            selected_tracks.subtitle = text_track.map(|track| track.id);
        }
    }

    if attached_mask == 0 {
        return Err(PlayError::NoPlayableTracks);
    }
    own_anchor.set_active_mask(attached_mask);
    timeline.register_elements(prepared.item_id, created_out);

    Ok(BuiltItem {
        elements: created_out.clone(),
        start_pts,
        anchor: own_anchor,
        item_buffers: ItemBuffers {
            video: video_buffer,
            audio: audio_buffer,
            branch_scope: BranchScope::new(pivots, downstream_flush),
        },
        tracks: prepared.tracks,
        selected_tracks,
    })
}

/// A film whose clock starts sooner than this is played from 0 on its own stamps, which keeps
/// its first seeks in the buffers.
const MIN_START_NS: u64 = 250_000_000;

/// The stamp an item is played from. A queued one follows the item before it at once.
fn item_start(opened: &Opened, queued: bool) -> Timestamp {
    match opened.start_ns {
        start if queued || start >= MIN_START_NS => Timestamp::from_nanos(start),
        _ => Timestamp::ZERO,
    }
}

// Cold file open setup, reads container header before pipeline starts.
#[allow(clippy::disallowed_methods, clippy::disallowed_types)]
fn prepare_file(path: &Path, item_id: ItemId) -> Result<PreparedFile, PlayError> {
    let file = File::open(path)
        .map_err(|source| PlayError::FileOpen { path: path.to_path_buf(), source })?;
    let opened = open_file_header(path, &file)?;
    let tracks = collect_track_info(&opened);
    let chapters = collect_chapter_info(&opened);
    Ok(PreparedFile { item_id, file, path: path.to_path_buf(), opened, tracks, chapters })
}

#[allow(clippy::disallowed_methods, clippy::disallowed_types)]
fn open_file_header(path: &Path, file: &File) -> Result<Opened, PlayError> {
    let size = file
        .metadata()
        .map_err(|source| PlayError::FileOpen { path: path.to_path_buf(), source })?
        .len();
    let mut machine = OpenAt::new(size, Want::PLAYBACK, Caps::default());
    drive_file(&mut machine, file).map_err(|err| match err {
        FileError::Fetch(open_err) => PlayError::Open(open_err),
        FileError::Io { need, kind } => {
            PlayError::FileFetch { offset: need.at, len: need.len, kind }
        }
    })
}

// Cold track metadata conversion, once per opened file.
#[allow(clippy::disallowed_methods)]
fn collect_track_info(opened: &Opened) -> Vec<TrackInfo> {
    opened
        .tracks
        .iter()
        .map(|track| TrackInfo {
            id: track.id,
            kind: track.kind,
            family: track.family,
            language: opened.language(track).to_string(),
            title: opened.title(track).to_string(),
            default: track.default,
            forced: track.forced,
            width: track.width,
            height: track.height,
            crop: track.crop,
            rotation: track.rotation,
            channels: track.channels,
            sample_rate: track.rate,
            frame_ns: track.frame_ns,
        })
        .collect()
}

// Cold chapter metadata conversion, once per opened file.
#[allow(clippy::disallowed_methods)]
fn collect_chapter_info(opened: &Opened) -> Vec<ChapterInfo> {
    let parsed = profluens_tags::item::chapters(opened);
    parsed
        .default_chapters()
        .iter()
        .filter(|chapter| !chapter.hidden && chapter.enabled)
        .map(|chapter| {
            let best = chapter
                .titles
                .iter()
                .find(|title| {
                    let lang = title.language.as_str();
                    !title.text.trim().is_empty()
                        && (lang.eq_ignore_ascii_case("en")
                            || lang.eq_ignore_ascii_case("eng")
                            || lang.to_ascii_lowercase().starts_with("en-"))
                })
                .or_else(|| chapter.titles.iter().find(|title| !title.text.trim().is_empty()));
            let (title, language) = match best {
                Some(entry) => (entry.text.trim().to_string(), entry.language.clone()),
                None => (String::new(), String::new()),
            };
            ChapterInfo { start_ns: chapter.start_ns, end_ns: chapter.end_ns, title, language }
        })
        .collect()
}

fn pick_track<'a>(
    tracks: &'a [TrackDesc],
    kind: TrackKind,
    choice: TrackChoice,
    use_hardware: bool,
    custom_factory: Option<&Arc<dyn VideoDecoderFactory>>,
) -> Option<&'a TrackDesc> {
    let decodable = |track: &&TrackDesc| {
        track.kind == kind && can_decode(kind, track.family, use_hardware, custom_factory)
    };
    match choice {
        TrackChoice::Off => None,
        TrackChoice::Id(target_id) => {
            tracks.iter().find(|track| track.id == target_id && decodable(track))
        }
        TrackChoice::Auto => tracks
            .iter()
            .find(|track| decodable(track) && track.default)
            .or_else(|| tracks.iter().find(decodable)),
    }
}

#[cfg(test)]
fn add_start_failing_test_element(pipeline: &mut Pipeline, hold_ms: u64) -> [ElementId; 2] {
    use profluens_core::batch::Inputs;
    use profluens_core::ctx::Ctx;
    use profluens_core::element::{
        Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
    };
    use profluens_core::format::OfferDesc;

    #[derive(Debug)]
    struct InjectedStartFail;
    impl std::fmt::Display for InjectedStartFail {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("injected splice start failure")
        }
    }
    impl std::error::Error for InjectedStartFail {}

    static OFFERS: [OfferDesc; 1] = [OfferDesc::wildcard()];
    static SRCS: [PadDesc; 1] = [PadDesc { name: "src", offers: &OFFERS }];
    static SINKS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &OFFERS }];
    static FAIL_DESC: ElementDesc = ElementDesc {
        name: "test-splice-fail-start",
        sinks: &[],
        srcs: &SRCS,
        props: &[],
        sched: SchedHint::Active,
        inputs: InputPolicy::None,
        latency: LatencyDesc::NONE,
        make_default: None,
        io: false,
        couplings: &[],
    };
    static SINK_DESC: ElementDesc = ElementDesc {
        name: "test-splice-fail-sink",
        sinks: &SINKS,
        srcs: &[],
        props: &[],
        sched: SchedHint::Active,
        inputs: InputPolicy::Any,
        latency: LatencyDesc::NONE,
        make_default: None,
        io: false,
        couplings: &[],
    };
    struct FailOnStart(u64);
    impl Element for FailOnStart {
        fn desc(&self) -> &'static ElementDesc {
            &FAIL_DESC
        }
        // Holds the change in flight for a test, no media runs here.
        #[allow(clippy::disallowed_methods)]
        fn start(&mut self, ctx: &mut Ctx) -> Result<(), CoreError> {
            thread::sleep(std::time::Duration::from_millis(self.0));
            Err(CoreError::element_failed(ctx.element(), InjectedStartFail))
        }
        fn process(&mut self, _ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, CoreError> {
            Ok(Flow::Eos)
        }
    }
    struct FailSink;
    impl Element for FailSink {
        fn desc(&self) -> &'static ElementDesc {
            &SINK_DESC
        }
        fn process(&mut self, _ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, CoreError> {
            Ok(Flow::Ok)
        }
    }

    let fail_src = pipeline.add(FailOnStart(hold_ms));
    let fail_sink = pipeline.add(FailSink);
    let _ = pipeline.link((fail_src, profluens_core::id::SrcPad(0)), (fail_sink, SinkPad(0)));
    [fail_src, fail_sink]
}

#[cfg(test)]
fn add_start_holding_test_element(pipeline: &mut Pipeline, hold_ms: u64) -> [ElementId; 2] {
    use profluens_core::batch::Inputs;
    use profluens_core::ctx::Ctx;
    use profluens_core::element::{
        Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
    };
    use profluens_core::format::OfferDesc;

    static OFFERS: [OfferDesc; 1] = [OfferDesc::wildcard()];
    static SRCS: [PadDesc; 1] = [PadDesc { name: "src", offers: &OFFERS }];
    static SINKS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &OFFERS }];
    static HOLD_DESC: ElementDesc = ElementDesc {
        name: "test-splice-hold-start",
        sinks: &[],
        srcs: &SRCS,
        props: &[],
        sched: SchedHint::Active,
        inputs: InputPolicy::None,
        latency: LatencyDesc::NONE,
        make_default: None,
        io: false,
        couplings: &[],
    };
    static SINK_DESC: ElementDesc = ElementDesc {
        name: "test-splice-hold-sink",
        sinks: &SINKS,
        srcs: &[],
        props: &[],
        sched: SchedHint::Active,
        inputs: InputPolicy::Any,
        latency: LatencyDesc::NONE,
        make_default: None,
        io: false,
        couplings: &[],
    };
    struct HoldOnStart(u64);
    impl Element for HoldOnStart {
        fn desc(&self) -> &'static ElementDesc {
            &HOLD_DESC
        }
        fn start(&mut self, _ctx: &mut Ctx) -> Result<(), CoreError> {
            #[allow(clippy::disallowed_methods)]
            thread::sleep(std::time::Duration::from_millis(self.0));
            Ok(())
        }
        fn process(&mut self, _ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, CoreError> {
            Ok(Flow::Eos)
        }
    }
    struct HoldSink;
    impl Element for HoldSink {
        fn desc(&self) -> &'static ElementDesc {
            &SINK_DESC
        }
        fn process(&mut self, _ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, CoreError> {
            Ok(Flow::Ok)
        }
    }

    let hold_src = pipeline.add(HoldOnStart(hold_ms));
    let hold_sink = pipeline.add(HoldSink);
    let _ = pipeline.link((hold_src, profluens_core::id::SrcPad(0)), (hold_sink, SinkPad(0)));
    [hold_src, hold_sink]
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::unwrap_used
)]
mod tests {
    use super::*;
    #[cfg(feature = "pipewire")]
    use crate::gapless::AnchorState;
    #[cfg(feature = "pipewire")]
    use std::io::Write;
    #[cfg(feature = "pipewire")]
    use std::time::{Duration, Instant};

    #[cfg(feature = "pipewire")]
    use profluens_audio::{Band, BandKind, write_pcm_wav};
    #[cfg(feature = "pipewire")]
    use profluens_libflac::{FlacEncoder, SampleFormat as FlacSampleFormat};
    #[cfg(feature = "pipewire")]
    use profluens_pipewire::OutConfig;

    #[cfg(feature = "pipewire")]
    fn write_test_wav(path: &Path, frames: usize, value: i16) {
        let mut pcm = Vec::with_capacity(frames * 4);
        for _ in 0..frames {
            pcm.extend_from_slice(&value.to_le_bytes());
            pcm.extend_from_slice(&value.to_le_bytes());
        }
        let format = AudioFormat::new(48_000, 2, SampleFormat::S16);
        let wav_bytes = write_pcm_wav(&format, &pcm);
        let mut file = File::create(path).unwrap();
        file.write_all(&wav_bytes).unwrap();
    }

    #[cfg(feature = "pipewire")]
    fn write_ramped_wav(path: &Path, frames: usize) {
        let mut pcm = Vec::with_capacity(frames * 4);
        // Distinct 100ms plateaus rising from 0.05 to 0.95.
        for frame_idx in 0..frames {
            let bucket = (frame_idx / 4800).min(9) as i32;
            let val = (1600 + bucket * 3000) as i16;
            pcm.extend_from_slice(&val.to_le_bytes());
            pcm.extend_from_slice(&val.to_le_bytes());
        }
        let format = AudioFormat::new(48_000, 2, SampleFormat::S16);
        let wav_bytes = write_pcm_wav(&format, &pcm);
        let mut file = File::create(path).unwrap();
        file.write_all(&wav_bytes).unwrap();
    }

    #[cfg(feature = "pipewire")]
    fn write_test_flac(path: &Path, frames: usize, value: i16) {
        let mut interleaved = Vec::with_capacity(frames * 4);
        for _ in 0..frames {
            interleaved.extend_from_slice(&value.to_le_bytes());
            interleaved.extend_from_slice(&value.to_le_bytes());
        }
        let (mut enc, mut header) = FlacEncoder::new(48_000, 2, FlacSampleFormat::S16).unwrap();
        let mut encoded = Vec::new();
        enc.encode_interleaved(&interleaved, &mut encoded).unwrap();
        let body = enc.finish(&mut encoded);
        header[profluens_libflac::streaminfo_offset()
            ..profluens_libflac::streaminfo_offset() + body.len()]
            .copy_from_slice(&body);
        let mut file = File::create(path).unwrap();
        file.write_all(&header).unwrap();
        file.write_all(&encoded).unwrap();
    }

    #[cfg(feature = "pipewire")]
    fn write_ramped_neg_wav(path: &Path, frames: usize) {
        let mut pcm = Vec::with_capacity(frames * 4);
        // Distinct 100ms negative plateaus from -0.05 to -0.95 for item 2+ position checks.
        for frame_idx in 0..frames {
            let bucket = (frame_idx / 4800).min(9) as i32;
            let val = -(1600 + bucket * 3000) as i16;
            pcm.extend_from_slice(&val.to_le_bytes());
            pcm.extend_from_slice(&val.to_le_bytes());
        }
        let format = AudioFormat::new(48_000, 2, SampleFormat::S16);
        let wav_bytes = write_pcm_wav(&format, &pcm);
        let mut file = File::create(path).unwrap();
        file.write_all(&wav_bytes).unwrap();
    }

    #[test]
    fn custom_pipeline_rejects_gapless_and_validates_gain_and_speed() {
        let pipeline = profluens_reactor::pipeline();
        let handles = CustomHandles {
            tracks: Vec::new(),
            duration: Some(Timestamp::from_secs(10)),
            frame_slot: None,
            cue_board: None,
            eq_handle: None,
            gain_element: None,
            audio_sink_element: None,
            subtitle_sink_element: None,
            video_buffer: None,
            audio_buffer: None,
            #[cfg(feature = "pipewire")]
            audio_shared: None,
            #[cfg(feature = "pipewire")]
            capture_renderer: None,
            rebuffer: RebufferConfig::default(),
        };
        let mut player = Player::start_pipeline(pipeline, handles).unwrap();
        assert!(matches!(
            player.queue_next_file(Path::new("/nonexistent")),
            Err(PlayError::GaplessUnsupported)
        ));
        assert!(matches!(player.set_gain(f32::NAN), Err(PlayError::InvalidGain(_))));
        assert!(matches!(player.set_gain(-0.5), Err(PlayError::InvalidGain(_))));
        assert!(matches!(player.set_speed(0.0), Err(PlayError::InvalidRate(_))));
        player.stop();
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn gapless_wav_playback_transitions_without_silence_or_drop() {
        let dir = std::env::temp_dir().join(format!("pf-play-gapless-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path_a = dir.join("track_a.wav");
        let path_b = dir.join("track_b.wav");
        write_test_wav(&path_a, 4800, 16_384);
        write_test_wav(&path_b, 4800, -16_384);

        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            initial_next: Some(path_b.clone()),
            ..PlayerConfig::default()
        };
        let mut player = Player::open_file(&path_a, config).unwrap();
        let weak_splice = Arc::downgrade(player.splice.as_ref().unwrap());
        let mut renderer = player.take_capture_renderer().unwrap();
        player.set_audio_offset_ns(0).unwrap();

        let mut captured = Vec::new();
        let mut scratch = [0.0f32; 512];
        let mut saw_eos = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let frames = renderer.render(&mut scratch);
            if frames > 0 {
                captured.extend_from_slice(&scratch[..frames * 2]);
            }
            while let Some(event) = player.poll_event() {
                if matches!(event, PlayerEvent::Eos) {
                    saw_eos = true;
                }
            }
            if saw_eos && captured.len() >= 9600 * 2 {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }

        // Late queue_next_file after EOS must fail with PlayError::TooLate.
        assert!(matches!(player.queue_next_file(&path_a), Err(PlayError::TooLate)));

        drop(player);
        // Dropping Player must break any reference cycle and free SpliceState (PL-P4 / AG-G4).
        assert!(weak_splice.upgrade().is_none(), "SpliceState leaked after Player drop");
        let _ = std::fs::remove_dir_all(&dir);

        assert!(saw_eos, "gapless WAV playback did not reach EOS");
        assert_eq!(captured.len(), 9600 * 2, "expected exact 9600 stereo frames");
        assert!(captured[100] > 0.4, "first track sample too small: {}", captured[100]);
        assert!(
            captured[9600 * 2 - 100] < -0.4,
            "second track sample too large: {}",
            captured[9600 * 2 - 100]
        );
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn gapless_flac_decoder_splice_preserves_opening_of_second_track() {
        let dir = std::env::temp_dir().join(format!("pf-play-flac-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path_a = dir.join("flac_a.flac");
        let path_b = dir.join("flac_b.flac");
        // Item 1 is 2.0s (96,000 frames) so splice happens well above 0 with wide margin (AG-G1).
        let frames_a = 96_000usize;
        let frames_b = 48_000usize;
        write_test_flac(&path_a, frames_a, 12_000);
        write_test_flac(&path_b, frames_b, -12_000);

        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            initial_next: Some(path_b.clone()),
            ..PlayerConfig::default()
        };
        let mut player = Player::open_file(&path_a, config).unwrap();
        let mut renderer = player.take_capture_renderer().unwrap();

        let mut captured = Vec::new();
        let mut scratch = [0.0f32; 2048];
        let mut saw_eos = false;
        let mut saw_track_two = false;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let frames = renderer.render(&mut scratch);
            if frames > 0 {
                captured.extend_from_slice(&scratch[..frames * 2]);
            }
            while let Some(event) = player.poll_event() {
                match event {
                    PlayerEvent::TrackChanged { item_id: ItemId(2), .. } => {
                        saw_track_two = true;
                    }
                    PlayerEvent::Eos => saw_eos = true,
                    _ => {}
                }
            }
            if saw_eos && captured.len() >= (frames_a + frames_b) * 2 {
                break;
            }
            if frames == 0 {
                thread::sleep(Duration::from_millis(1));
            }
        }

        let (item_two_base, _) = player.timeline.base_and_frame_ns(ItemId(2));
        player.stop();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(saw_eos, "gapless FLAC playback did not reach EOS");
        assert!(saw_track_two, "did not emit TrackChanged for item 2");
        assert!(
            item_two_base >= Timestamp::from_millis(1900),
            "expected item 2 base around 2.0s, got {item_two_base:?}"
        );
        assert_eq!(
            captured.len(),
            (frames_a + frames_b) * 2,
            "item 2 FLAC decoder lost frames on gapless splice"
        );
        assert!(captured[frames_a * 2 - 20] > 0.25);
        assert!(captured[frames_a * 2 + 20] < -0.25);
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn seek_inside_gapless_item_two_rebases_cleanly_without_track_revert() {
        let dir = std::env::temp_dir().join(format!("pf-play-seek2-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path_a = dir.join("a.flac");
        let path_b = dir.join("b.flac");
        write_test_flac(&path_a, 9600, 10_000);
        write_test_flac(&path_b, 24_000, -10_000);

        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            initial_next: Some(path_b.clone()),
            ..PlayerConfig::default()
        };
        let mut player = Player::open_file(&path_a, config).unwrap();
        let mut renderer = player.take_capture_renderer().unwrap();

        let mut scratch = [0.0f32; 512];
        let mut entered_item_two = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let _ = renderer.render(&mut scratch);
            while let Some(event) = player.poll_event() {
                if let PlayerEvent::TrackChanged { item_id, .. } = event
                    && item_id == ItemId(2)
                {
                    entered_item_two = true;
                }
            }
            if entered_item_two {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert!(entered_item_two, "did not enter item 2 before seeking");

        // Seek back to 100ms inside item 2 and verify it stays on ItemId(2).
        player.seek(Timestamp::from_millis(100), SeekMode::Accurate).unwrap();
        let mut reverted_to_one = false;
        let mut got_post_seek_samples = false;
        let seek_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < seek_deadline {
            let frames = renderer.render(&mut scratch);
            if frames > 0 && scratch[..frames * 2].iter().any(|sample| *sample < -0.1) {
                got_post_seek_samples = true;
            }
            while let Some(event) = player.poll_event() {
                if let PlayerEvent::TrackChanged { item_id, .. } = event
                    && item_id == ItemId(1)
                {
                    reverted_to_one = true;
                }
            }
            if got_post_seek_samples && player.control().settled() {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }

        assert!(!reverted_to_one, "seek in item 2 spuriously reverted to item 1");
        assert_eq!(player.current_item(), ItemId(2));
        assert!(got_post_seek_samples, "no audio decoded after seeking in item 2");

        player.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn eq_gain_and_audio_offset_apply_in_permanent_audio_tail() {
        let dir = std::env::temp_dir().join(format!("pf-play-eq-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("tone.wav");
        write_test_wav(&path, 4800, 16_384);

        let mut eq =
            EqParams { enabled: true, auto_preamp: false, preamp_db: -6.0, ..EqParams::default() };
        eq.bands[0] = Band { kind: BandKind::Peak, freq_hz: 1000.0, gain_db: 0.0, q_factor: 1.0 };
        eq.count = 1;

        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            eq,
            gain: 0.5,
            start_paused: true,
            ..PlayerConfig::default()
        };
        let mut player = Player::open_file(&path, config).unwrap();
        // Wait for pipeline run to start, apply +10ms offset, and flush back to 0 so PipeWireSink
        // applies the offset before frame 0 even if paused prefill ran first under load (PL-P19).
        player.set_audio_offset_ns(10_000_000).unwrap();
        let settle_deadline = Instant::now() + Duration::from_secs(10);
        let mut offset_settled = false;
        while Instant::now() < settle_deadline {
            let _ = player.poll_event();
            if !player.pending_audio_offset_dirty.load(Ordering::Acquire)
                && player.control().is_paused()
                && player.control().settled()
            {
                offset_settled = true;
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert!(offset_settled, "audio offset did not settle before playback start");
        let seek_plan = player
            .control()
            .seek_from(Timestamp::NONE, Timestamp::ZERO, SeekMode::Accurate)
            .unwrap();
        assert!(
            matches!(seek_plan, CoreSeekPlan::Seek { .. } | CoreSeekPlan::Deferred),
            "expected flushing seek to reset prefill before play, got {seek_plan:?}"
        );
        let flush_deadline = Instant::now() + Duration::from_secs(10);
        let mut flush_settled = false;
        while Instant::now() < flush_deadline {
            let _ = player.poll_event();
            if player.control().seek_gen() >= 1 && player.control().settled() {
                flush_settled = true;
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert!(flush_settled, "pre-play flushing seek did not settle");
        let mut renderer = player.take_capture_renderer().unwrap();
        player.play();

        let mut captured = Vec::new();
        let mut scratch = [0.0f32; 512];
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let frames = renderer.render(&mut scratch);
            if frames > 0 {
                captured.extend_from_slice(&scratch[..frames * 2]);
            }
            let mut done = false;
            while let Some(event) = player.poll_event() {
                if matches!(event, PlayerEvent::Eos) {
                    done = true;
                }
            }
            if done && captured.len() >= (4800 + 480) * 2 {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }

        player.stop();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(
            captured.len() >= (4800 + 480) * 2,
            "expected leading silence plus track frames, got {} samples",
            captured.len()
        );
        assert!(
            captured[..400 * 2].iter().all(|sample| sample.abs() < 1e-6),
            "expected leading silence from +10ms audio offset"
        );
        let tail = captured[captured.len() - 2];
        assert!((tail - 0.125).abs() < 0.04, "expected ~0.125, got {tail}");
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn ram_rewind_uses_branch_flush_and_replays_buffered_audio() {
        let dir = std::env::temp_dir().join(format!("pf-play-rewind-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("long_ramped.wav");
        // 20 seconds of time-coded ramped audio at 48 kHz so PlaybackBuffer stays active.
        write_ramped_wav(&path, 960_000);

        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            ..PlayerConfig::default()
        };
        let mut player = Player::open_file(&path, config).unwrap();
        let mut renderer = player.take_capture_renderer().unwrap();

        let mut scratch = [0.0f32; 512];
        let mut rendered_frames = 0usize;
        let mut pre_rewind_last = 0.0f32;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && rendered_frames < 21_600 {
            let frames = renderer.render(&mut scratch);
            if frames > 0 {
                rendered_frames += frames;
                pre_rewind_last = scratch[(frames - 1) * 2];
            } else {
                thread::sleep(Duration::from_millis(1));
            }
        }
        assert!(rendered_frames >= 21_600, "did not advance past 450ms");
        // At 450ms (bucket 4), ramped value is ~(1600 + 4*3000)/32768 = ~0.415.
        assert!(pre_rewind_last > 0.35, "expected pre-rewind audio > 0.35, got {pre_rewind_last}");

        // Rewind to 100ms (bucket 1 -> ~0.140) inside the PlaybackBuffer RAM window.
        let pos_before = player.position();
        let stats_before = player.buffer_stats();
        let audio_shared = Arc::clone(player.audio_shared.as_ref().unwrap());
        let epoch_before = audio_shared.flush_epoch();
        let plan = player.seek_smart(Timestamp::from_millis(100), SeekSnap::Accurate).unwrap();
        assert!(
            matches!(plan, SmartSeekOutcome::Planned(SkipPlan::LocalBack { .. })),
            "expected LocalBack plan, got {plan:?} (pos={pos_before:?}, stats={stats_before:?})"
        );

        // Wait until the sink group has applied BranchFlush before sampling post-rewind audio
        // (R2-9). Only drain pre-flush frames while flush_epoch is unchanged so we never discard
        // rewound audio before post_samples starts (R6-4).
        let mut tiny_scratch = [0.0f32; 64];
        let settle_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < settle_deadline && !player.control().settled() {
            if audio_shared.flush_epoch() == epoch_before {
                let _ = renderer.render(&mut tiny_scratch);
            }
            thread::sleep(Duration::from_millis(1));
        }
        assert!(player.control().settled(), "branch flush did not settle");

        let mut post_samples = Vec::new();
        let rewind_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < rewind_deadline && post_samples.len() < 12_000 {
            let frames = renderer.render(&mut scratch);
            if frames > 0 {
                for idx in 0..frames {
                    post_samples.push(scratch[idx * 2]);
                }
            } else {
                thread::sleep(Duration::from_millis(1));
            }
        }

        player.stop();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(
            post_samples.len() >= 12_000,
            "expected replayed audio after RAM rewind, got {} frames",
            post_samples.len()
        );
        // After the brief declick ramp, samples around 120ms must drop back to bucket 1 (~0.14),
        // proving actual rewind content rather than forward continuation (>0.41) or silence (0.0).
        let at_120ms = post_samples[1000];
        assert!(
            (0.08..0.22).contains(&at_120ms),
            "expected rewound ~120ms plateau (~0.14), got {at_120ms}"
        );
        // 200ms later (~320ms), samples must rise into bucket 3 (~0.32).
        let at_320ms = post_samples[10_500];
        assert!(
            at_320ms > 0.25,
            "expected replayed ramp to rise past 0.25 at ~320ms, got {at_320ms}"
        );
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn buffered_skip_in_gapless_item_two_plays_audio_instead_of_silencing() {
        let dir = std::env::temp_dir().join(format!("pf-play-nf1-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path_a = dir.join("item1.wav");
        let path_b = dir.join("item2.wav");
        // Use WAV (populated keys) so reverting NF1 chooses LocalBack instead of SourceSeek.
        write_test_wav(&path_a, 96_000, 12_000);
        write_ramped_neg_wav(&path_b, 960_000);

        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            initial_next: Some(path_b.clone()),
            ..PlayerConfig::default()
        };
        let mut player = Player::open_file(&path_a, config).unwrap();
        let mut renderer = player.take_capture_renderer().unwrap();

        let mut scratch = [0.0f32; 512];
        let mut in_item_two = false;
        let mut item_two_frames = 0usize;
        let mut pre_seek_last = 0.0f32;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let frames = renderer.render(&mut scratch);
            if in_item_two && frames > 0 {
                item_two_frames += frames;
                pre_seek_last = scratch[(frames - 1) * 2];
            }
            while let Some(event) = player.poll_event() {
                if let PlayerEvent::TrackChanged { item_id, .. } = event
                    && item_id == ItemId(2)
                {
                    in_item_two = true;
                }
            }
            if in_item_two && item_two_frames >= 28_800 {
                break;
            }
            if frames == 0 {
                thread::sleep(Duration::from_millis(1));
            }
        }
        assert!(in_item_two && item_two_frames >= 28_800, "did not advance ~600ms into item 2");
        assert!(
            pre_seek_last < -0.50,
            "expected item 2 ramp below -0.50 at ~600ms, got {pre_seek_last}"
        );

        // Smart seek in item 2 (while base > 0) must route to SourceSeek and land on bucket 1
        // (~-0.14) (NF1).
        let outcome = player.seek_smart(Timestamp::from_millis(100), SeekSnap::Accurate).unwrap();
        assert!(
            matches!(outcome, SmartSeekOutcome::Planned(SkipPlan::SourceSeek { .. })),
            "NF1 regression: expected SourceSeek in item 2 with base > 0, got {outcome:?}"
        );

        let settle_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < settle_deadline && !player.control().settled() {
            let _ = renderer.render(&mut scratch);
            let _ = player.poll_event();
            thread::sleep(Duration::from_millis(1));
        }
        assert!(player.control().settled(), "item 2 seek did not settle");

        let mut post_samples = Vec::new();
        let seek_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < seek_deadline && post_samples.len() < 12_000 {
            let frames = renderer.render(&mut scratch);
            for idx in 0..frames {
                post_samples.push(scratch[idx * 2]);
            }
            let _ = player.poll_event();
            if frames == 0 {
                thread::sleep(Duration::from_millis(1));
            }
        }

        player.stop();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(post_samples.len() >= 12_000, "NF1 regression: item 2 silenced after seek");
        let at_120ms = post_samples[1000];
        assert!(
            (-0.22..-0.08).contains(&at_120ms),
            "NF1 regression: expected item 2 ~120ms plateau (~-0.14), got {at_120ms}"
        );
        let at_320ms = post_samples[10_500];
        assert!(
            at_320ms < -0.25,
            "NF1 regression: expected item 2 ramp below -0.25 at ~320ms, got {at_320ms}"
        );
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn seek_in_item_two_transitions_cleanly_to_item_three_without_gap() {
        let dir = std::env::temp_dir().join(format!("pf-play-nf2-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path_1 = dir.join("t1.wav");
        let path_2 = dir.join("t2.wav");
        let path_3 = dir.join("t3.wav");
        // 5.0s item 1 (+12k), 5.0s ramped negative item 2 (long enough that downstream queues
        // cannot drain item 2 to EOS before item 3 is queued under load), 0.5s item 3 (+20k).
        write_test_wav(&path_1, 240_000, 12_000);
        write_ramped_neg_wav(&path_2, 240_000);
        write_test_wav(&path_3, 24_000, 20_000);

        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            initial_next: Some(path_2.clone()),
            buffer_config: PlaybackBufferConfig {
                max_ahead_ns: 200_000_000,
                ..PlaybackBufferConfig::default()
            },
            ..PlayerConfig::default()
        };
        let queued_three = Arc::new(AtomicBool::new(false));
        let queued_three_cb = Arc::clone(&queued_three);
        let path_3_cb = path_3.clone();
        let mut player = Player::open_file_with_splice_setup(&path_1, config, |splice_arc| {
            let splice_cb = Arc::clone(splice_arc);
            let mut guard = splice_arc.lock().unwrap();
            // Queue item 3 and hold item 2 -> 3 deterministically from item 1 -> 2's pre-commit
            // hook so fast capture rendering cannot race into TooLate under load (A7-N5, A10-N5).
            guard.pre_commit_hook = Some(Box::new(move || {
                let mut prepared_three = prepare_file(&path_3_cb, ItemId(0)).unwrap();
                let mut hook_guard = splice_cb.lock().unwrap();
                let item_id = ItemId(hook_guard.next_item_seq);
                hook_guard.next_item_seq = hook_guard.next_item_seq.saturating_add(1);
                assert_eq!(item_id, ItemId(3));
                prepared_three.item_id = item_id;
                hook_guard.deferred_queued_next = Some(prepared_three);
                hook_guard.skip_driver_splice.store(true, Ordering::Release);
                queued_three_cb.store(true, Ordering::Release);
            }));
        })
        .unwrap();
        let mut renderer = player.take_capture_renderer().unwrap();

        let mut scratch = [0.0f32; 512];
        let mut entered_two = false;
        let mut total_rendered = 0usize;
        let mut item_two_frames = 0usize;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            while let Some(event) = player.poll_event() {
                if let PlayerEvent::TrackChanged { item_id, .. } = event
                    && item_id == ItemId(2)
                {
                    entered_two = true;
                }
            }
            if entered_two && queued_three.load(Ordering::Acquire) && item_two_frames >= 52_800 {
                break;
            }
            // Once past item 1's 5.0s boundary, pause capture pulling until TrackChanged(2) lands
            // so the test loop cannot drain all of item 2 before observing ItemId(2) (A10-N5).
            let frames = if !entered_two && total_rendered >= 244_800 {
                0
            } else {
                renderer.render(&mut scratch[..256])
            };
            total_rendered += frames;
            if entered_two {
                item_two_frames += frames;
            }
            // Advance late into item 2 (~1.1s, pipeline ~6.1s) so end_pts >= 5.9s before seeking
            // (NF2).
            if entered_two && queued_three.load(Ordering::Acquire) && item_two_frames >= 52_800 {
                break;
            }
            if frames == 0 {
                thread::sleep(Duration::from_millis(1));
            }
        }
        assert!(
            entered_two && queued_three.load(Ordering::Acquire) && item_two_frames >= 52_800,
            "did not advance late into item 2 with item 3 queued"
        );
        let item_two_anchor = {
            let guard = player.splice.as_ref().unwrap().lock().unwrap();
            assert_eq!(guard.active_item_id, ItemId(2));
            Arc::clone(&guard.active_anchor)
        };
        assert!(
            item_two_anchor.end_pts() >= Timestamp::from_millis(5900),
            "expected pre-seek item 2 end_pts >= 5.9s, got {:?}",
            item_two_anchor.end_pts()
        );

        // Seek back to 200ms inside item 2 (rebasing from base 5.0s to 0s) with item 3 queued.
        player.seek(Timestamp::from_millis(200), SeekMode::Accurate).unwrap();
        {
            let guard = player.splice.as_ref().unwrap().lock().unwrap();
            guard.skip_driver_splice.store(false, Ordering::Release);
        }
        player.control().wake_driver();

        let mut post_seek = Vec::new();
        let mut saw_track_three = false;
        let mut saw_eos = false;
        let finish_deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < finish_deadline {
            let frames = renderer.render(&mut scratch);
            if frames > 0 {
                for idx in 0..frames {
                    post_seek.push(scratch[idx * 2]);
                }
            }
            while let Some(event) = player.poll_event() {
                match event {
                    PlayerEvent::TrackChanged { item_id: ItemId(3), .. } => {
                        saw_track_three = true;
                    }
                    PlayerEvent::Eos => saw_eos = true,
                    _ => {}
                }
            }
            if saw_eos && saw_track_three {
                break;
            }
            if frames == 0 {
                thread::sleep(Duration::from_millis(1));
            }
        }

        let (item_three_base, _) = player.timeline.base_and_frame_ns(ItemId(3));
        let item_two_final_end = item_two_anchor.end_pts();
        player.stop();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(saw_eos, "did not reach EOS after item 3");
        assert!(saw_track_three, "did not emit TrackChanged for item 3");
        // Both item 2's stamper end and item 3's latched base must reflect item 2's local end
        // (~5.0s), NOT the pre-seek stale end (~6.1s+ after base 5.0s -> ~10.0s) (NF2).
        assert!(
            item_two_final_end <= Timestamp::from_millis(5150),
            "NF2 regression: item 2 stamper kept stale end_pts {item_two_final_end:?}"
        );
        assert!(
            item_three_base <= Timestamp::from_millis(5150),
            "NF2 regression: item 3 latched stale base {item_three_base:?}"
        );
        let last_neg = post_seek.iter().rposition(|sample| *sample < -0.2);
        let first_pos_after = last_neg.and_then(|neg_idx| {
            post_seek[neg_idx..].iter().position(|sample| *sample > 0.4).map(|off| neg_idx + off)
        });
        assert!(
            first_pos_after.is_some(),
            "expected item 3 positive samples after item 2 negative samples"
        );
        let gap_frames = first_pos_after.unwrap() - last_neg.unwrap();
        assert!(
            gap_frames < 2400,
            "NF2 regression: gap of {gap_frames} frames between item 2 and item 3"
        );
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn post_splice_window_rejects_item_left_back_seek_and_maps_forward_into_next() {
        let dir = std::env::temp_dir().join(format!("pf-play-nf4-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path_1 = dir.join("s1.wav");
        let path_2 = dir.join("s2.wav");
        // 2.0s ramped positive WAV item 1, 2.0s ramped negative WAV item 2.
        write_ramped_wav(&path_1, 96_000);
        write_ramped_neg_wav(&path_2, 96_000);

        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            initial_next: Some(path_2.clone()),
            buffer_config: PlaybackBufferConfig {
                max_ahead_ns: 3_000_000_000,
                ..PlaybackBufferConfig::default()
            },
            ..PlayerConfig::default()
        };
        let mut player = Player::open_file(&path_1, config).unwrap();
        let mut renderer = player.take_capture_renderer().unwrap();

        let mut scratch = [0.0f32; 512];
        // Render slowly until splice commits item 2 while audible playback is still in item 1.
        let mut spliced_while_in_one = false;
        let wait_deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < wait_deadline {
            let active_id = player.splice.as_ref().unwrap().lock().unwrap().active_item_id;
            if active_id == ItemId(2) && player.current_item() == ItemId(1) {
                spliced_while_in_one = true;
                break;
            }
            let _ = renderer.render(&mut scratch);
            let _ = player.poll_event();
            thread::sleep(Duration::from_millis(2));
        }
        assert!(
            spliced_while_in_one,
            "did not observe post-splice window where active=2 and current=1"
        );
        let item_one_buf = lookup_item_buffers(&player.buffers_by_item, ItemId(1))
            .and_then(|bufs| bufs.audio.clone())
            .expect("item 1 audio buffer handle");
        assert!(
            !item_one_buf.has_pending_seek(),
            "expected no pending local seek before post-splice seek"
        );

        // Seeking back into already-spliced item 1 must route via SourceSeek (check_splice_gate)
        // and return PlayError::ItemLeft without touching item 1's local seek handle (R2-3, NF4).
        let back_err = player.seek_smart(Timestamp::from_millis(500), SeekSnap::Accurate);
        assert!(
            matches!(back_err, Err(PlayError::ItemLeft { item_id: ItemId(1), .. })),
            "R2-3 regression: expected ItemLeft for seek inside spliced-out item 1, got {back_err:?}"
        );
        assert!(
            !item_one_buf.has_pending_seek(),
            "NF4 regression: post-splice seek touched removed item 1 buffer"
        );

        // Seeking past item 1's end (2.0s + 200ms = 2.2s) maps onto item 2 at 200ms (bucket 2 ~
        // -0.23).
        let fwd_plan = player.seek_smart(Timestamp::from_millis(2200), SeekSnap::Accurate).unwrap();
        assert!(
            matches!(
                fwd_plan,
                SmartSeekOutcome::Planned(SkipPlan::SourceSeek { .. })
                    | SmartSeekOutcome::Deferred { .. }
            ),
            "expected SourceSeek or Deferred for post-splice forward seek, got {fwd_plan:?}"
        );

        let mut saw_track_two = false;
        let settle_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < settle_deadline
            && (player.pending_rebase.is_some()
                || player.control().pending().is_some()
                || !player.control().settled())
        {
            let _ = renderer.render(&mut scratch);
            while let Some(event) = player.poll_event() {
                if let PlayerEvent::TrackChanged { item_id: ItemId(2), .. } = event {
                    saw_track_two = true;
                }
            }
            thread::sleep(Duration::from_millis(1));
        }

        let mut post_samples = Vec::new();
        let mut saw_eos = false;
        let post_deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < post_deadline {
            let frames = renderer.render(&mut scratch);
            for idx in 0..frames {
                post_samples.push(scratch[idx * 2]);
            }
            while let Some(event) = player.poll_event() {
                match event {
                    PlayerEvent::TrackChanged { item_id: ItemId(2), .. } => {
                        saw_track_two = true;
                    }
                    PlayerEvent::Eos => saw_eos = true,
                    _ => {}
                }
            }
            if saw_eos && post_samples.len() >= 4800 {
                break;
            }
            if frames == 0 {
                thread::sleep(Duration::from_millis(1));
            }
        }

        player.stop();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(saw_track_two, "expected TrackChanged for item 2");
        assert!(saw_eos, "NF4/NF7 regression: playback never reached EOS");
        assert!(post_samples.len() >= 2000);
        let at_220ms = post_samples[1000];
        assert!(
            (-0.32..-0.16).contains(&at_220ms),
            "NF7 regression: expected item 2 ~220ms plateau (~-0.23), got {at_220ms}"
        );
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn cancelled_splice_rearms_trigger_and_transitions_on_second_eos() {
        let dir = std::env::temp_dir().join(format!("pf-play-nf9-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path_1 = dir.join("c1.flac");
        let path_2 = dir.join("c2.flac");
        write_test_flac(&path_1, 48_000, 12_000);
        write_test_flac(&path_2, 24_000, -12_000);

        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            initial_next: Some(path_2.clone()),
            start_paused: true,
            ..PlayerConfig::default()
        };
        let mut player = Player::open_file(&path_1, config).unwrap();
        let mut renderer = player.take_capture_renderer().unwrap();

        // Fire the splice trigger then flush at once so the queued edit finds no hold (NF9). Old
        // code dropped the trigger and hung.
        {
            let guard = player.splice.as_ref().unwrap().lock().unwrap();
            let anchor = Arc::clone(&guard.active_anchor);
            drop(guard);
            anchor.mark_branch_eos(StampKind::Audio, anchor.seek_gen());
            anchor.reset_for_flush(StampKind::Audio, Timestamp::ZERO, anchor.seek_gen());
            assert_eq!(anchor.state(), AnchorState::Playing);
        }
        // Give the run thread a moment to execute and cancel the stale edit before playing.
        thread::sleep(Duration::from_millis(30));
        player.play();

        let mut saw_item_two_audio = false;
        let mut saw_eos = false;
        let mut scratch = [0.0f32; 1024];
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let frames = renderer.render(&mut scratch);
            if frames > 0 && scratch[..frames * 2].iter().any(|sample| *sample < -0.2) {
                saw_item_two_audio = true;
            }
            while let Some(event) = player.poll_event() {
                if matches!(event, PlayerEvent::Eos) {
                    saw_eos = true;
                }
            }
            if saw_eos && saw_item_two_audio {
                break;
            }
            if frames == 0 {
                thread::sleep(Duration::from_millis(1));
            }
        }

        player.stop();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(saw_item_two_audio, "NF9 regression: item 2 never spliced after flush");
        assert!(saw_eos, "NF9 regression: item 1 hung at EOS after cancelled splice");
    }

    /// A paused player of one song of 20 s, which is far from its end while the test looks.
    #[cfg(feature = "pipewire")]
    fn paused_song(dir: &Path) -> Player {
        let _ = std::fs::create_dir_all(dir);
        let path = dir.join("song.wav");
        write_ramped_wav(&path, 960_000);
        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            start_paused: true,
            buffer_config: PlaybackBufferConfig {
                max_ahead_ns: 200_000_000,
                ..PlaybackBufferConfig::default()
            },
            ..PlayerConfig::default()
        };
        let player = Player::open_file(&path, config).unwrap();
        wait_until("the run is paused", || player.control().is_paused());
        player
    }

    #[cfg(feature = "pipewire")]
    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "waited 10 s until {what}");
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Plays to the end and gives whether a sample below `under` was heard.
    #[cfg(feature = "pipewire")]
    fn plays_out(player: &mut Player, renderer: &mut Renderer, under: f32) -> bool {
        let (mut heard, mut over) = (false, false);
        let mut scratch = [0.0f32; 1024];
        player.play();
        wait_until("the player is over", || {
            while !over {
                let frames = renderer.render(&mut scratch);
                heard |= scratch[..frames * 2].iter().any(|sample| *sample < under);
                over = std::iter::from_fn(|| player.poll_event())
                    .any(|event| matches!(event, PlayerEvent::Eos));
                if frames == 0 {
                    break;
                }
            }
            over
        });
        heard
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn no_next_item_is_spliced_in_while_a_seek_is_on_its_way() {
        let dir = std::env::temp_dir().join(format!("pf-play-on-way-{}", std::process::id()));
        let mut player = paused_song(&dir);
        let mut renderer = player.take_capture_renderer().unwrap();
        let next = dir.join("next.wav");
        write_test_wav(&next, 24_000, -12_000);
        player.queue_next_file(&next).unwrap();
        // A seek in the log which no branch has started over for.
        player.control().branch_flush(Timestamp::ZERO, &[], &[]).unwrap();
        let splice = Arc::clone(player.splice.as_ref().unwrap());
        splice.lock().unwrap().active_anchor.mark_branch_eos(StampKind::Audio, 0);
        wait_until("the run thread has looked", || {
            splice.lock().unwrap().last_splice_thread.is_some()
        });
        assert!(splice.lock().unwrap().queued_next.is_some(), "spliced in ahead of the seek");

        player.seek(Timestamp::from_millis(19_500), SeekMode::Accurate).unwrap();
        assert!(plays_out(&mut player, &mut renderer, -0.2), "the next item is not heard");
        player.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn a_next_item_outlives_a_seek_that_gets_to_the_end_again_while_its_splice_is_built() {
        let dir = std::env::temp_dir().join(format!("pf-play-in-edit-{}", std::process::id()));
        let mut player = paused_song(&dir);
        let mut renderer = player.take_capture_renderer().unwrap();
        let next = dir.join("next.wav");
        write_test_wav(&next, 24_000, -12_000);
        player.queue_next_file(&next).unwrap();
        let control = Arc::clone(player.control());
        // Planned ahead and sent by hand, one the player sends waits for the edit.
        let mut plan = CoreSeekPlan::Unseekable;
        wait_until("the song can be sought", || {
            plan = control.plan(Timestamp::from_millis(19_950), SeekMode::Accurate);
            matches!(plan, CoreSeekPlan::Seek { .. })
        });
        let CoreSeekPlan::Seek { to_byte, key, to_time } = plan else { return };
        let anchor = {
            let mut guard = player.splice.as_ref().unwrap().lock().unwrap();
            let source = guard.active_elements[0];
            let anchor = Arc::clone(&guard.active_anchor);
            let sought = Arc::clone(&anchor);
            guard.pre_commit_hook = Some(Box::new(move || {
                control.seek_bytes(to_time, &[(source, to_byte, key)]).unwrap();
                wait_until("the song is at its end again", || {
                    sought.seek_gen() == 1 && sought.state() != AnchorState::Playing
                });
            }));
            anchor
        };
        anchor.mark_branch_eos(StampKind::Audio, 0);
        wait_until("the seek is applied", || anchor.seek_gen() == 1);
        assert!(plays_out(&mut player, &mut renderer, -0.2), "the next item is not heard");
        player.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn no_splice_begins_between_the_look_of_a_seek_and_its_place_in_the_log() {
        let dir = std::env::temp_dir().join(format!("pf-play-gate-{}", std::process::id()));
        let mut player = paused_song(&dir);
        let mut renderer = player.take_capture_renderer().unwrap();
        let next = dir.join("next.wav");
        write_test_wav(&next, 24_000, -12_000);
        player.queue_next_file(&next).unwrap();
        let begun = Arc::new(AtomicBool::new(false));
        let (begins, seen) = (Arc::clone(&begun), Arc::clone(&begun));
        let anchor = {
            let mut guard = player.splice.as_ref().unwrap().lock().unwrap();
            guard.pre_commit_hook = Some(Box::new(move || begins.store(true, Ordering::Release)));
            Arc::clone(&guard.active_anchor)
        };
        player.pre_seek_hook = Some(Box::new(move || {
            // The song comes to its end right here.
            anchor.mark_branch_eos(StampKind::Audio, 0);
            let deadline = Instant::now() + Duration::from_millis(200);
            while Instant::now() < deadline && !seen.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(1));
            }
            assert!(!seen.load(Ordering::Acquire), "a splice began under the seek");
        }));
        player.seek(Timestamp::from_millis(19_500), SeekMode::Accurate).unwrap();
        assert!(plays_out(&mut player, &mut renderer, -0.2), "the next item is not heard");
        player.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn an_item_whose_change_failed_and_then_ends_leaves_the_one_that_plays_alone() {
        let dir = std::env::temp_dir().join(format!("pf-play-foreign-{}", std::process::id()));
        let mut player = paused_song(&dir);
        let next = dir.join("next.wav");
        write_test_wav(&next, 24_000, -12_000);
        let splice = Arc::clone(player.splice.as_ref().unwrap());
        let signal = splice.lock().unwrap().signal.clone().unwrap();

        let failed = GaplessAnchor::new(BRANCH_AUDIO, true);
        failed.set_signal(Arc::clone(&signal));
        failed.mark_branch_eos(StampKind::Audio, 0);
        wait_until("the run thread has looked", || {
            splice.lock().unwrap().last_splice_thread.is_some()
        });
        assert_eq!(splice.lock().unwrap().active_anchor.state(), AnchorState::Playing);
        assert!(player.queue_next_file(&next).is_ok(), "the song is far from its end");
        player.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn failed_branch_flush_cancels_pending_local_seek_in_player() {
        use profluens_core::buffer::BufferFlags;
        use profluens_core::harness::Harness;
        use profluens_core_elements::flow::PlaybackBuffer;

        let dir = std::env::temp_dir().join(format!("pf-play-nf14-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("short.wav");
        write_ramped_wav(&path, 4800);

        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            ..PlayerConfig::default()
        };
        let mut player = Player::open_file(&path, config).unwrap();
        let mut renderer = player.take_capture_renderer().unwrap();
        let existing_scope =
            lookup_item_buffers(&player.buffers_by_item, ItemId(1)).unwrap().branch_scope.clone();

        // Drain the short WAV to natural EOS so Control::is_finished() is true and
        // branch_flush_scope returns Err(CommandError::Finished).
        let mut scratch = [0.0f32; 512];
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !player.control().is_finished() {
            let _ = renderer.render(&mut scratch);
            let _ = player.poll_event();
            thread::sleep(Duration::from_millis(2));
        }
        assert!(player.control().is_finished(), "short WAV did not finish");

        // Attach a populated PlaybackBuffer handle so seek_smart plans LocalBack into
        // execute_local_cut_seek and hits the branch_flush_scope Err path (NF14).
        let (buf_elem, audio_buf) = PlaybackBuffer::new(PlaybackBufferConfig {
            all_keyframes: true,
            ..PlaybackBufferConfig::default()
        });
        let mut buf_harness = Harness::new(buf_elem);
        for pts_ms in [0u64, 10, 20, 30, 40, 50, 60, 70, 80, 90, 100] {
            let mut pkt = buf_harness.alloc(b"PKT!");
            pkt.pts = Timestamp::from_millis(pts_ms);
            pkt.duration = Timestamp::from_millis(10);
            pkt.flags.insert(BufferFlags::KEYFRAME);
            buf_harness.push(pkt).unwrap();
            let _ = buf_harness.pull(PlaybackBuffer::OUT);
        }
        push_item_buffers(
            &player.buffers_by_item,
            ItemId(1),
            ItemBuffers {
                video: None,
                audio: Some(audio_buf.clone()),
                branch_scope: existing_scope,
            },
        );

        let res = player.seek_smart(Timestamp::from_millis(20), SeekSnap::Accurate);
        assert!(
            matches!(res, Err(PlayError::Command(CommandError::Finished))),
            "expected Finished from branch_flush_scope, got {res:?}"
        );
        // Player must have cancelled the pending local seek on the buffer handle (NF14).
        assert!(
            !audio_buf.has_pending_seek(),
            "NF14 regression: pending local seek remained armed after failed branch_flush"
        );
        buf_harness
            .push_event(profluens_core::event::Event::SkippedTo {
                to_time: Timestamp::from_millis(20),
            })
            .unwrap();
        buf_harness.crank().unwrap();
        assert_eq!(audio_buf.applied_local_seek(), 0);
        player.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn successful_seek_clears_stale_pending_initial_seek() {
        let dir = std::env::temp_dir().join(format!("pf-play-r210-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("ramped.wav");
        write_ramped_wav(&path, 960_000);

        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            ..PlayerConfig::default()
        };
        let mut player = Player::open_file(&path, config).unwrap();
        let mut renderer = player.take_capture_renderer().unwrap();

        // Wait until pipeline is running.
        let mut scratch = [0.0f32; 512];
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && player.control().position().is_none() {
            let _ = renderer.render(&mut scratch);
            thread::sleep(Duration::from_millis(2));
        }

        // Plant a stale deferred initial seek (as if a pre-start seek had hit NotRunning).
        player.pending_initial_seek = Some(SeekDispatch {
            target: Timestamp::from_millis(800),
            snap: SeekSnap::Accurate,
            kind: SeekKind::Source,
        });

        // A later successful seek must clear stale 800ms pending_initial_seek (R2-10, R3-10, R4-7,
        // R5-5). Through the NotRunning Deferred arm it may park the new 100ms target, never 800ms.
        let target_100ms = Timestamp::from_millis(100);
        let status = player.seek(target_100ms, SeekMode::Accurate).unwrap();
        assert!(
            matches!(status, SeekStatus::Dispatched | SeekStatus::Deferred),
            "expected Dispatched or Deferred, got {status:?}"
        );
        assert!(
            player.pending_initial_seek.as_ref().is_none_or(|entry| entry.target == target_100ms),
            "R2-10 regression: stale 800ms pending_initial_seek survived: {:?}",
            player.pending_initial_seek
        );

        // Drain until any deferred core seek settles, then verify landing near 100ms (not 800ms).
        // Core answers a target already demuxed with SkipTo, which leaves seek_gen unchanged.
        let settle_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < settle_deadline {
            let _ = renderer.render(&mut scratch);
            let _ = player.poll_event();
            if player.pending_initial_seek.is_none()
                && player.control().pending().is_none()
                && player.control().settled()
                && !player.scrub.is_busy()
            {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert!(player.pending_initial_seek.is_none());
        assert!(player.control().pending().is_none());
        assert!(!player.scrub.is_busy());

        let mut samples = Vec::new();
        let sample_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < sample_deadline && samples.len() < 4800 {
            let frames = renderer.render(&mut scratch);
            for idx in 0..frames {
                samples.push(scratch[idx * 2]);
            }
            let _ = player.poll_event();
            if frames == 0 {
                thread::sleep(Duration::from_millis(1));
            }
        }
        assert!(samples.len() >= 2400);
        // 100ms plateau is ~0.14 (bucket 1), whereas stale 800ms would be ~0.78 (bucket 8).
        let probe = samples[1200];
        assert!(
            (0.08..0.28).contains(&probe),
            "R2-10 regression: stale 800ms seek won over 100ms seek, sample={probe}"
        );

        // Advance past 300ms and settle so the WAV index is published, then explicitly cover the
        // CoreSeekPlan::Seek and CoreSeekPlan::Skip clears (R2-10).
        let adv_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < adv_deadline {
            let _ = renderer.render(&mut scratch);
            let _ = player.poll_event();
            let pos = player.control().position();
            if pos.is_some()
                && pos >= Timestamp::from_millis(300)
                && player.control().settled()
                && !player.scrub.is_busy()
            {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }

        // CoreSeekPlan::Seek arm (backward seek bumps seek_gen immediately).
        player.pending_initial_seek = Some(SeekDispatch {
            target: Timestamp::from_millis(800),
            snap: SeekSnap::Accurate,
            kind: SeekKind::Source,
        });
        let gen_before_seek = player.control().seek_gen();
        let seek_res = player.seek(Timestamp::from_millis(100), SeekMode::Accurate).unwrap();
        assert_eq!(seek_res, SeekStatus::Dispatched);
        assert!(
            player.control().seek_gen() > gen_before_seek,
            "expected backward seek to take CoreSeekPlan::Seek arm"
        );
        assert!(
            player.pending_initial_seek.is_none(),
            "R2-10 regression: CoreSeekPlan::Seek arm did not clear stale pending_initial_seek"
        );

        // Settle and retry small forward seeks until core takes CoreSeekPlan::Skip on the 20s WAV
        // so load-induced demuxer read-ahead cannot flake the test (A7-N6).
        let mut took_skip_arm = false;
        let skip_loop_deadline = Instant::now() + Duration::from_secs(15);
        for _attempt in 0..24 {
            if Instant::now() >= skip_loop_deadline {
                break;
            }
            let skip_prep_deadline = Instant::now() + Duration::from_secs(5);
            let mut post_seek_frames = 0usize;
            while Instant::now() < skip_prep_deadline {
                let frames = renderer.render(&mut scratch);
                let _ = player.poll_event();
                if player.control().settled()
                    && player.control().pending().is_none()
                    && !player.scrub.is_busy()
                {
                    post_seek_frames += frames;
                    if post_seek_frames >= 2400 {
                        break;
                    }
                }
                if frames == 0 {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            let pos_for_skip = player.control().position();
            if pos_for_skip.is_none() || pos_for_skip >= Timestamp::from_secs(18) {
                let _ = player.seek(Timestamp::from_millis(100), SeekMode::Accurate);
                continue;
            }
            player.pending_initial_seek = Some(SeekDispatch {
                target: Timestamp::from_millis(800),
                snap: SeekSnap::Accurate,
                kind: SeekKind::Source,
            });
            let gen_before_skip = player.control().seek_gen();
            let skip_target = pos_for_skip.saturating_add(Timestamp::from_millis(20));
            let skip_res = player.seek(skip_target, SeekMode::Accurate).unwrap();
            assert_eq!(skip_res, SeekStatus::Dispatched);
            let took_skip = player.control().seek_gen() == gen_before_skip;
            assert!(
                player.pending_initial_seek.is_none(),
                "{} arm did not clear stale pending_initial_seek",
                if took_skip { "CoreSeekPlan::Skip" } else { "CoreSeekPlan::Seek" }
            );
            if took_skip {
                took_skip_arm = true;
                break;
            }
        }
        assert!(
            took_skip_arm,
            "expected small forward seek within WAV read-ahead to take CoreSeekPlan::Skip arm"
        );

        player.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn seek_during_splice_edit_is_deferred_and_replayed_after_edit() {
        let dir = std::env::temp_dir().join(format!("pf-play-r25-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("ramped.wav");
        write_ramped_wav(&path, 960_000);

        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            ..PlayerConfig::default()
        };
        let mut player = Player::open_file(&path, config).unwrap();
        let mut renderer = player.take_capture_renderer().unwrap();
        let mut scratch = [0.0f32; 512];
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && player.control().position().is_none() {
            let _ = renderer.render(&mut scratch);
            thread::sleep(Duration::from_millis(2));
        }

        // Simulate an in-flight splice edit on the run thread (R2-5, R3-10).
        {
            let mut guard = player.splice.as_ref().unwrap().lock().unwrap();
            guard.splice_in_edit = true;
        }
        let gen_before = player.control().seek_gen();
        let first_status = player.seek(Timestamp::from_millis(100), SeekMode::Accurate).unwrap();
        assert_eq!(first_status, SeekStatus::Deferred);
        let target_500ms = Timestamp::from_millis(500);
        let newer_status = player.seek(target_500ms, SeekMode::Accurate).unwrap();
        assert_eq!(newer_status, SeekStatus::Deferred);
        assert_eq!(player.control().seek_gen(), gen_before);
        assert_eq!(player.pending_initial_seek.map(|item| item.target), Some(target_500ms));

        // Once the splice edit finishes, poll_event replays the newer target (500ms).
        // Core answers a target already demuxed with SkipTo, which leaves seek_gen unchanged.
        {
            let mut guard = player.splice.as_ref().unwrap().lock().unwrap();
            guard.splice_in_edit = false;
        }
        let replay_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < replay_deadline {
            let _ = renderer.render(&mut scratch);
            let _ = player.poll_event();
            if player.pending_initial_seek.is_none()
                && player.control().pending().is_none()
                && player.control().settled()
                && !player.scrub.is_busy()
            {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert!(player.pending_initial_seek.is_none());
        assert!(player.control().pending().is_none());
        assert!(!player.scrub.is_busy());

        // Verify playback actually landed on the newer 500ms plateau (~0.51), not 100ms (~0.14).
        let mut samples = Vec::new();
        let sample_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < sample_deadline && samples.len() < 4800 {
            let frames = renderer.render(&mut scratch);
            for idx in 0..frames {
                samples.push(scratch[idx * 2]);
            }
            let _ = player.poll_event();
            if frames == 0 {
                thread::sleep(Duration::from_millis(1));
            }
        }
        assert!(samples.len() >= 2400);
        let probe = samples[1200];
        assert!(
            (0.42..0.64).contains(&probe),
            "R3-10 regression: expected replayed 500ms plateau (~0.51), got {probe}"
        );

        player.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn queue_next_replacement_emits_queue_replaced_and_toggle_pause_respects_rebuffer() {
        let dir = std::env::temp_dir().join(format!("pf-play-pl15-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path_a = dir.join("a.wav");
        let path_b = dir.join("b.wav");
        let path_c = dir.join("c.wav");
        write_test_wav(&path_a, 480_000, 10_000);
        write_test_wav(&path_b, 48_000, -10_000);
        write_test_wav(&path_c, 48_000, 15_000);

        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            start_paused: true,
            enable_rebuffer: true,
            buffer_config: PlaybackBufferConfig {
                max_ahead_ns: 200_000_000,
                ..PlaybackBufferConfig::default()
            },
            ..PlayerConfig::default()
        };
        let mut player = Player::open_file(&path_a, config).unwrap();
        let id_two = player.queue_next_file(&path_b).unwrap();
        let id_three = player.queue_next_file(&path_c).unwrap();
        assert_eq!(id_two, ItemId(2));
        assert_eq!(id_three, ItemId(3));
        let replaced_event = player.poll_event();
        assert!(
            matches!(
                replaced_event,
                Some(PlayerEvent::QueueReplaced { old: ItemId(2), new: ItemId(3) })
            ),
            "PL-P15 regression: expected QueueReplaced, got {replaced_event:?}"
        );

        // Pressing pause during a rebuffer stall must set user_paused=true, not resume (B-6).
        player.play();
        player.buffering_paused.store(true, Ordering::Release);
        player.control.pause();
        let now_paused = player.toggle_pause();
        assert!(now_paused, "B-6 regression: toggle_pause resumed during rebuffer stall");
        assert!(player.user_paused.load(Ordering::Acquire));

        player.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deferred_and_unseekable_core_plans_preserve_and_commit_rebase() {
        use profluens_core::batch::Inputs;
        use profluens_core::ctx::Ctx;
        use profluens_core::element::{
            Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
        };
        use profluens_core::format::OfferDesc;
        use profluens_core::pipeline::{Addressed, Index, IndexEntry, Serves};
        use profluens_core::time::Timestamp;

        static WILDCARD: [OfferDesc; 1] = [OfferDesc::wildcard()];
        static SRCS: [PadDesc; 1] = [PadDesc { name: "src", offers: &WILDCARD }];
        static SINKS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &WILDCARD }];
        static SRC_DESC: ElementDesc = ElementDesc {
            name: "test-index-src",
            sinks: &[],
            srcs: &SRCS,
            props: &[],
            sched: SchedHint::Active,
            inputs: InputPolicy::None,
            latency: LatencyDesc::NONE,
            make_default: None,
            io: false,
            couplings: &[],
        };
        static SINK_DESC: ElementDesc = ElementDesc {
            name: "test-drain-sink",
            sinks: &SINKS,
            srcs: &[],
            props: &[],
            sched: SchedHint::Active,
            inputs: InputPolicy::Any,
            latency: LatencyDesc::NONE,
            make_default: None,
            io: false,
            couplings: &[],
        };

        struct DeferredIndexSrc {
            started: Arc<AtomicBool>,
            release_index: Arc<AtomicBool>,
            published: bool,
            unseekable: bool,
        }
        impl Element for DeferredIndexSrc {
            fn desc(&self) -> &'static ElementDesc {
                &SRC_DESC
            }
            fn start(&mut self, ctx: &mut Ctx) -> Result<(), CoreError> {
                if self.unseekable {
                    ctx.publish_serves(Serves { by: Addressed::No, remote: false });
                } else {
                    ctx.publish_serves(Serves::FILE);
                    ctx.will_index();
                }
                self.started.store(true, Ordering::Release);
                Ok(())
            }
            fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, CoreError> {
                if !self.unseekable && !self.published && self.release_index.load(Ordering::Acquire)
                {
                    self.published = true;
                    let mut idx = Index {
                        complete: true,
                        file_len: Some(100_000),
                        duration: Timestamp::from_secs(10),
                        ..Index::default()
                    };
                    idx.entries.push(IndexEntry::key(0, 0));
                    idx.entries.push(IndexEntry::key(1_000_000_000, 10_000));
                    ctx.publish_index(idx);
                }
                ctx.await_outside();
                Ok(Flow::Ok)
            }
        }
        struct IdleSink {
            block_pass: Arc<AtomicBool>,
        }
        impl Element for IdleSink {
            fn desc(&self) -> &'static ElementDesc {
                &SINK_DESC
            }
            fn process(
                &mut self,
                ctx: &mut Ctx,
                mut inputs: Inputs<'_>,
            ) -> Result<Flow, CoreError> {
                while self.block_pass.load(Ordering::Acquire) {
                    thread::sleep(std::time::Duration::from_millis(1));
                }
                while inputs.pop().is_some() {}
                ctx.await_outside();
                Ok(Flow::Ok)
            }
        }

        // Unseekable plan returns PlayError::Unseekable and disarms rebase on the active anchor
        // (NF8).
        {
            let started = Arc::new(AtomicBool::new(false));
            let mut pipeline = profluens_reactor::pipeline();
            let src = pipeline.add(DeferredIndexSrc {
                started: Arc::clone(&started),
                release_index: Arc::new(AtomicBool::new(false)),
                published: false,
                unseekable: true,
            });
            let sink = pipeline.add(IdleSink { block_pass: Arc::new(AtomicBool::new(false)) });
            pipeline.link(src.src(profluens_core::id::SrcPad(0)), sink.sink(SinkPad(0))).unwrap();
            let handles = CustomHandles {
                tracks: Vec::new(),
                duration: Some(Timestamp::from_secs(10)),
                frame_slot: None,
                cue_board: None,
                eq_handle: None,
                gain_element: None,
                audio_sink_element: None,
                subtitle_sink_element: None,
                video_buffer: None,
                audio_buffer: None,
                #[cfg(feature = "pipewire")]
                audio_shared: None,
                #[cfg(feature = "pipewire")]
                capture_renderer: None,
                rebuffer: RebufferConfig::default(),
            };
            let mut player = Player::start_pipeline(pipeline, handles).unwrap();
            let unseekable_anchor =
                GaplessAnchor::with_initial_base(BRANCH_AUDIO, false, Timestamp::from_secs(5));
            // Simulate item 2 with base_pts = 5s and attached SpliceState/anchor (NF8).
            player.timeline.reset_to(TimelineSegment {
                item_id: ItemId(2),
                base_pts: Timestamp::from_secs(5),
                start_pts: Timestamp::ZERO,
                duration: Some(Timestamp::from_secs(10)),
                tracks: Vec::new(),
                elements: Vec::new(),
            });
            player.announced_item = ItemId(2);
            player.splice = Some(Arc::new(Mutex::new(SpliceState {
                tails: TailIds {
                    video_entry: None,
                    video_vpp: None,
                    video_sink: None,
                    gpu_channel: None,
                    audio_join: None,
                    audio_stretch: None,
                    audio_eq: None,
                    audio_gain: None,
                    audio_sink: None,
                    subtitle_sink: None,
                },
                build_config: BranchBuildConfig {
                    use_hardware_decode: false,
                    video_decoder_factory: None,
                    audio_sample_rate: DEFAULT_AUDIO_RATE,
                    buffer_config: PlaybackBufferConfig::default(),
                    tracks: TrackSelection::default(),
                },
                control: Arc::clone(&player.control),
                timeline: Arc::clone(&player.timeline),
                active_item_id: ItemId(2),
                active_elements: Vec::new(),
                active_anchor: Arc::clone(&unseekable_anchor),
                buffers_by_item: Arc::clone(&player.buffers_by_item),
                pending_splices: VecDeque::new(),
                queued_next: None,
                deferred_queued_next: None,
                has_deferred_splice: Arc::new(AtomicBool::new(false)),
                pending_events: VecDeque::new(),
                pending_failed_errors: Vec::new(),
                failed_elements: Vec::new(),
                splice_in_edit: false,
                edit_cleared: false,
                pending_commit_anchor: None,
                signal: None,
                next_item_seq: 3,
                pre_commit_hook: None,
                #[cfg(test)]
                post_commit_before_swap_hook: None,
                last_splice_thread: None,
                fail_next_splice_start: false,
                hold_next_splice_start_ms: 0,
                skip_driver_splice: Arc::new(AtomicBool::new(false)),
                skip_driver_changing_once: Arc::new(AtomicBool::new(false)),
                force_busy_on_item: None,
                withhold_index: false,
            })));
            // Wait until run thread starts and source has published serves.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while std::time::Instant::now() < deadline
                && (player.control.position().is_none() || !started.load(Ordering::Acquire))
            {
                thread::sleep(std::time::Duration::from_millis(2));
            }
            let res = player.seek(Timestamp::from_secs(1), SeekMode::Accurate);
            assert!(
                matches!(res, Err(PlayError::Unseekable)),
                "NF8 regression: expected Unseekable, got {res:?}"
            );
            assert!(
                !unseekable_anchor.is_rebase_armed(),
                "NF8 regression: Unseekable left rebase_on_next_flush armed"
            );
            let (base_after, _) = player.timeline.base_and_frame_ns(ItemId(2));
            assert_eq!(base_after, Timestamp::from_secs(5), "Unseekable must not rebase timeline");
            player.stop();
        }

        // Deferred plan keeps base=5s until held seek commits, then rebases timeline to 0 (R2-4).
        {
            let started = Arc::new(AtomicBool::new(false));
            let release_index = Arc::new(AtomicBool::new(false));
            let block_sink = Arc::new(AtomicBool::new(false));
            let mut pipeline = profluens_reactor::pipeline();
            let src = pipeline.add(DeferredIndexSrc {
                started: Arc::clone(&started),
                release_index: Arc::clone(&release_index),
                published: false,
                unseekable: false,
            });
            let sink = pipeline.add(IdleSink { block_pass: Arc::clone(&block_sink) });
            pipeline.link(src.src(profluens_core::id::SrcPad(0)), sink.sink(SinkPad(0))).unwrap();
            let handles = CustomHandles {
                tracks: Vec::new(),
                duration: Some(Timestamp::from_secs(10)),
                frame_slot: None,
                cue_board: None,
                eq_handle: None,
                gain_element: None,
                audio_sink_element: None,
                subtitle_sink_element: None,
                video_buffer: None,
                audio_buffer: None,
                #[cfg(feature = "pipewire")]
                audio_shared: None,
                #[cfg(feature = "pipewire")]
                capture_renderer: None,
                rebuffer: RebufferConfig::default(),
            };
            let mut player = Player::start_pipeline(pipeline, handles).unwrap();
            let anchor =
                GaplessAnchor::with_initial_base(BRANCH_AUDIO, false, Timestamp::from_secs(5));
            player.timeline.reset_to(TimelineSegment {
                item_id: ItemId(2),
                base_pts: Timestamp::from_secs(5),
                start_pts: Timestamp::ZERO,
                duration: Some(Timestamp::from_secs(10)),
                tracks: Vec::new(),
                elements: Vec::new(),
            });
            player.announced_item = ItemId(2);
            player.splice = Some(Arc::new(Mutex::new(SpliceState {
                tails: TailIds {
                    video_entry: None,
                    video_vpp: None,
                    video_sink: None,
                    gpu_channel: None,
                    audio_join: None,
                    audio_stretch: None,
                    audio_eq: None,
                    audio_gain: None,
                    audio_sink: None,
                    subtitle_sink: None,
                },
                build_config: BranchBuildConfig {
                    use_hardware_decode: false,
                    video_decoder_factory: None,
                    audio_sample_rate: DEFAULT_AUDIO_RATE,
                    buffer_config: PlaybackBufferConfig::default(),
                    tracks: TrackSelection::default(),
                },
                control: Arc::clone(&player.control),
                timeline: Arc::clone(&player.timeline),
                active_item_id: ItemId(2),
                active_elements: Vec::new(),
                active_anchor: Arc::clone(&anchor),
                buffers_by_item: Arc::clone(&player.buffers_by_item),
                pending_splices: VecDeque::new(),
                queued_next: None,
                deferred_queued_next: None,
                has_deferred_splice: Arc::new(AtomicBool::new(false)),
                pending_events: VecDeque::new(),
                pending_failed_errors: Vec::new(),
                failed_elements: Vec::new(),
                splice_in_edit: false,
                edit_cleared: false,
                pending_commit_anchor: None,
                signal: None,
                next_item_seq: 3,
                pre_commit_hook: None,
                #[cfg(test)]
                post_commit_before_swap_hook: None,
                last_splice_thread: None,
                fail_next_splice_start: false,
                hold_next_splice_start_ms: 0,
                skip_driver_splice: Arc::new(AtomicBool::new(false)),
                skip_driver_changing_once: Arc::new(AtomicBool::new(false)),
                force_busy_on_item: None,
                withhold_index: false,
            })));

            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while std::time::Instant::now() < deadline
                && (player.control.position().is_none() || !started.load(Ordering::Acquire))
            {
                thread::sleep(std::time::Duration::from_millis(2));
            }

            let status = player.seek(Timestamp::from_secs(1), SeekMode::Accurate).unwrap();
            assert_eq!(status, SeekStatus::Deferred);
            assert!(anchor.is_rebase_armed());
            assert!(player.pending_rebase.is_some());
            // Before index publishes, timeline base must remain 5s.
            assert_eq!(player.timeline.base_and_frame_ns(ItemId(2)).0, Timestamp::from_secs(5));

            // Publish index so core's resolve_pending commits the held seek.
            release_index.store(true, Ordering::Release);
            player.control.wake();

            let resolve_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while std::time::Instant::now() < resolve_deadline {
                let _ = player.poll_event();
                if player.pending_rebase.is_none() {
                    break;
                }
                thread::sleep(std::time::Duration::from_millis(2));
            }
            assert!(
                player.pending_rebase.is_none(),
                "R2-4 regression: pending_rebase never resolved"
            );
            assert_eq!(
                player.timeline.base_and_frame_ns(ItemId(2)).0,
                Timestamp::ZERO,
                "R2-4 regression: deferred seek did not rebase timeline to 0"
            );

            // CommandError::Full disarms rebase_on_next_flush and keeps base (NF8).
            // Stall IdleSink inside process() so its command cursor stops advancing, then fill the
            // log.
            block_sink.store(true, Ordering::Release);
            player.control.wake();
            thread::sleep(std::time::Duration::from_millis(10));
            for _ in 0..(profluens_core::command::COMMAND_LOG_CAP * 2) {
                if matches!(
                    player.control.append(Request::SkipTo { to_time: Timestamp::ZERO }),
                    Err(CommandError::Full)
                ) {
                    break;
                }
            }
            player.timeline.reset_to(TimelineSegment {
                item_id: ItemId(2),
                base_pts: Timestamp::from_secs(5),
                start_pts: Timestamp::ZERO,
                duration: Some(Timestamp::from_secs(10)),
                tracks: Vec::new(),
                elements: Vec::new(),
            });
            let cmd_err = player.seek(Timestamp::from_secs(1), SeekMode::Accurate);
            block_sink.store(false, Ordering::Release);
            assert!(
                matches!(cmd_err, Err(PlayError::Command(CommandError::Full))),
                "NF8 regression: expected Full, got {cmd_err:?}"
            );
            assert!(!anchor.is_rebase_armed());
            assert_eq!(player.timeline.base_and_frame_ns(ItemId(2)).0, Timestamp::from_secs(5));
            player.stop();
        }
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn post_splice_window_local_back_routes_through_source_seek_and_rejects_item_left() {
        use profluens_core::buffer::BufferFlags;
        use profluens_core::harness::Harness;
        use profluens_core_elements::flow::PlaybackBuffer;

        let dir = std::env::temp_dir().join(format!("pf-play-nf4-route-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path_1 = dir.join("r1.wav");
        write_ramped_wav(&path_1, 96_000);

        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            ..PlayerConfig::default()
        };
        let mut player = Player::open_file(&path_1, config).unwrap();
        let mut renderer = player.take_capture_renderer().unwrap();
        let mut scratch = [0.0f32; 512];
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let _ = renderer.render(&mut scratch);
            let pos = player.control().position();
            if pos.is_some() && pos >= Timestamp::from_millis(200) {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        let pos_before = player.control().position();
        assert!(
            pos_before.is_some() && pos_before >= Timestamp::from_millis(200),
            "expected audible playback past 200ms so seeking to 50ms is backward, got {pos_before:?}"
        );

        // Populate item 1's PlaybackBuffer with live keys so plan_skip WOULD choose LocalBack if
        // has_committed_splice_ahead were missing (NF4).
        let (buf_elem, audio_buf) = PlaybackBuffer::new(PlaybackBufferConfig {
            all_keyframes: true,
            ..PlaybackBufferConfig::default()
        });
        let mut buf_harness = Harness::new(buf_elem);
        for pts_ms in [0u64, 50, 100, 150, 200, 250, 300] {
            let mut pkt = buf_harness.alloc(b"PKT!");
            pkt.pts = Timestamp::from_millis(pts_ms);
            pkt.duration = Timestamp::from_millis(50);
            pkt.flags.insert(BufferFlags::KEYFRAME);
            buf_harness.push(pkt).unwrap();
            let _ = buf_harness.pull(PlaybackBuffer::OUT);
        }
        let existing_scope =
            lookup_item_buffers(&player.buffers_by_item, ItemId(1)).unwrap().branch_scope.clone();
        push_item_buffers(
            &player.buffers_by_item,
            ItemId(1),
            ItemBuffers {
                video: None,
                audio: Some(audio_buf.clone()),
                branch_scope: existing_scope,
            },
        );

        // Simulate post-splice window: active_item_id advanced to ItemId(2) (base=2s) while audible
        // position is still inside ItemId(1) (base=0s).
        player.timeline.register_segment(TimelineSegment {
            item_id: ItemId(2),
            base_pts: Timestamp::from_secs(2),
            start_pts: Timestamp::ZERO,
            duration: Some(Timestamp::from_secs(1)),
            tracks: Vec::new(),
            elements: Vec::new(),
        });
        {
            let mut guard = player.splice.as_ref().unwrap().lock().unwrap();
            guard.active_item_id = ItemId(2);
            guard.active_anchor =
                GaplessAnchor::with_initial_base(BRANCH_AUDIO, false, Timestamp::from_secs(2));
        }

        // Back seek to 50ms (covered by item 1 keys) must NOT take LocalBack; must route to
        // SourceSeek and return ItemLeft (NF4, R2-3).
        let res = player.seek_smart(Timestamp::from_millis(50), SeekSnap::Accurate);
        assert!(
            matches!(res, Err(PlayError::ItemLeft { item_id: ItemId(1), .. })),
            "NF4 regression: expected ItemLeft via SourceSeek routing, got {res:?}"
        );
        assert!(
            !audio_buf.has_pending_seek(),
            "NF4 regression: LocalBack armed item 1 buffer inside post-splice window"
        );

        player.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn element_panic_and_run_thread_panic_surface_typed_error_events() {
        use profluens_core::batch::Inputs;
        use profluens_core::ctx::Ctx;
        use profluens_core::element::{
            Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
        };
        use profluens_core::format::OfferDesc;

        static WILDCARD: [OfferDesc; 1] = [OfferDesc::wildcard()];
        static SRCS: [PadDesc; 1] = [PadDesc { name: "src", offers: &WILDCARD }];
        static SINKS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &WILDCARD }];
        static PANIC_SRC_DESC: ElementDesc = ElementDesc {
            name: "test-panic-src",
            sinks: &[],
            srcs: &SRCS,
            props: &[],
            sched: SchedHint::Active,
            inputs: InputPolicy::None,
            latency: LatencyDesc::NONE,
            make_default: None,
            io: false,
            couplings: &[],
        };
        static IDLE_SINK_DESC: ElementDesc = ElementDesc {
            name: "test-panic-sink",
            sinks: &SINKS,
            srcs: &[],
            props: &[],
            sched: SchedHint::Active,
            inputs: InputPolicy::Any,
            latency: LatencyDesc::NONE,
            make_default: None,
            io: false,
            couplings: &[],
        };

        struct PanicSrc {
            should_panic: bool,
            started: Arc<AtomicBool>,
        }
        impl Element for PanicSrc {
            fn desc(&self) -> &'static ElementDesc {
                &PANIC_SRC_DESC
            }
            fn start(&mut self, _ctx: &mut Ctx) -> Result<(), CoreError> {
                self.started.store(true, Ordering::Release);
                Ok(())
            }
            fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, CoreError> {
                if self.should_panic {
                    panic!("deliberate element panic for C-N6");
                }
                ctx.await_outside();
                Ok(Flow::Ok)
            }
        }
        struct QuietSink;
        impl Element for QuietSink {
            fn desc(&self) -> &'static ElementDesc {
                &IDLE_SINK_DESC
            }
            fn process(
                &mut self,
                ctx: &mut Ctx,
                mut inputs: Inputs<'_>,
            ) -> Result<Flow, CoreError> {
                while inputs.pop().is_some() {}
                ctx.await_outside();
                Ok(Flow::Ok)
            }
        }

        let make_handles = || CustomHandles {
            tracks: Vec::new(),
            duration: None,
            frame_slot: None,
            cue_board: None,
            eq_handle: None,
            gain_element: None,
            audio_sink_element: None,
            subtitle_sink_element: None,
            video_buffer: None,
            audio_buffer: None,
            #[cfg(feature = "pipewire")]
            audio_shared: None,
            #[cfg(feature = "pipewire")]
            capture_renderer: None,
            rebuffer: RebufferConfig::default(),
        };

        // 1. Real element panic in process() surfaces CoreError::GroupPanicked via
        //    PlayerEvent::Error (C-N6).
        {
            let mut pipe = profluens_reactor::pipeline();
            let src = pipe
                .add(PanicSrc { should_panic: true, started: Arc::new(AtomicBool::new(false)) });
            let sink = pipe.add(QuietSink);
            pipe.link(src.src(profluens_core::id::SrcPad(0)), sink.sink(SinkPad(0))).unwrap();
            let mut player = Player::start_pipeline(pipe, make_handles()).unwrap();
            let mut saw_group_panic = false;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                if let Some(PlayerEvent::Error(err)) = player.poll_event()
                    && matches!(*err, PlayError::Core(CoreError::GroupPanicked { .. }))
                {
                    saw_group_panic = true;
                    break;
                }
                thread::sleep(std::time::Duration::from_millis(2));
            }
            assert!(
                saw_group_panic,
                "C-N6 regression: element panic in process() never surfaced as GroupPanicked"
            );
            player.stop();
        }

        // 2. Real panic on the run thread itself surfaces PlayError::RunPanicked (C-N6).
        {
            let started = Arc::new(AtomicBool::new(false));
            let mut pipe = profluens_reactor::pipeline();
            let src = pipe.add(PanicSrc { should_panic: false, started: Arc::clone(&started) });
            let sink = pipe.add(QuietSink);
            pipe.link(src.src(profluens_core::id::SrcPad(0)), sink.sink(SinkPad(0))).unwrap();
            let mut player = Player::start_pipeline(pipe, make_handles()).unwrap();
            let start_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while std::time::Instant::now() < start_deadline && !started.load(Ordering::Acquire) {
                thread::sleep(std::time::Duration::from_millis(2));
            }
            assert!(started.load(Ordering::Acquire), "pipeline never entered run()");
            player.control.edit_then(
                |_| {
                    panic!("deliberate run-thread panic for C-N6");
                },
                |_| {},
            );
            player.control.wake_driver();
            let mut saw_run_panicked = false;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                if let Some(PlayerEvent::Error(err)) = player.poll_event()
                    && matches!(*err, PlayError::RunPanicked)
                {
                    saw_run_panicked = true;
                    break;
                }
                thread::sleep(std::time::Duration::from_millis(2));
            }
            assert!(
                saw_run_panicked,
                "C-N6 regression: run-thread panic never surfaced as PlayError::RunPanicked"
            );
            player.stop();
        }
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn change_failed_rollback_revives_anchor_for_seeks_and_queue_next() {
        let dir = std::env::temp_dir().join(format!("pf-play-r33-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path_1 = dir.join("survive.wav");
        let path_2 = dir.join("retry_next.wav");
        write_ramped_wav(&path_1, 480_000);
        write_ramped_neg_wav(&path_2, 48_000);

        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            ..PlayerConfig::default()
        };
        let mut player = Player::open_file(&path_1, config).unwrap();
        let mut renderer = player.take_capture_renderer().unwrap();
        let mut scratch = [0.0f32; 512];
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && player.control().position().is_none() {
            let _ = renderer.render(&mut scratch);
            thread::sleep(Duration::from_millis(2));
        }

        // Simulate a committed splice that retired item 1's anchor, then rolled back via
        // ChangeFailed (R3-3).
        let splice_arc = Arc::clone(player.splice.as_ref().unwrap());
        {
            let mut guard = splice_arc.lock().unwrap();
            let old_anchor = Arc::clone(&guard.active_anchor);
            let old_elements = guard.active_elements.clone();
            // A splice is committed only for an item at its end.
            old_anchor.mark_branch_eos(StampKind::Audio, old_anchor.seek_gen());
            old_anchor.retire();
            let fake_new_anchor = GaplessAnchor::new(BRANCH_AUDIO, false);
            guard.active_item_id = ItemId(2);
            guard.active_elements = Vec::new();
            guard.active_anchor = fake_new_anchor;
            guard.pending_splices.push_back(PendingSplice {
                change_id: 77,
                old_item_id: ItemId(1),
                old_elements,
                old_anchor,
                old_segment: None,
                old_chapters: Vec::new(),
                seek_gen: 0,
                new_item_id: ItemId(2),
                new_elements: Vec::new(),
            });
        }
        settle_pending_change(&splice_arc, 77, false);

        // After ChangeFailed rollback, anchor keeps ended_mask and Ended (R4-6), so
        // queue_next_file returns TooLate until a seek flushes it back to Playing (R3-3, R4-6).
        assert!(
            matches!(player.queue_next_file(&path_2), Err(PlayError::TooLate)),
            "R4-6 regression: rolled-back ended anchor accepted queue_next_file before seek"
        );

        // Backward seek to 0 always flushes (unlike a forward seek that may plan Skip) (R6-4).
        let status = player.seek(Timestamp::ZERO, SeekMode::Accurate).unwrap();
        assert!(matches!(status, SeekStatus::Dispatched | SeekStatus::Deferred));
        let settle_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < settle_deadline {
            let _ = renderer.render(&mut scratch);
            let _ = player.poll_event();
            if splice_arc.lock().unwrap().active_anchor.state()
                == crate::gapless::AnchorState::Playing
                && player.control().settled()
            {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        let queued_id = player.queue_next_file(&path_2).expect(
            "R3-3 regression: queue_next_file returned TooLate after seeking revived anchor",
        );
        assert_eq!(queued_id, ItemId(2));

        let mut samples = Vec::new();
        let play_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < play_deadline && samples.len() < 4800 {
            let frames = renderer.render(&mut scratch);
            for idx in 0..frames {
                samples.push(scratch[idx * 2]);
            }
            let _ = player.poll_event();
            if frames == 0 {
                thread::sleep(Duration::from_millis(1));
            }
        }
        assert!(
            samples.len() >= 2400 && samples[1200] > 0.02,
            "R3-3 regression: revived item 1 played silence after seek (len={}, sample={:?})",
            samples.len(),
            samples.get(1200)
        );

        player.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deferred_rebase_race_and_second_seek_before_poll_apply_rebase() {
        use profluens_core::batch::Inputs;
        use profluens_core::ctx::Ctx;
        use profluens_core::element::{
            Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
        };
        use profluens_core::format::OfferDesc;
        use profluens_core::pipeline::{Index, IndexEntry, Serves};

        static WILDCARD: [OfferDesc; 1] = [OfferDesc::wildcard()];
        static SRCS: [PadDesc; 1] = [PadDesc { name: "src", offers: &WILDCARD }];
        static SINKS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &WILDCARD }];
        static SRC_DESC: ElementDesc = ElementDesc {
            name: "test-r35-src",
            sinks: &[],
            srcs: &SRCS,
            props: &[],
            sched: SchedHint::Active,
            inputs: InputPolicy::None,
            latency: LatencyDesc::NONE,
            make_default: None,
            io: false,
            couplings: &[],
        };
        static SINK_DESC: ElementDesc = ElementDesc {
            name: "test-r35-sink",
            sinks: &SINKS,
            srcs: &[],
            props: &[],
            sched: SchedHint::Active,
            inputs: InputPolicy::Any,
            latency: LatencyDesc::NONE,
            make_default: None,
            io: false,
            couplings: &[],
        };

        struct DeferredSrc {
            started: Arc<AtomicBool>,
            release_index: Arc<AtomicBool>,
            published: bool,
        }
        impl Element for DeferredSrc {
            fn desc(&self) -> &'static ElementDesc {
                &SRC_DESC
            }
            fn start(&mut self, ctx: &mut Ctx) -> Result<(), CoreError> {
                ctx.publish_serves(Serves::FILE);
                ctx.will_index();
                self.started.store(true, Ordering::Release);
                Ok(())
            }
            fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, CoreError> {
                if !self.published && self.release_index.load(Ordering::Acquire) {
                    self.published = true;
                    let mut idx = Index {
                        complete: true,
                        file_len: Some(100_000),
                        duration: Timestamp::from_secs(10),
                        ..Index::default()
                    };
                    idx.entries.push(IndexEntry::key(0, 0));
                    idx.entries.push(IndexEntry::key(1_000_000_000, 10_000));
                    idx.entries.push(IndexEntry::key(2_000_000_000, 20_000));
                    ctx.publish_index(idx);
                }
                ctx.await_outside();
                Ok(Flow::Ok)
            }
        }
        struct QuietSink;
        impl Element for QuietSink {
            fn desc(&self) -> &'static ElementDesc {
                &SINK_DESC
            }
            fn process(
                &mut self,
                ctx: &mut Ctx,
                mut inputs: Inputs<'_>,
            ) -> Result<Flow, CoreError> {
                while inputs.pop().is_some() {}
                ctx.await_outside();
                Ok(Flow::Ok)
            }
        }

        let started = Arc::new(AtomicBool::new(false));
        let release_index = Arc::new(AtomicBool::new(false));
        let mut pipe = profluens_reactor::pipeline();
        let src = pipe.add(DeferredSrc {
            started: Arc::clone(&started),
            release_index: Arc::clone(&release_index),
            published: false,
        });
        let sink = pipe.add(QuietSink);
        pipe.link(src.src(profluens_core::id::SrcPad(0)), sink.sink(SinkPad(0))).unwrap();
        let handles = CustomHandles {
            tracks: Vec::new(),
            duration: Some(Timestamp::from_secs(10)),
            frame_slot: None,
            cue_board: None,
            eq_handle: None,
            gain_element: None,
            audio_sink_element: None,
            subtitle_sink_element: None,
            video_buffer: None,
            audio_buffer: None,
            #[cfg(feature = "pipewire")]
            audio_shared: None,
            #[cfg(feature = "pipewire")]
            capture_renderer: None,
            rebuffer: RebufferConfig::default(),
        };
        let mut player = Player::start_pipeline(pipe, handles).unwrap();
        let anchor = GaplessAnchor::with_initial_base(BRANCH_AUDIO, false, Timestamp::from_secs(5));
        // Timeline has item 1 [0..5s] and item 2 [5..15s]; active item is item 2 (R3-5).
        player.timeline.reset_to(TimelineSegment {
            item_id: ItemId(1),
            base_pts: Timestamp::ZERO,
            start_pts: Timestamp::ZERO,
            duration: Some(Timestamp::from_secs(5)),
            tracks: Vec::new(),
            elements: Vec::new(),
        });
        player.timeline.register_segment(TimelineSegment {
            item_id: ItemId(2),
            base_pts: Timestamp::from_secs(5),
            start_pts: Timestamp::ZERO,
            duration: Some(Timestamp::from_secs(10)),
            tracks: Vec::new(),
            elements: Vec::new(),
        });
        player.announced_item = ItemId(2);
        player.splice = Some(Arc::new(Mutex::new(SpliceState {
            tails: TailIds {
                video_entry: None,
                video_vpp: None,
                video_sink: None,
                gpu_channel: None,
                audio_join: None,
                audio_stretch: None,
                audio_eq: None,
                audio_gain: None,
                audio_sink: None,
                subtitle_sink: None,
            },
            build_config: BranchBuildConfig {
                use_hardware_decode: false,
                video_decoder_factory: None,
                audio_sample_rate: DEFAULT_AUDIO_RATE,
                buffer_config: PlaybackBufferConfig::default(),
                tracks: TrackSelection::default(),
            },
            control: Arc::clone(&player.control),
            timeline: Arc::clone(&player.timeline),
            active_item_id: ItemId(2),
            active_elements: Vec::new(),
            active_anchor: Arc::clone(&anchor),
            buffers_by_item: Arc::clone(&player.buffers_by_item),
            pending_splices: VecDeque::new(),
            queued_next: None,
            deferred_queued_next: None,
            has_deferred_splice: Arc::new(AtomicBool::new(false)),
            pending_events: VecDeque::new(),
            pending_failed_errors: Vec::new(),
            failed_elements: Vec::new(),
            splice_in_edit: false,
            edit_cleared: false,
            pending_commit_anchor: None,
            signal: None,
            next_item_seq: 3,
            pre_commit_hook: None,
            #[cfg(test)]
            post_commit_before_swap_hook: None,
            last_splice_thread: None,
            fail_next_splice_start: false,
            hold_next_splice_start_ms: 0,
            skip_driver_splice: Arc::new(AtomicBool::new(false)),
            skip_driver_changing_once: Arc::new(AtomicBool::new(false)),
            force_busy_on_item: None,
            withhold_index: false,
        })));

        let start_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < start_deadline
            && (player.control.position().is_none() || !started.load(Ordering::Acquire))
        {
            thread::sleep(std::time::Duration::from_millis(2));
        }

        // First seek to item 2's 1s is held (Deferred) while index is unpublished.
        let first = player.seek(Timestamp::from_secs(6), SeekMode::Accurate).unwrap();
        assert_eq!(first, SeekStatus::Deferred);
        assert!(player.pending_rebase.is_some());
        assert!(anchor.is_rebase_armed());

        // An ItemLeft seek while core is still holding the first seek must NOT drop pending_rebase
        // or disarm the anchor (R6-2).
        let item_left = player.seek(Timestamp::from_secs(1), SeekMode::Accurate);
        assert!(
            matches!(item_left, Err(PlayError::ItemLeft { item_id: ItemId(1), .. })),
            "expected ItemLeft for 1s seek while active item is 2 (base 5s), got {item_left:?}"
        );
        assert!(
            player.pending_rebase.is_some(),
            "R6-2 regression: ItemLeft seek dropped pending_rebase while held seek is still in core"
        );
        assert!(
            anchor.is_rebase_armed(),
            "R6-2 regression: ItemLeft seek disarmed anchor while held seek is still in core"
        );

        // A7-N2: a superseding seek that needs no rebase must clear pending_rebase and disarm the
        // old anchor instead of leaving a stale PendingRebase alive for a later seek_gen move.
        {
            let stale_anchor = GaplessAnchor::new(1, false);
            stale_anchor.arm_rebase_on_flush(true);
            player.timeline.update_base(ItemId(2), Timestamp::ZERO);
            player.pending_rebase = Some(PendingRebase {
                item_id: ItemId(2),
                anchor: Arc::clone(&stale_anchor),
                pre_seek_gen: player.control.seek_gen(),
                same_item: true,
            });
            let superseded = player.seek(Timestamp::from_secs(2), SeekMode::Accurate).unwrap();
            assert_eq!(superseded, SeekStatus::Deferred);
            assert!(
                player.pending_rebase.is_none(),
                "A7-N2 regression: superseding seek left stale pending_rebase alive"
            );
            assert!(
                !stale_anchor.is_rebase_armed(),
                "A7-N2 regression: superseding seek failed to disarm old anchor"
            );
            // Restore item 2 base=5s and re-issue the held rebasing seek for the R3-4/R3-5 checks.
            player.timeline.update_base(ItemId(2), Timestamp::from_secs(5));
            let reissued = player.seek(Timestamp::from_secs(6), SeekMode::Accurate).unwrap();
            assert_eq!(reissued, SeekStatus::Deferred);
            assert!(player.pending_rebase.is_some());
            assert!(anchor.is_rebase_armed());
        }

        // Publish index so core commits the held seek (bumping seek_gen to 1 and position to 1s),
        // WITHOUT calling poll_event() first (R3-5).
        release_index.store(true, Ordering::Release);
        player.control.wake();
        let commit_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < commit_deadline && player.control.seek_gen() == 0 {
            thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(player.control.seek_gen() >= 1);

        // First exercise the exact R3-4 race: first_gen observed stale (0) while commit already
        // cleared pending() and bumped seek_gen to 1. Clone pending_rebase to verify R3-4 then
        // restore base=5s and pending_rebase to also verify R3-5 on a second seek before poll.
        {
            let saved_pre = player.pending_rebase.as_ref().unwrap().pre_seek_gen;
            player.apply_pending_rebase_observed(saved_pre);
            assert_eq!(
                player.timeline.base_and_frame_ns(ItemId(2)).0,
                Timestamp::ZERO,
                "R3-4 race dropped timeline rebase when first_gen was stale and pending() was None"
            );
            // Restore pre-rebase state to verify R3-5 via second seek before poll_event().
            player.timeline.reset_to(TimelineSegment {
                item_id: ItemId(1),
                base_pts: Timestamp::ZERO,
                start_pts: Timestamp::ZERO,
                duration: Some(Timestamp::from_secs(5)),
                tracks: Vec::new(),
                elements: Vec::new(),
            });
            player.timeline.register_segment(TimelineSegment {
                item_id: ItemId(2),
                base_pts: Timestamp::from_secs(5),
                start_pts: Timestamp::ZERO,
                duration: Some(Timestamp::from_secs(10)),
                tracks: Vec::new(),
                elements: Vec::new(),
            });
            player.pending_rebase = Some(PendingRebase {
                item_id: ItemId(2),
                anchor: Arc::clone(&anchor),
                pre_seek_gen: saved_pre,
                same_item: true,
            });
        }

        // Immediately send a second seek (e.g. next drag event) BEFORE poll_event().
        // Without R3-5, current_item() resolves against stale base=5s -> ItemId(1) ->
        // Err(ItemLeft).
        let second = player.seek(Timestamp::from_secs(2), SeekMode::Accurate);
        assert!(
            second.is_ok(),
            "R3-5 regression: second seek before poll_event failed instead of applying rebase: {second:?}"
        );
        assert_eq!(
            player.timeline.base_and_frame_ns(ItemId(2)).0,
            Timestamp::ZERO,
            "R3-5 regression: timeline was not rebased to 0"
        );
        assert!(
            !matches!(
                player.poll_event(),
                Some(PlayerEvent::TrackChanged { item_id: ItemId(1), .. })
            ),
            "R3-5 regression: spurious TrackChanged(1) emitted after rebase"
        );

        player.stop();
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn pre_commit_seek_cancels_splice_rewinds_unlinked_file_and_defers_local_seek() {
        let dir = std::env::temp_dir().join(format!("pf-play-r36-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path_1 = dir.join("item1.wav");
        let path_2 = dir.join("item2_unlinked.wav");
        // 20 s of item 1 are more than fits between the file and a paused sink, so it is not at its
        // end before queue_next_file runs (R6-4).
        write_ramped_wav(&path_1, 960_000);
        write_ramped_neg_wav(&path_2, 48_000);

        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            start_paused: true,
            buffer_config: PlaybackBufferConfig {
                max_ahead_ns: 200_000_000,
                ..PlaybackBufferConfig::default()
            },
            ..PlayerConfig::default()
        };
        // Install pre_commit_hook before the run thread starts (A10-N1).
        let hook_fired = Arc::new(AtomicBool::new(false));
        let hook_fired_cb = Arc::clone(&hook_fired);
        let mut player = Player::open_file_with_splice_setup(&path_1, config, |splice_arc| {
            let mut guard = splice_arc.lock().unwrap();
            let ctrl_for_hook = Arc::clone(&guard.control);
            guard.pre_commit_hook = Some(Box::new(move || {
                // Simulate a seek bumping control.seek_gen() while ended_mask stays set (R2-5,
                // R3-6).
                let flushed = ctrl_for_hook.branch_flush(Timestamp::ZERO, &[], &[]);
                assert!(flushed.is_ok(), "branch_flush failed in pre_commit_hook: {flushed:?}");
                hook_fired_cb.store(true, Ordering::Release);
            }));
        })
        .unwrap();
        let mut renderer = player.take_capture_renderer().unwrap();
        let mut scratch = [0.0f32; 512];

        // Queue item 2 then delete it from disk so CancelledBySeek CANNOT reopen by path (R3-6).
        let id_two = player.queue_next_file(&path_2).unwrap();
        assert_eq!(id_two, ItemId(2));
        std::fs::remove_file(&path_2).unwrap();

        // Wait for the run thread to enter pipeline.run() so control.branch_flush succeeds (not
        // NotRunning).
        let run_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < run_deadline {
            let _ = player.poll_event();
            if player.control().is_paused() {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert!(player.control().is_paused(), "run thread did not enter paused run");

        // Local seeks (LocalThrough/LocalBack, not just SourceSeek) must defer during
        // splice_in_edit (R3-6).
        {
            use profluens_core::buffer::BufferFlags;
            use profluens_core::harness::Harness;
            use profluens_core_elements::flow::PlaybackBuffer;

            let orig_bufs = lookup_item_buffers(&player.buffers_by_item, ItemId(1)).unwrap();
            let (buf_elem, fake_audio) = PlaybackBuffer::new(PlaybackBufferConfig {
                all_keyframes: true,
                ..PlaybackBufferConfig::default()
            });
            let mut buf_harness = Harness::new(buf_elem);
            for pts_ms in [0u64, 50, 100, 150, 200, 250, 300] {
                let mut pkt = buf_harness.alloc(b"PKT!");
                pkt.pts = Timestamp::from_millis(pts_ms);
                pkt.duration = Timestamp::from_millis(50);
                pkt.flags.insert(BufferFlags::KEYFRAME);
                buf_harness.push(pkt).unwrap();
                let _ = buf_harness.pull(PlaybackBuffer::OUT);
            }
            push_item_buffers(
                &player.buffers_by_item,
                ItemId(1),
                ItemBuffers {
                    video: None,
                    audio: Some(fake_audio),
                    branch_scope: orig_bufs.branch_scope.clone(),
                },
            );
            {
                let mut guard = player.splice.as_ref().unwrap().lock().unwrap();
                guard.splice_in_edit = true;
            }
            let local_deferred =
                player.seek_smart(Timestamp::from_millis(100), SeekSnap::Accurate).unwrap();
            assert!(
                matches!(local_deferred, SmartSeekOutcome::Deferred { .. }),
                "local seek bypassed splice_in_edit, got {local_deferred:?}"
            );
            player.pending_initial_seek = None;
            {
                let mut guard = player.splice.as_ref().unwrap().lock().unwrap();
                guard.splice_in_edit = false;
            }
            push_item_buffers(&player.buffers_by_item, ItemId(1), (*orig_bufs).clone());
        }

        // Exercise the R2-5 pre-commit recheck deterministically on the run thread using
        // pre_commit_hook installed before the run thread started (R2-5, R3-6, A10-N1).
        let splice_arc = Arc::clone(player.splice.as_ref().unwrap());
        {
            let guard = splice_arc.lock().unwrap();
            // Trigger the real SpliceSignal -> driver_hook -> splice_next_on_run_thread path.
            guard.active_anchor.mark_branch_eos(StampKind::Audio, guard.active_anchor.seek_gen());
        }
        let wait_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < wait_deadline {
            if hook_fired.load(Ordering::Acquire) && !splice_arc.lock().unwrap().splice_in_edit {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert!(hook_fired.load(Ordering::Acquire), "pre_commit_hook never ran");

        // Verify CancelledBySeek restored the unlinked item via cloned/rewound File and forced
        // has_next true even while ended_mask had BRANCH_AUDIO set (R3-6), and did NOT commit
        // (R2-5).
        {
            let guard = splice_arc.lock().unwrap();
            assert_eq!(
                guard.active_item_id,
                ItemId(1),
                "R2-5 regression: splice committed despite seek_gen bump before commit"
            );
            assert!(
                guard.queued_next.is_some(),
                "R3-6 regression: cancelled splice silently dropped unlinked queued item"
            );
            assert!(
                guard.active_anchor.should_hold_eos(),
                "R3-6 regression: has_next was not forced back on cancelled splice"
            );
        }

        // A seek to 0 flushes item 1, which plays on into item 2 (from the rewound cloned FD!).
        player.seek(Timestamp::ZERO, SeekMode::Accurate).unwrap();
        player.play();
        let mut saw_item_two_audio = false;
        let mut saw_eos = false;
        let play_deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < play_deadline {
            let frames = renderer.render(&mut scratch);
            if frames > 0 && scratch[..frames * 2].iter().any(|sample| *sample < -0.1) {
                saw_item_two_audio = true;
            }
            while let Some(event) = player.poll_event() {
                if matches!(event, PlayerEvent::Eos) {
                    saw_eos = true;
                }
            }
            if saw_item_two_audio && saw_eos {
                break;
            }
            if frames == 0 {
                thread::sleep(Duration::from_millis(1));
            }
        }
        assert!(
            saw_item_two_audio,
            "R3-6 regression: rewound unlinked item 2 never played after cancelled splice"
        );
        assert!(saw_eos);

        player.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn av_rebuffer_recovers_when_video_hits_byte_cap_before_audio() {
        use profluens_core::batch::Inputs;
        use profluens_core::buffer::BufferFlags;
        use profluens_core::ctx::Ctx;
        use profluens_core::element::{
            Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
        };
        use profluens_core::format::OfferDesc;
        use profluens_core::harness::Harness;
        use profluens_core_elements::flow::PlaybackBuffer;

        static WILDCARD: [OfferDesc; 1] = [OfferDesc::wildcard()];
        static SRCS: [PadDesc; 1] = [PadDesc { name: "src", offers: &WILDCARD }];
        static SINKS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &WILDCARD }];
        static SRC_DESC: ElementDesc = ElementDesc {
            name: "rebuf-src",
            sinks: &[],
            srcs: &SRCS,
            props: &[],
            sched: SchedHint::Active,
            inputs: InputPolicy::None,
            latency: LatencyDesc::NONE,
            make_default: None,
            io: false,
            couplings: &[],
        };
        static SINK_DESC: ElementDesc = ElementDesc {
            name: "rebuf-sink",
            sinks: &SINKS,
            srcs: &[],
            props: &[],
            sched: SchedHint::Active,
            inputs: InputPolicy::Any,
            latency: LatencyDesc::NONE,
            make_default: None,
            io: false,
            couplings: &[],
        };
        struct IdleSrc;
        impl Element for IdleSrc {
            fn desc(&self) -> &'static ElementDesc {
                &SRC_DESC
            }
            fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, CoreError> {
                ctx.await_outside();
                Ok(Flow::Ok)
            }
        }
        struct IdleSink;
        impl Element for IdleSink {
            fn desc(&self) -> &'static ElementDesc {
                &SINK_DESC
            }
            fn process(
                &mut self,
                ctx: &mut Ctx,
                mut inputs: Inputs<'_>,
            ) -> Result<Flow, CoreError> {
                while inputs.pop().is_some() {}
                ctx.await_outside();
                Ok(Flow::Ok)
            }
        }

        // Video buffer has a 4 KiB ahead cap so it hits ahead_full at ~500ms while audio
        // buffer is NOT full and stays below recovery_ms (2000ms) (R3-8, SK-S13).
        let (vid_elem, vid_handle) = PlaybackBuffer::new(PlaybackBufferConfig {
            max_ahead_bytes: 4096,
            max_ahead_ns: 10_000_000_000,
            all_keyframes: true,
            ..PlaybackBufferConfig::default()
        });
        let (aud_elem, aud_handle) = PlaybackBuffer::new(PlaybackBufferConfig {
            max_ahead_bytes: 1024 * 1024,
            max_ahead_ns: 10_000_000_000,
            all_keyframes: true,
            ..PlaybackBufferConfig::default()
        });
        let mut vid_harness = Harness::new(vid_elem);
        let mut aud_harness = Harness::new(aud_elem);

        let mut pipe = profluens_reactor::pipeline();
        let src = pipe.add(IdleSrc);
        let sink = pipe.add(IdleSink);
        pipe.link(src.src(profluens_core::id::SrcPad(0)), sink.sink(SinkPad(0))).unwrap();

        let rebuffer_cfg = RebufferConfig {
            start_default_ms: 400,
            start_fast_ms: 400,
            stall_floor_ms: 200,
            recovery_ms: 2000,
            ..RebufferConfig::default()
        };
        let handles = CustomHandles {
            tracks: Vec::new(),
            duration: Some(Timestamp::from_secs(60)),
            frame_slot: None,
            cue_board: None,
            eq_handle: None,
            gain_element: None,
            audio_sink_element: None,
            subtitle_sink_element: None,
            video_buffer: Some(vid_handle.clone()),
            audio_buffer: Some(aud_handle.clone()),
            #[cfg(feature = "pipewire")]
            audio_shared: None,
            #[cfg(feature = "pipewire")]
            capture_renderer: None,
            rebuffer: rebuffer_cfg,
        };
        let mut player = Player::start_pipeline(pipe, handles).unwrap();

        // Transition RebufferMachine Starting -> Playing by filling both buffers past 400ms
        // (pushing 40 > EMIT_BATCH_LIMIT=32 packets so 8 remain ahead), then drain to 0ms (SK-S13).
        let push_ahead_pair = |harness: &mut Harness, payload: &[u8]| {
            let mut batch = profluens_core::batch::Batch::new(profluens_core::id::FormatId(0));
            for idx in 0..40u64 {
                let mut pkt = harness.alloc(payload);
                pkt.pts = Timestamp::from_millis(idx * 100);
                pkt.duration = Timestamp::from_millis(100);
                pkt.flags.insert(BufferFlags::KEYFRAME);
                batch.push(pkt);
            }
            harness.push_batch(batch).unwrap();
        };
        push_ahead_pair(&mut vid_harness, &[0x11u8; 4]);
        push_ahead_pair(&mut aud_harness, &[0x22u8; 4]);
        for _ in 0..4 {
            let _ = player.poll_event();
        }
        assert_eq!(player.rebuffer.state(), crate::rebuffer::RebufferState::Playing);

        // Drain both buffers to 0ms ahead so Player::step_rebuffer pauses for buffering (SK-S13).
        while vid_harness.pull(PlaybackBuffer::OUT).is_some() {
            let _ = vid_harness.crank();
        }
        while aud_harness.pull(PlaybackBuffer::OUT).is_some() {
            let _ = aud_harness.crank();
        }
        let mut saw_stall = false;
        for _ in 0..8 {
            if matches!(player.poll_event(), Some(PlayerEvent::Buffering { buffering: true, .. })) {
                saw_stall = true;
                break;
            }
        }
        assert!(saw_stall, "SK-S13 regression: Player never entered buffering on empty buffers");
        assert!(player.buffering_paused.load(Ordering::Acquire));

        // 2. Push 40 audio packets (8 ahead = 350ms < 2000ms recovery, not full) and saturate
        // video's 4 KiB ahead cap so vid.ahead_full becomes true.
        let mut aud_batch = profluens_core::batch::Batch::new(profluens_core::id::FormatId(0));
        for idx in 0..40u64 {
            let mut pkt = aud_harness.alloc(&[2u8; 16]);
            pkt.pts = Timestamp::from_millis(5000 + idx * 50);
            pkt.duration = Timestamp::from_millis(50);
            pkt.flags.insert(BufferFlags::KEYFRAME);
            aud_batch.push(pkt);
        }
        aud_harness.push_batch(aud_batch).unwrap();
        assert!(!aud_handle.snapshot().ahead_full);

        // Push 32 tiny 1-byte packets (emitted in one EMIT_BATCH_LIMIT=32 pass) followed by a
        // 4 KiB packet that remains in the ahead queue and saturates max_ahead_bytes (R3-8).
        let mut vid_batch = profluens_core::batch::Batch::new(profluens_core::id::FormatId(0));
        for idx in 0..32u64 {
            let mut pkt = vid_harness.alloc(&[0xAAu8; 1]);
            pkt.pts = Timestamp::from_millis(5000 + idx * 10);
            pkt.duration = Timestamp::from_millis(10);
            pkt.flags.insert(BufferFlags::KEYFRAME);
            vid_batch.push(pkt);
        }
        let mut big_pkt = vid_harness.alloc(&[0xBBu8; 4096]);
        big_pkt.pts = Timestamp::from_millis(5320);
        big_pkt.duration = Timestamp::from_millis(40);
        big_pkt.flags.insert(BufferFlags::KEYFRAME);
        vid_batch.push(big_pkt);
        vid_harness.push_batch(vid_batch).unwrap();
        assert!(
            vid_handle.snapshot().ahead_full,
            "expected video buffer to hit its 4 KiB ahead cap"
        );

        // 3. step_rebuffer must recover even though audio is NOT full and buffered_ms < 2000ms
        //    (R3-8).
        let mut saw_recover = false;
        for _ in 0..8 {
            if matches!(player.poll_event(), Some(PlayerEvent::Buffering { buffering: false, .. }))
            {
                saw_recover = true;
                break;
            }
        }
        assert!(
            saw_recover,
            "R3-8 regression: A/V rebuffer stayed stalled when video hit byte cap first"
        );
        assert!(!player.buffering_paused.load(Ordering::Acquire));

        player.stop();
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn local_seek_guard_routes_to_source_seek_when_splice_committed() {
        let dir = std::env::temp_dir().join(format!("pf-play-r39-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path_1 = dir.join("g1.wav");
        write_ramped_wav(&path_1, 96_000);

        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            ..PlayerConfig::default()
        };
        let mut player = Player::open_file(&path_1, config).unwrap();
        // Simulate a splice committing to ItemId(2) before with_local_seek_guard acquires lock
        // (R3-9).
        {
            let mut guard = player.splice.as_ref().unwrap().lock().unwrap();
            guard.active_item_id = ItemId(2);
        }
        let outcome = player.with_local_seek_guard(ItemId(1), || Ok::<(), CommandError>(()));
        assert!(
            matches!(outcome, LocalPost::SpliceCommitted),
            "R3-9 regression: local seek guard failed to detect committed splice"
        );

        // And while splice_in_edit is set, guard returns DeferredByEdit (R3-6).
        {
            let mut guard = player.splice.as_ref().unwrap().lock().unwrap();
            guard.active_item_id = ItemId(1);
            guard.splice_in_edit = true;
        }
        let edit_outcome = player.with_local_seek_guard(ItemId(1), || Ok::<(), CommandError>(()));
        assert!(matches!(edit_outcome, LocalPost::DeferredByEdit));

        player.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn queue_next_during_splice_edit_stashes_and_attaches_to_new_anchor() {
        let dir = std::env::temp_dir().join(format!("pf-play-an5-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path_1 = dir.join("q1.wav");
        let path_2 = dir.join("q2.wav");
        write_ramped_wav(&path_1, 96_000);
        write_ramped_neg_wav(&path_2, 48_000);

        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            start_paused: true,
            ..PlayerConfig::default()
        };
        let mut player = Player::open_file(&path_1, config).unwrap();

        // Simulate item 1 in the middle of a splice edit (active_anchor ended +
        // splice_in_edit=true).
        {
            let mut guard = player.splice.as_ref().unwrap().lock().unwrap();
            guard.active_anchor.mark_branch_eos(StampKind::Audio, guard.active_anchor.seek_gen());
            guard.splice_in_edit = true;
        }
        // queue_next_file must stash instead of returning TooLate (A-N5).
        let queued = player
            .queue_next_file(&path_2)
            .expect("A-N5 regression: queue_next_file returned TooLate during splice_in_edit");
        assert_eq!(queued, ItemId(2));
        {
            let guard = player.splice.as_ref().unwrap().lock().unwrap();
            assert_eq!(
                guard.deferred_queued_next.as_ref().map(|item| item.item_id),
                Some(ItemId(2))
            );
        }

        player.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn app_side_seek_rebase_preserves_freshly_stamped_end_pts() {
        let dir = std::env::temp_dir().join(format!("pf-play-an6-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("an6.wav");
        write_ramped_wav(&path, 480_000);

        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            ..PlayerConfig::default()
        };
        let mut player = Player::open_file(&path, config).unwrap();
        let mut renderer = player.take_capture_renderer().unwrap();
        let mut scratch = [0.0f32; 512];
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && player.control().position().is_none() {
            let _ = renderer.render(&mut scratch);
            thread::sleep(Duration::from_millis(2));
        }

        // Put item 2 active at base=5s with freshly stamped end_pts=3s on the anchor (A-N6).
        let anchor = GaplessAnchor::with_initial_base(BRANCH_AUDIO, false, Timestamp::from_secs(5));
        anchor.advance_end(StampKind::Audio, Timestamp::from_secs(3));
        player.timeline.reset_to(TimelineSegment {
            item_id: ItemId(2),
            base_pts: Timestamp::from_secs(5),
            start_pts: Timestamp::ZERO,
            duration: Some(Timestamp::from_secs(10)),
            tracks: Vec::new(),
            elements: Vec::new(),
        });
        player.announced_item = ItemId(2);
        {
            let mut guard = player.splice.as_ref().unwrap().lock().unwrap();
            guard.active_item_id = ItemId(2);
            guard.active_anchor = Arc::clone(&anchor);
        }

        // Wait until the WAV index is ready so control.seek_from returns CoreSeekPlan::Seek.
        let ready_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < ready_deadline {
            let _ = renderer.render(&mut scratch);
            if player.control().pending().is_none() && player.control().settled() {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        let _status = player.seek(Timestamp::from_millis(200), SeekMode::Accurate).unwrap();
        // Wait until any NotRunning or core Deferred seek has been replayed and settled (R4-7).
        let resolve_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < resolve_deadline
            && (player.pending_initial_seek.is_some()
                || player.pending_rebase.is_some()
                || player.control().pending().is_some()
                || player.control().seek_gen() == 0)
        {
            let _ = renderer.render(&mut scratch);
            let _ = player.poll_event();
            thread::sleep(Duration::from_millis(2));
        }
        assert!(player.pending_initial_seek.is_none());
        assert!(player.pending_rebase.is_none());
        assert!(player.control().pending().is_none());
        assert!(player.control().seek_gen() > 0);
        // Rebase must zero latched base while preserving end_pts (not calling reset_base_to_zero)
        // (A-N6).
        assert_eq!(anchor.latch_base(None).0, Timestamp::ZERO);
        assert_eq!(
            anchor.end_pts(),
            Timestamp::from_secs(3),
            "A-N6 regression: app-side seek rebase wiped freshly stamped end_pts"
        );

        player.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn duration_changed_from_failed_splice_element_is_dropped() {
        use profluens_core::batch::Inputs;
        use profluens_core::ctx::Ctx;
        use profluens_core::element::{
            Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
        };
        use profluens_core::format::OfferDesc;
        use std::sync::atomic::AtomicU64;

        static WILDCARD: [OfferDesc; 1] = [OfferDesc::wildcard()];
        static SRCS: [PadDesc; 1] = [PadDesc { name: "src", offers: &WILDCARD }];
        static SINKS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &WILDCARD }];
        static SRC_DESC: ElementDesc = ElementDesc {
            name: "plp9-dur-src",
            sinks: &[],
            srcs: &SRCS,
            props: &[],
            sched: SchedHint::Active,
            inputs: InputPolicy::None,
            latency: LatencyDesc::NONE,
            make_default: None,
            io: false,
            couplings: &[],
        };
        static SINK_DESC: ElementDesc = ElementDesc {
            name: "plp9-dur-sink",
            sinks: &SINKS,
            srcs: &[],
            props: &[],
            sched: SchedHint::Active,
            inputs: InputPolicy::Any,
            latency: LatencyDesc::NONE,
            make_default: None,
            io: false,
            couplings: &[],
        };
        struct DurSrc(Arc<AtomicU64>);
        impl Element for DurSrc {
            fn desc(&self) -> &'static ElementDesc {
                &SRC_DESC
            }
            fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, CoreError> {
                let ns = self.0.swap(0, Ordering::AcqRel);
                if ns > 0 {
                    ctx.set_duration(ns);
                }
                ctx.await_outside();
                Ok(Flow::Ok)
            }
        }
        struct QuietSink;
        impl Element for QuietSink {
            fn desc(&self) -> &'static ElementDesc {
                &SINK_DESC
            }
            fn process(
                &mut self,
                ctx: &mut Ctx,
                mut inputs: Inputs<'_>,
            ) -> Result<Flow, CoreError> {
                while inputs.pop().is_some() {}
                ctx.await_outside();
                Ok(Flow::Ok)
            }
        }

        let emit_ns = Arc::new(AtomicU64::new(0));
        let mut pipe = profluens_reactor::pipeline();
        let src_id = pipe.add(DurSrc(Arc::clone(&emit_ns)));
        let sink_id = pipe.add(QuietSink);
        pipe.link(src_id.src(profluens_core::id::SrcPad(0)), sink_id.sink(SinkPad(0))).unwrap();
        let handles = CustomHandles {
            tracks: Vec::new(),
            duration: Some(Timestamp::from_secs(10)),
            frame_slot: None,
            cue_board: None,
            eq_handle: None,
            gain_element: None,
            audio_sink_element: None,
            subtitle_sink_element: None,
            video_buffer: None,
            audio_buffer: None,
            #[cfg(feature = "pipewire")]
            audio_shared: None,
            #[cfg(feature = "pipewire")]
            capture_renderer: None,
            rebuffer: RebufferConfig::default(),
        };
        let mut player = Player::start_pipeline(pipe, handles).unwrap();
        let start_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < start_deadline && player.control.position().is_none() {
            thread::sleep(std::time::Duration::from_millis(2));
        }

        // Attach a SpliceState that marks src_id as a failed splice element (PL-P9).
        let anchor = GaplessAnchor::new(BRANCH_AUDIO, false);
        let splice = Arc::new(Mutex::new(SpliceState {
            tails: TailIds {
                video_entry: None,
                video_vpp: None,
                video_sink: None,
                gpu_channel: None,
                audio_join: None,
                audio_stretch: None,
                audio_eq: None,
                audio_gain: None,
                audio_sink: None,
                subtitle_sink: None,
            },
            build_config: BranchBuildConfig {
                use_hardware_decode: false,
                video_decoder_factory: None,
                audio_sample_rate: DEFAULT_AUDIO_RATE,
                buffer_config: PlaybackBufferConfig::default(),
                tracks: TrackSelection::default(),
            },
            control: Arc::clone(&player.control),
            timeline: Arc::clone(&player.timeline),
            active_item_id: ItemId(1),
            active_elements: Vec::new(),
            active_anchor: anchor,
            buffers_by_item: Arc::clone(&player.buffers_by_item),
            pending_splices: VecDeque::new(),
            queued_next: None,
            deferred_queued_next: None,
            has_deferred_splice: Arc::new(AtomicBool::new(false)),
            pending_events: VecDeque::new(),
            pending_failed_errors: Vec::new(),
            failed_elements: vec![src_id],
            splice_in_edit: false,
            edit_cleared: false,
            pending_commit_anchor: None,
            signal: None,
            next_item_seq: 2,
            pre_commit_hook: None,
            #[cfg(test)]
            post_commit_before_swap_hook: None,
            last_splice_thread: None,
            fail_next_splice_start: false,
            hold_next_splice_start_ms: 0,
            skip_driver_splice: Arc::new(AtomicBool::new(false)),
            skip_driver_changing_once: Arc::new(AtomicBool::new(false)),
            force_busy_on_item: None,
            withhold_index: false,
        }));
        player.splice = Some(Arc::clone(&splice));

        // 1. Real BusMessage::DurationChanged from failed splice element must be dropped by
        //    poll_event (PL-P9). Wait until DurSrc consumes emit_ns before asserting!
        emit_ns.store(77_000_000_000, Ordering::Release);
        player.control.wake();
        let consume_1 = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < consume_1 && emit_ns.load(Ordering::Acquire) != 0 {
            thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(emit_ns.load(Ordering::Acquire), 0, "DurSrc did not consume emit_ns in phase 1");
        let wait_1 = std::time::Instant::now() + std::time::Duration::from_millis(40);
        let mut emitted_failed = false;
        while std::time::Instant::now() < wait_1 {
            if matches!(player.poll_event(), Some(PlayerEvent::DurationChanged(_))) {
                emitted_failed = true;
            }
            thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(
            !emitted_failed,
            "PL-P9 regression: poll_event forwarded DurationChanged from failed splice element"
        );
        assert_eq!(player.duration(), Some(Timestamp::from_secs(10)));

        // 1b. Unowned element while has_pending_splice() is true must be dropped instead of
        //     falling back to announced_item (PL-P9).
        {
            let mut guard = splice.lock().unwrap();
            guard.failed_elements.clear();
            guard.pending_splices.push_back(PendingSplice {
                change_id: 99,
                old_item_id: ItemId(1),
                old_elements: Vec::new(),
                old_anchor: GaplessAnchor::new(BRANCH_AUDIO, false),
                old_segment: None,
                old_chapters: Vec::new(),
                seek_gen: 0,
                new_item_id: ItemId(2),
                new_elements: Vec::new(),
            });
        }
        emit_ns.store(88_000_000_000, Ordering::Release);
        player.control.wake();
        let consume_1b = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < consume_1b && emit_ns.load(Ordering::Acquire) != 0 {
            thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(
            emit_ns.load(Ordering::Acquire),
            0,
            "DurSrc did not consume emit_ns in phase 1b"
        );
        let wait_1b = std::time::Instant::now() + std::time::Duration::from_millis(40);
        let mut emitted_pending = false;
        while std::time::Instant::now() < wait_1b {
            if matches!(player.poll_event(), Some(PlayerEvent::DurationChanged(_))) {
                emitted_pending = true;
            }
            thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(
            !emitted_pending,
            "PL-P9 regression: unowned DurationChanged leaked during has_pending_splice"
        );
        assert_eq!(player.duration(), Some(Timestamp::from_secs(10)));
        splice.lock().unwrap().pending_splices.clear();

        // 2. Remove src_id from failed_elements and attribute it to ItemId(2) (not announced_item):
        // poll_event must update ItemId(2)'s duration without emitting DurationChanged for
        // ItemId(1).
        splice.lock().unwrap().failed_elements.clear();
        player.timeline.register_segment(TimelineSegment {
            item_id: ItemId(2),
            base_pts: Timestamp::from_secs(10),
            start_pts: Timestamp::ZERO,
            duration: Some(Timestamp::from_secs(5)),
            tracks: Vec::new(),
            elements: vec![src_id],
        });
        emit_ns.store(25_000_000_000, Ordering::Release);
        player.control.wake();
        let wait_2 = std::time::Instant::now() + std::time::Duration::from_millis(80);
        while std::time::Instant::now() < wait_2 {
            assert!(
                !matches!(player.poll_event(), Some(PlayerEvent::DurationChanged(_))),
                "PL-P9 regression: ItemId(2) DurationChanged leaked onto announced ItemId(1)"
            );
            if player.timeline.segment_for(ItemId(2)).and_then(|seg| seg.duration)
                == Some(Timestamp::from_secs(25))
            {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(
            player.timeline.segment_for(ItemId(2)).and_then(|seg| seg.duration),
            Some(Timestamp::from_secs(25))
        );
        assert_eq!(player.duration(), Some(Timestamp::from_secs(10)));

        // 3. Re-attribute src_id to announced ItemId(1): poll_event emits DurationChanged.
        player.timeline.remove(ItemId(2));
        player.timeline.register_elements(ItemId(1), &[src_id]);
        emit_ns.store(42_000_000_000, Ordering::Release);
        player.control.wake();
        let mut saw_dur = None;
        let wait_3 = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < wait_3 {
            if let Some(PlayerEvent::DurationChanged(dur)) = player.poll_event() {
                saw_dur = Some(dur);
                break;
            }
            thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(saw_dur, Some(Timestamp::from_secs(42)));
        assert_eq!(player.duration(), Some(Timestamp::from_secs(42)));

        player.stop();
    }

    #[test]
    fn play_pause_never_blocks_on_full_log_and_permanent_deferred_error_surfaces() {
        use profluens_core::batch::Inputs;
        use profluens_core::ctx::Ctx;
        use profluens_core::element::{
            Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
        };
        use profluens_core::format::OfferDesc;

        static WILDCARD: [OfferDesc; 1] = [OfferDesc::wildcard()];
        static SRCS: [PadDesc; 1] = [PadDesc { name: "src", offers: &WILDCARD }];
        static SINKS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &WILDCARD }];
        static SRC_DESC: ElementDesc = ElementDesc {
            name: "cn5-src",
            sinks: &[],
            srcs: &SRCS,
            props: &[],
            sched: SchedHint::Active,
            inputs: InputPolicy::None,
            latency: LatencyDesc::NONE,
            make_default: None,
            io: false,
            couplings: &[],
        };
        static SINK_DESC: ElementDesc = ElementDesc {
            name: "cn5-sink",
            sinks: &SINKS,
            srcs: &[],
            props: &[],
            sched: SchedHint::Active,
            inputs: InputPolicy::Any,
            latency: LatencyDesc::NONE,
            make_default: None,
            io: false,
            couplings: &[],
        };
        struct QuietSrc;
        impl Element for QuietSrc {
            fn desc(&self) -> &'static ElementDesc {
                &SRC_DESC
            }
            fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, CoreError> {
                ctx.await_outside();
                Ok(Flow::Ok)
            }
        }
        struct StallSink(Arc<AtomicBool>);
        impl Element for StallSink {
            fn desc(&self) -> &'static ElementDesc {
                &SINK_DESC
            }
            fn process(
                &mut self,
                ctx: &mut Ctx,
                mut inputs: Inputs<'_>,
            ) -> Result<Flow, CoreError> {
                while self.0.load(Ordering::Acquire) {
                    thread::sleep(std::time::Duration::from_millis(1));
                }
                while inputs.pop().is_some() {}
                ctx.await_outside();
                Ok(Flow::Ok)
            }
        }

        struct ClearStall(Arc<AtomicBool>);
        impl Drop for ClearStall {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let stall = Arc::new(AtomicBool::new(false));
        let mut pipe = profluens_reactor::pipeline();
        let src = pipe.add(QuietSrc);
        let sink = pipe.add(StallSink(Arc::clone(&stall)));
        pipe.link(src.src(profluens_core::id::SrcPad(0)), sink.sink(SinkPad(0))).unwrap();
        let handles = CustomHandles {
            tracks: Vec::new(),
            duration: None,
            frame_slot: None,
            cue_board: None,
            eq_handle: None,
            gain_element: None,
            audio_sink_element: None,
            subtitle_sink_element: None,
            video_buffer: None,
            audio_buffer: None,
            #[cfg(feature = "pipewire")]
            audio_shared: None,
            #[cfg(feature = "pipewire")]
            capture_renderer: None,
            rebuffer: RebufferConfig::default(),
        };
        let mut player = Player::start_pipeline(pipe, handles).unwrap();
        // Declared after player so ClearStall drops BEFORE Player::drop joins the run thread.
        let _clear_stall = ClearStall(Arc::clone(&stall));
        let start_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < start_deadline && player.control.position().is_none() {
            thread::sleep(std::time::Duration::from_millis(2));
        }

        // Helper to stall the sink and fill the 64-slot command log so Control::send would park.
        let fill_log = |ctrl: &Arc<Control>, gate: &Arc<AtomicBool>| {
            gate.store(true, Ordering::Release);
            ctrl.wake();
            thread::sleep(std::time::Duration::from_millis(10));
            for _ in 0..(profluens_core::command::COMMAND_LOG_CAP * 2) {
                if matches!(
                    ctrl.append(Request::SkipTo { to_time: Timestamp::ZERO }),
                    Err(CommandError::Full)
                ) {
                    break;
                }
            }
        };
        let flush_pause_cmd = |pl: &mut Player, gate: &Arc<AtomicBool>, want_paused: bool| {
            gate.store(false, Ordering::Release);
            let flush_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while std::time::Instant::now() < flush_deadline
                && (pl.pending_pause_cmd.load(Ordering::Acquire) != PENDING_CMD_NONE
                    || pl.control.is_paused() != want_paused)
            {
                let _ = pl.poll_event();
                thread::sleep(std::time::Duration::from_millis(2));
            }
            assert_eq!(pl.pending_pause_cmd.load(Ordering::Acquire), PENDING_CMD_NONE);
            assert_eq!(pl.control.is_paused(), want_paused);
        };

        // 1. pause() on a full log returns immediately and pauses core after flush (C-N5).
        fill_log(&player.control, &stall);
        let pause_start = std::time::Instant::now();
        player.pause();
        assert!(
            pause_start.elapsed() < std::time::Duration::from_millis(100),
            "C-N5 regression: pause() blocked on full command log"
        );
        assert_eq!(player.pending_pause_cmd.load(Ordering::Acquire), PENDING_CMD_PAUSE);
        flush_pause_cmd(&mut player, &stall, true);

        // 2. play() on a full log returns immediately and resumes core after flush (C-N5).
        fill_log(&player.control, &stall);
        let play_start = std::time::Instant::now();
        player.play();
        assert!(
            play_start.elapsed() < std::time::Duration::from_millis(100),
            "C-N5 regression: play() blocked on full command log"
        );
        assert_eq!(player.pending_pause_cmd.load(Ordering::Acquire), PENDING_CMD_RESUME);
        flush_pause_cmd(&mut player, &stall, false);

        // 3. toggle_pause() on a full log returns immediately and pauses core after flush (C-N5).
        fill_log(&player.control, &stall);
        let toggle_start = std::time::Instant::now();
        assert!(player.toggle_pause());
        assert!(
            toggle_start.elapsed() < std::time::Duration::from_millis(100),
            "C-N5 regression: toggle_pause() blocked on full command log"
        );
        assert_eq!(player.pending_pause_cmd.load(Ordering::Acquire), PENDING_CMD_PAUSE);
        flush_pause_cmd(&mut player, &stall, true);
        player.play();
        flush_pause_cmd(&mut player, &stall, false);

        // 4. Rebuffer pause path on a full log never blocks (C-N5).
        {
            use profluens_core::buffer::BufferFlags;
            use profluens_core::harness::Harness;
            use profluens_core_elements::flow::PlaybackBuffer;

            let (buf_elem, buf_handle) = PlaybackBuffer::new(PlaybackBufferConfig {
                all_keyframes: true,
                ..PlaybackBufferConfig::default()
            });
            let mut buf_h = Harness::new(buf_elem);
            let mut batch = profluens_core::batch::Batch::new(profluens_core::id::FormatId(0));
            for idx in 0..40u64 {
                let mut pkt = buf_h.alloc(&[1u8; 4]);
                pkt.pts = Timestamp::from_millis(idx * 100);
                pkt.duration = Timestamp::from_millis(100);
                pkt.flags.insert(BufferFlags::KEYFRAME);
                batch.push(pkt);
            }
            buf_h.push_batch(batch).unwrap();
            push_item_buffers(
                &player.buffers_by_item,
                ItemId(1),
                ItemBuffers {
                    video: None,
                    audio: Some(buf_handle),
                    branch_scope: BranchScope::new([], []),
                },
            );
            player.rebuffer = RebufferMachine::new(RebufferConfig {
                start_default_ms: 400,
                start_fast_ms: 400,
                stall_floor_ms: 200,
                ..RebufferConfig::default()
            });
            player.drive_rebuffer = true;
            let _ = player.step_rebuffer();
            assert_eq!(player.rebuffer.state(), crate::rebuffer::RebufferState::Playing);
            while buf_h.pull(PlaybackBuffer::OUT).is_some() {
                let _ = buf_h.crank();
            }
            fill_log(&player.control, &stall);
            let rebuf_start = std::time::Instant::now();
            let ev = player.step_rebuffer();
            assert!(
                rebuf_start.elapsed() < std::time::Duration::from_millis(100),
                "C-N5 regression: step_rebuffer blocked on full command log"
            );
            assert!(matches!(ev, Some(PlayerEvent::Buffering { buffering: true, .. })));
            assert_eq!(player.pending_pause_cmd.load(Ordering::Acquire), PENDING_CMD_PAUSE);
            flush_pause_cmd(&mut player, &stall, true);
            player.drive_rebuffer = false;
        }

        // Permanent error on deferred command (e.g. SetOffset on nonexistent element ->
        // CommandError) surfaces as PlayerEvent::Error instead of retrying forever (PL-P14).
        player.audio_sink_element = Some(ElementId(9999));
        player.pending_audio_offset_ns.store(10_000_000, Ordering::Release);
        player.pending_audio_offset_dirty.store(true, Ordering::Release);
        let err_event = player.flush_deferred_commands();
        assert!(
            matches!(err_event, Some(PlayerEvent::Error(_))),
            "PL-P14 regression: permanent deferred command error was not surfaced: {err_event:?}"
        );
        assert!(!player.pending_audio_offset_dirty.load(Ordering::Acquire));

        player.stop();

        // 5. Custom pipeline started paused via start_pipeline stays paused across poll_event
        //    (C4-N4).
        let mut paused_pipe = profluens_reactor::pipeline();
        paused_pipe.start_paused(true);
        let paused_src = paused_pipe.add(QuietSrc);
        let paused_sink = paused_pipe.add(StallSink(Arc::new(AtomicBool::new(false))));
        paused_pipe
            .link(paused_src.src(profluens_core::id::SrcPad(0)), paused_sink.sink(SinkPad(0)))
            .unwrap();
        let paused_handles = CustomHandles {
            tracks: Vec::new(),
            duration: None,
            frame_slot: None,
            cue_board: None,
            eq_handle: None,
            gain_element: None,
            audio_sink_element: None,
            subtitle_sink_element: None,
            video_buffer: None,
            audio_buffer: None,
            #[cfg(feature = "pipewire")]
            audio_shared: None,
            #[cfg(feature = "pipewire")]
            capture_renderer: None,
            rebuffer: RebufferConfig::default(),
        };
        let mut paused_player = Player::start_pipeline(paused_pipe, paused_handles).unwrap();
        let wait_paused = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < wait_paused && !paused_player.control.is_paused() {
            thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(paused_player.control.is_paused());
        for _ in 0..10 {
            let _ = paused_player.poll_event();
            thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(
            paused_player.control.is_paused(),
            "C4-N4 regression: poll_event resumed an app-paused custom pipeline"
        );
        paused_player.stop();

        // 6. C4-N4 residual: an app pausing directly via its own retained Control after
        //    start_pipeline must NOT be resumed by poll_event().
        let mut live_pipe = profluens_reactor::pipeline();
        let app_control = live_pipe.control();
        let live_src = live_pipe.add(QuietSrc);
        let live_sink = live_pipe.add(StallSink(Arc::new(AtomicBool::new(false))));
        live_pipe
            .link(live_src.src(profluens_core::id::SrcPad(0)), live_sink.sink(SinkPad(0)))
            .unwrap();
        let live_handles = CustomHandles {
            tracks: Vec::new(),
            duration: None,
            frame_slot: None,
            cue_board: None,
            eq_handle: None,
            gain_element: None,
            audio_sink_element: None,
            subtitle_sink_element: None,
            video_buffer: None,
            audio_buffer: None,
            #[cfg(feature = "pipewire")]
            audio_shared: None,
            #[cfg(feature = "pipewire")]
            capture_renderer: None,
            rebuffer: RebufferConfig::default(),
        };
        let mut live_player = Player::start_pipeline(live_pipe, live_handles).unwrap();
        let live_start = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < live_start && live_player.control.position().is_none() {
            thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(!app_control.is_paused());
        app_control.append(Request::Pause).unwrap();
        let wait_app_pause = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < wait_app_pause && !app_control.is_paused() {
            thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(app_control.is_paused());
        for _ in 0..10 {
            let _ = live_player.poll_event();
            thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(
            app_control.is_paused(),
            "C4-N4 residual regression: poll_event resumed a pipeline paused via app Control"
        );
        // 7. C6-N6: toggle_pause on a custom pipeline paused through app Control must resume on the
        //    first call rather than sending a Redundant Pause.
        let now_paused = live_player.toggle_pause();
        assert!(
            !now_paused,
            "C6-N6 regression: toggle_pause returned paused=true after app paused via Control"
        );
        let wait_resume = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < wait_resume && app_control.is_paused() {
            let _ = live_player.poll_event();
            thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(
            !app_control.is_paused(),
            "C6-N6 regression: single toggle_pause did not resume app-paused custom pipeline"
        );
        live_player.stop();
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn player_scrub_to_scrub_end_and_pending_rate_work_end_to_end() {
        let dir = std::env::temp_dir().join(format!("pf-play-scrub-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("scrub.wav");
        // 10.0s stepped WAV: each second s (0..9) has amplitude ~0.10 + s * 0.08
        // (0s ~0.10, 3s ~0.34, 6s ~0.58) so coarse >2s scrub jumps are KeyPreview and verifiable.
        {
            let total_frames = 480_000usize;
            let mut pcm = Vec::with_capacity(total_frames * 4);
            for frame_idx in 0..total_frames {
                let sec = (frame_idx / 48_000).min(9) as i32;
                let val = (3277 + sec * 2621) as i16;
                pcm.extend_from_slice(&val.to_le_bytes());
                pcm.extend_from_slice(&val.to_le_bytes());
            }
            let format = AudioFormat::new(48_000, 2, SampleFormat::S16);
            let wav_bytes = write_pcm_wav(&format, &pcm);
            let mut file = File::create(&path).unwrap();
            file.write_all(&wav_bytes).unwrap();
        }

        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            buffer_config: PlaybackBufferConfig {
                max_ahead_ns: 500_000_000,
                ..PlaybackBufferConfig::default()
            },
            ..PlayerConfig::default()
        };
        let mut player = Player::open_file(&path, config).unwrap();
        let mut renderer = player.take_capture_renderer().unwrap();
        let mut scratch = [0.0f32; 512];

        // Queue a pending rate (1.5x) before/right at startup and verify it reaches the core.
        player.set_speed(1.5).unwrap();
        let start_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < start_deadline {
            let _ = renderer.render(&mut scratch);
            let _ = player.poll_event();
            if player.control().position().is_some()
                && player.pending_rate.lock().unwrap().is_none()
            {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert!(player.pending_rate.lock().unwrap().is_none());
        let expected_rate = Rate::new(1500, 1000).unwrap();
        assert!(
            matches!(
                player.control().append(Request::SetRate { rate: expected_rate }),
                Err(CommandError::Redundant)
            ),
            "pending_rate drained without reaching core Control rate"
        );
        // Reset rate back to 1.0x for clean scrub sample verification.
        player.set_speed(1.0).unwrap();

        // Wait for index/run to settle so scrub_to dispatches directly.
        let ready_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < ready_deadline {
            let _ = renderer.render(&mut scratch);
            let _ = player.poll_event();
            if player.control().settled() && player.control().pending().is_none() {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }

        // Exercise scrub_to (coarse >2s jump to 3s -> KeyPreview) + coalesced drag to 6s +
        // scrub_end. The 3s step stays KeyPreview once the clock runs past the first target.
        let first_drag = player.scrub_to(Timestamp::from_secs(3)).unwrap();
        assert!(
            matches!(first_drag, SmartSeekOutcome::Planned(_)),
            "expected first scrub_to to plan immediately, got {first_drag:?}"
        );
        let second_drag = player.scrub_to(Timestamp::from_secs(6)).unwrap();
        assert!(
            matches!(
                second_drag,
                SmartSeekOutcome::Coalesced { target_pts } if target_pts == Timestamp::from_secs(6)
            ) || matches!(second_drag, SmartSeekOutcome::Planned(_)),
            "expected second scrub_to to coalesce or plan, got {second_drag:?}"
        );
        let settle_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < settle_deadline {
            let _ = renderer.render(&mut scratch);
            let _ = player.poll_event();
            if !player.scrub.is_busy()
                && player.control().settled()
                && player.control().pending().is_none()
            {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert!(!player.scrub.is_busy(), "scrub machine did not return to Idle before scrub_end");
        let finish = player.scrub_end().unwrap();
        assert!(
            matches!(finish, Some(SmartSeekOutcome::Planned(_))),
            "expected scrub_end to dispatch final Accurate seek, got {finish:?}"
        );
        let final_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < final_deadline {
            let _ = renderer.render(&mut scratch);
            let _ = player.poll_event();
            if !player.scrub.is_busy()
                && player.control().settled()
                && player.control().pending().is_none()
            {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        // Verify rendered audio landed at the 6s plateau (~0.58), NOT 0s (~0.10) or 3s (~0.34).
        let mut landed = Vec::new();
        let sample_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < sample_deadline && landed.len() < 4800 {
            let frames = renderer.render(&mut scratch);
            for idx in 0..frames {
                landed.push(scratch[idx * 2]);
            }
            let _ = player.poll_event();
            if frames == 0 {
                thread::sleep(Duration::from_millis(1));
            }
        }
        assert!(landed.len() >= 2400);
        let probe = landed[1200];
        assert!(
            (0.50..0.66).contains(&probe),
            "scrub_to/scrub_end did not land near 6s plateau (~0.58), got {probe}"
        );

        player.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn local_cut_falls_back_to_source_seek_when_audio_keys_miss_land() {
        use profluens_core::buffer::BufferFlags;
        use profluens_core::harness::Harness;
        use profluens_core_elements::flow::PlaybackBuffer;

        let dir = std::env::temp_dir().join(format!("pf-play-sks3-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("sks3.wav");
        write_ramped_wav(&path, 480_000);

        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            ..PlayerConfig::default()
        };
        let mut player = Player::open_file(&path, config).unwrap();
        let mut renderer = player.take_capture_renderer().unwrap();
        let mut scratch = [0.0f32; 512];
        // Wait until playback reaches >= 250ms and is settled so seek_smart(150ms, SnapBefore)
        // plans LocalBack { cut: 100ms, land: 100ms } and SourceSeek dispatches immediately
        // without Deferred (SK-S3).
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let _ = renderer.render(&mut scratch);
            let _ = player.poll_event();
            let pos = player.control().position();
            if pos.is_some()
                && pos >= Timestamp::from_millis(250)
                && player.control().settled()
                && player.control().pending().is_none()
            {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert!(player.control().position() >= Timestamp::from_millis(250));

        // Video keys at 0, 100 and 200ms; audio covers [0..220ms] (so plan_skip audio_covers(100)
        // passes) with its only keyframe at 120ms (> land_pts 100ms) (SK-S3).
        let (vid_elem, vid_buf) = PlaybackBuffer::new(PlaybackBufferConfig {
            all_keyframes: true,
            ..PlaybackBufferConfig::default()
        });
        let (aud_elem, aud_buf) = PlaybackBuffer::new(PlaybackBufferConfig {
            all_keyframes: false,
            ..PlaybackBufferConfig::default()
        });
        let mut vid_h = Harness::new(vid_elem);
        let mut aud_h = Harness::new(aud_elem);
        for pts_ms in [0u64, 100, 200] {
            let mut pkt = vid_h.alloc(b"VID!");
            pkt.pts = Timestamp::from_millis(pts_ms);
            pkt.duration = Timestamp::from_millis(100);
            pkt.flags.insert(BufferFlags::KEYFRAME);
            vid_h.push(pkt).unwrap();
            let _ = vid_h.pull(PlaybackBuffer::OUT);
        }
        // Push 32 non-key packets (0..62ms), one non-key packet at 100ms (where read_idx stops
        // after EMIT_BATCH_LIMIT=32 so read_pts=100ms and kept_first_pts=NONE), and the sole audio
        // keyframe at 120ms (so buffered_end_pts=120ms and audio_covers(100ms) is true while
        // execute_local_cut_seek's land_pts=100ms key query finds no key <= 100ms) (SK-S3).
        let mut aud_batch = profluens_core::batch::Batch::new(profluens_core::id::FormatId(0));
        for idx in 0..32u64 {
            let mut pkt = aud_h.alloc(b"AUD0");
            pkt.pts = Timestamp::from_millis(idx * 2);
            pkt.duration = Timestamp::from_millis(2);
            aud_batch.push(pkt);
        }
        let mut aud_at_100 = aud_h.alloc(b"AUD1");
        aud_at_100.pts = Timestamp::from_millis(100);
        aud_at_100.duration = Timestamp::from_millis(20);
        aud_batch.push(aud_at_100);
        let mut aud_key = aud_h.alloc(b"AUD2");
        aud_key.pts = Timestamp::from_millis(120);
        aud_key.duration = Timestamp::from_millis(100);
        aud_key.flags.insert(BufferFlags::KEYFRAME);
        aud_batch.push(aud_key);
        aud_h.push_batch(aud_batch).unwrap();
        let _ = aud_h.pull(PlaybackBuffer::OUT);

        let item_bufs = ItemBuffers {
            video: Some(vid_buf),
            audio: Some(aud_buf),
            branch_scope: BranchScope::new([], []),
        };
        // Route through public Player::seek_smart -> plan_skip(LocalBack land=100ms) ->
        // execute_local_cut_seek -> SourceSeek(100ms) (SK-S3).
        push_item_buffers(&player.buffers_by_item, ItemId(1), item_bufs);
        let outcome = player.seek_smart(Timestamp::from_millis(150), SeekSnap::SnapBefore).unwrap();
        assert!(
            matches!(
                outcome,
                SmartSeekOutcome::Planned(SkipPlan::SourceSeek { target_pts, .. })
                    if target_pts == Timestamp::from_millis(100)
            ),
            "SK-S3 regression: expected SourceSeek(100ms) fallback when audio keys miss land, got {outcome:?}"
        );

        player.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn subtitled_player_reaches_eos_after_ram_rewind() {
        use crate::cuesink::CueSink;
        use profluens_core::batch::Inputs;
        use profluens_core::buffer::BufferFlags;
        use profluens_core::ctx::Ctx;
        use profluens_core::element::{
            Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
        };
        use profluens_core::format::OfferDesc;
        use profluens_core_elements::flow::PlaybackBuffer;

        // Build a Player with BOTH an audio PlaybackBuffer branch AND an out-of-scope subtitle
        // CueSink branch, execute a BranchFlush RAM rewind on audio, and verify EOS still fires
        // (NF3).
        static SUB_OFFERS: [OfferDesc; 1] = [OfferDesc::any("subtitle/cue-ir")];
        static SUB_SRCS: [PadDesc; 1] = [PadDesc { name: "src", offers: &SUB_OFFERS }];
        static SUB_SRC_DESC: ElementDesc = ElementDesc {
            name: "nf3-sub-src",
            sinks: &[],
            srcs: &SUB_SRCS,
            props: &[],
            sched: SchedHint::Active,
            inputs: InputPolicy::None,
            latency: LatencyDesc::NONE,
            make_default: None,
            io: false,
            couplings: &[],
        };
        struct OneShotSubSrc {
            done: bool,
        }
        impl Element for OneShotSubSrc {
            fn desc(&self) -> &'static ElementDesc {
                &SUB_SRC_DESC
            }
            fn process(&mut self, _ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, CoreError> {
                if !self.done {
                    self.done = true;
                    return Ok(Flow::Eos);
                }
                Ok(Flow::Eos)
            }
        }

        // Fixed 48 kHz stereo f32 format so the sink never negotiates 1 Hz (R5-2).
        static AUDIO_FIELDS: [profluens_core::format::FieldDesc; 3] = [
            profluens_core::format::FieldDesc {
                field: profluens_audio::format::FIELD_RATE,
                allowed: profluens_core::format::ConstraintDesc::Eq(
                    profluens_core::format::ValueDesc::Int(48_000),
                ),
                preferred: None,
            },
            profluens_core::format::FieldDesc {
                field: profluens_audio::format::FIELD_CHANNELS,
                allowed: profluens_core::format::ConstraintDesc::Eq(
                    profluens_core::format::ValueDesc::Int(2),
                ),
                preferred: None,
            },
            profluens_core::format::FieldDesc {
                field: profluens_audio::format::FIELD_SAMPLE,
                allowed: profluens_core::format::ConstraintDesc::Eq(
                    profluens_core::format::ValueDesc::Id("f32"),
                ),
                preferred: None,
            },
        ];
        static AUDIO_OFFERS: [OfferDesc; 1] =
            [OfferDesc { family: profluens_audio::format::FAMILY, fields: &AUDIO_FIELDS }];
        static AUDIO_SRCS: [PadDesc; 1] = [PadDesc { name: "src", offers: &AUDIO_OFFERS }];
        static AUDIO_SRC_DESC: ElementDesc = ElementDesc {
            name: "nf3-aud-src",
            sinks: &[],
            srcs: &AUDIO_SRCS,
            props: &[],
            sched: SchedHint::Active,
            inputs: InputPolicy::None,
            latency: LatencyDesc::NONE,
            make_default: None,
            io: false,
            couplings: &[],
        };
        struct ShortAudioSrc {
            sent: u64,
        }
        impl Element for ShortAudioSrc {
            fn desc(&self) -> &'static ElementDesc {
                &AUDIO_SRC_DESC
            }
            fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, CoreError> {
                if self.sent >= 400 {
                    return Ok(Flow::Eos);
                }
                let Some(mut buf) = ctx.try_alloc_sized(480 * 8).ok().flatten() else {
                    return Ok(Flow::Ok);
                };
                buf.memory.as_mut_full()[..480 * 8].fill(0);
                buf.memory.set_len(480 * 8);
                buf.pts = Timestamp::from_millis(self.sent * 10);
                buf.duration = Timestamp::from_millis(10);
                buf.flags.insert(BufferFlags::KEYFRAME);
                self.sent += 1;
                ctx.out(profluens_core::id::SrcPad(0)).push(buf);
                Ok(Flow::Ok)
            }
        }

        let mut pipe = profluens_reactor::pipeline();
        let sub_src = pipe.add(OneShotSubSrc { done: false });
        let (cue_sink, cue_board) = CueSink::new();
        let sub_sink = pipe.add(cue_sink);
        pipe.link(sub_src.src(profluens_core::id::SrcPad(0)), sub_sink.sink(CueSink::IN)).unwrap();

        let aud_src = pipe.add(ShortAudioSrc { sent: 0 });
        pipe.set_element_pool_bytes(aud_src, 480 * 8, 64, 4 << 20);
        let (buf_elem, aud_handle) = PlaybackBuffer::new(PlaybackBufferConfig {
            all_keyframes: true,
            max_back_ns: 2_000_000_000,
            max_ahead_ns: 200_000_000,
            ..PlaybackBufferConfig::default()
        });
        let buf_id = pipe.add(buf_elem);
        let (pw_sink, mut renderer) =
            profluens_pipewire::PipeWireSink::capture(OutConfig::default());
        let aud_sink = pipe.add(pw_sink);
        pipe.link(aud_src.src(profluens_core::id::SrcPad(0)), buf_id.sink(PlaybackBuffer::IN))
            .unwrap();
        pipe.link(
            buf_id.src(PlaybackBuffer::OUT),
            aud_sink.sink(profluens_pipewire::PipeWireSink::IN),
        )
        .unwrap();

        let handles = CustomHandles {
            tracks: Vec::new(),
            duration: Some(Timestamp::from_millis(60)),
            frame_slot: None,
            cue_board: Some(cue_board),
            eq_handle: None,
            gain_element: None,
            audio_sink_element: Some(aud_sink),
            subtitle_sink_element: Some(sub_sink),
            video_buffer: None,
            audio_buffer: Some(aud_handle.clone()),
            audio_shared: None,
            capture_renderer: None,
            rebuffer: RebufferConfig::default(),
        };
        let mut player = Player::start_pipeline(pipe, handles).unwrap();
        // ShortAudioSrc shares the sink's group, so stream-mode rebuffer pausing would stall it.
        player.drive_rebuffer = false;
        // Scope excludes sub_sink so sub_sink is outside BranchFlush scope, routed via seek_smart
        // (NF3).
        let scope = BranchScope::new([buf_id], [aud_sink]);
        push_item_buffers(
            &player.buffers_by_item,
            ItemId(1),
            ItemBuffers { video: None, audio: Some(aud_handle.clone()), branch_scope: scope },
        );
        let mut scratch = [0.0f32; 512];
        // Wait until audio buffer has retained backward history and sub_sink has ended.
        let wait_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < wait_deadline {
            let _ = renderer.render(&mut scratch);
            if aud_handle.snapshot().back_ns >= 20_000_000
                && player.position() >= Timestamp::from_millis(20)
            {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        let outcome = player.seek_smart(Timestamp::ZERO, SeekSnap::Accurate).unwrap();
        assert!(
            matches!(outcome, SmartSeekOutcome::Planned(SkipPlan::LocalBack { .. })),
            "NF3 test expected LocalBack routed through Player::seek_smart, got {outcome:?}"
        );

        let mut saw_eos = false;
        let eos_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < eos_deadline {
            let frames = renderer.render(&mut scratch);
            while let Some(event) = player.poll_event() {
                if matches!(event, PlayerEvent::Eos) {
                    saw_eos = true;
                }
            }
            if saw_eos {
                break;
            }
            if frames == 0 {
                thread::sleep(Duration::from_millis(1));
            }
        }
        assert!(
            saw_eos,
            "NF3 regression: subtitled pipeline never reached EOS after audio RAM rewind (snap={:?}, finished={}, pos={:?}, seek_gen={}, settled={})",
            aud_handle.snapshot(),
            player.is_finished(),
            player.position(),
            player.control().seek_gen(),
            player.control().settled()
        );
        player.stop();
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn gapless_clear_next_mid_transition_multi_splice_and_single_splice_failed() {
        let dir = std::env::temp_dir().join(format!("pf-play-life-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path_1 = dir.join("l1.wav");
        let path_1_long = dir.join("l1_long.wav");
        let path_2 = dir.join("l2.wav");
        let path_2_long = dir.join("l2_long.wav");
        let path_3 = dir.join("l3.wav");
        write_test_wav(&path_1, 24_000, 8_000);
        // 20 s are more than fits between the file and a sink that is not read, so these items are
        // not at their end before clear_next, queue_next_file or fault injection runs (R4-7, R6-4).
        write_test_wav(&path_1_long, 960_000, 8_000);
        write_test_wav(&path_2, 24_000, -8_000);
        write_test_wav(&path_2_long, 960_000, -8_000);
        write_test_wav(&path_3, 24_000, 14_000);

        // 1. Multiple splices before one poll emit TrackChanged(2) then TrackChanged(3) in order,
        // and run the splice on the pipeline run thread (AG style, PL-P6).
        {
            let config = PlayerConfig {
                audio: AudioTarget::Capture(OutConfig::default()),
                initial_next: Some(path_2_long.clone()),
                buffer_config: PlaybackBufferConfig {
                    max_ahead_ns: 200_000_000,
                    ..PlaybackBufferConfig::default()
                },
                ..PlayerConfig::default()
            };
            let mut player = Player::open_file(&path_1, config).unwrap();
            let run_tid = player.run_thread.as_ref().unwrap().thread().id();
            let mut renderer = player.take_capture_renderer().unwrap();
            let mut scratch = [0.0f32; 1024];

            let mut queued_three = false;
            let mut saw_item_three_audio = false;
            let mut saw_eos = false;
            let mut track_order = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                let frames = renderer.render(&mut scratch);
                if frames > 0 && scratch[..frames * 2].iter().any(|sample| *sample > 0.38) {
                    saw_item_three_audio = true;
                }
                if !queued_three
                    && player.splice.as_ref().unwrap().lock().unwrap().active_item_id == ItemId(2)
                    && player.queue_next_file(&path_3).is_ok()
                {
                    queued_three = true;
                }
                // Deliberately hold off poll_event until item 3 audio has played (multi-splice
                // before one poll).
                if saw_item_three_audio {
                    while let Some(event) = player.poll_event() {
                        match event {
                            PlayerEvent::TrackChanged { item_id, .. } => track_order.push(item_id),
                            PlayerEvent::Eos => saw_eos = true,
                            _ => {}
                        }
                    }
                    if saw_eos {
                        break;
                    }
                }
                if frames == 0 {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            assert!(queued_three, "item 2 never became active for item 3 queue");
            assert!(saw_item_three_audio, "item 3 never played across back-to-back splices");
            assert!(saw_eos, "multi-splice playback never reached EOS");
            assert_eq!(
                track_order,
                vec![ItemId(2), ItemId(3)],
                "expected TrackChanged(2) then TrackChanged(3) in exact order, got {track_order:?}"
            );
            assert_eq!(
                player.splice.as_ref().unwrap().lock().unwrap().last_splice_thread,
                Some(run_tid),
                "splice edit did not execute on the pipeline run thread"
            );
            player.stop();
        }

        // 2. clear_next releases an actively Held anchor (when !splice_in_edit) and unblocks EOS.
        {
            let config = PlayerConfig {
                audio: AudioTarget::Capture(OutConfig::default()),
                initial_next: Some(path_2.clone()),
                start_paused: true,
                buffer_config: PlaybackBufferConfig {
                    max_ahead_ns: 200_000_000,
                    ..PlaybackBufferConfig::default()
                },
                ..PlayerConfig::default()
            };
            let mut player = Player::open_file(&path_1_long, config).unwrap();
            let mut renderer = player.take_capture_renderer().unwrap();
            // Verify item 1 has not spliced while paused with small max_ahead_ns (R4-7, R5-5).
            // Suppress driver-hook splicing while testing clear_next on a hand-held anchor so the
            // real splice cannot race clear_next.
            let skip_flag = {
                let guard = player.splice.as_ref().unwrap().lock().unwrap();
                guard.skip_driver_splice.store(true, Ordering::Release);
                assert_eq!(guard.active_item_id, ItemId(1));
                guard
                    .active_anchor
                    .mark_branch_eos(StampKind::Audio, guard.active_anchor.seek_gen());
                assert_eq!(guard.active_anchor.state(), crate::gapless::AnchorState::Held);
                Arc::clone(&guard.skip_driver_splice)
            };
            player.clear_next();
            {
                let guard = player.splice.as_ref().unwrap().lock().unwrap();
                assert_eq!(
                    guard.active_anchor.state(),
                    crate::gapless::AnchorState::Released,
                    "clear_next failed to release Held anchor"
                );
                // Reset anchor for clean playback of item 1 to EOS without item 2.
                guard.active_anchor.reset_for_flush(
                    StampKind::Audio,
                    Timestamp::ZERO,
                    guard.active_anchor.seek_gen(),
                );
            }
            skip_flag.store(false, Ordering::Release);
            player.play();

            let mut saw_item_two_audio = false;
            let mut saw_eos = false;
            let mut scratch = [0.0f32; 1024];
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                let frames = renderer.render(&mut scratch);
                if frames > 0 && scratch[..frames * 2].iter().any(|sample| *sample < -0.1) {
                    saw_item_two_audio = true;
                }
                while let Some(event) = player.poll_event() {
                    if matches!(event, PlayerEvent::Eos) {
                        saw_eos = true;
                    }
                }
                if saw_eos {
                    break;
                }
                if frames == 0 {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            assert!(!saw_item_two_audio, "cleared next item still played");
            assert!(saw_eos, "clear_next stalled item 1 EOS");
            player.stop();
        }

        // 3. Splice failure emits a single SpliceFailed event and releases EOS cleanly (PL-N7,
        //    P3/P8, R4-7).
        {
            let config = PlayerConfig {
                audio: AudioTarget::Capture(OutConfig::default()),
                start_paused: true,
                buffer_config: PlaybackBufferConfig {
                    max_ahead_ns: 200_000_000,
                    ..PlaybackBufferConfig::default()
                },
                ..PlayerConfig::default()
            };
            let mut player = Player::open_file(&path_1_long, config).unwrap();
            let mut renderer = player.take_capture_renderer().unwrap();

            // Inject a prepared next file whose tracks are empty so build_item_branches fails
            // cleanly.
            let mut empty_prepared = prepare_file(&path_2, ItemId(2)).unwrap();
            empty_prepared.opened.tracks.clear();
            {
                let mut guard = player.splice.as_ref().unwrap().lock().unwrap();
                assert_eq!(guard.active_item_id, ItemId(1));
                assert!(guard.active_anchor.try_mark_has_next());
                guard.queued_next = Some(empty_prepared);
            }
            player.play();

            let mut splice_failed_count = 0usize;
            let mut saw_eos = false;
            let mut scratch = [0.0f32; 1024];
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                let frames = renderer.render(&mut scratch);
                while let Some(event) = player.poll_event() {
                    match event {
                        PlayerEvent::SpliceFailed(_) => splice_failed_count += 1,
                        PlayerEvent::Eos => saw_eos = true,
                        _ => {}
                    }
                }
                if saw_eos && splice_failed_count > 0 {
                    break;
                }
                if frames == 0 {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            assert_eq!(
                splice_failed_count, 1,
                "PL-N7 regression: expected exactly 1 SpliceFailed event, got {splice_failed_count}"
            );
            assert!(saw_eos, "P3/P8 regression: failed splice held EOS forever");
            player.stop();
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn short_middle_items_splice_without_deadlock_or_busy_failure() {
        let dir = std::env::temp_dir().join(format!("pf-play-r41-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path_1 = dir.join("lead.wav");
        let path_3 = dir.join("tail.wav");
        write_test_wav(&path_1, 12_000, 10_000);
        write_test_wav(&path_3, 12_000, 18_000);

        // Exercise 1 frame, 64 frames, 20ms (960 frames), and 50ms (2400 frames) middle items
        // across multiple rounds to catch run-thread commit_at deadlock (R4-1) and Busy drops
        // (A4-N8).
        for (idx, mid_frames) in [1usize, 64, 960, 2400, 64, 960, 2400, 1].into_iter().enumerate() {
            let path_2 = dir.join(format!("mid_{idx}_{mid_frames}.wav"));
            write_test_wav(&path_2, mid_frames, -12_000);

            let config = PlayerConfig {
                audio: AudioTarget::Capture(OutConfig::default()),
                initial_next: Some(path_2.clone()),
                start_paused: true,
                buffer_config: PlaybackBufferConfig {
                    max_ahead_ns: 200_000_000,
                    ..PlaybackBufferConfig::default()
                },
                ..PlayerConfig::default()
            };
            // Queue item 3 DURING the item 1 -> 2 splice edit via pre_commit_hook installed before
            // the run thread starts so short item 1 never splices before the hook exists (A9-N2).
            let queued_three = Arc::new(AtomicBool::new(false));
            let path_3_cb = path_3.clone();
            let queued_cb = Arc::clone(&queued_three);
            let mut player = Player::open_file_with_splice_setup(&path_1, config, |splice_arc| {
                let splice_cb = Arc::clone(splice_arc);
                let mut guard = splice_arc.lock().unwrap();
                if idx == 0 {
                    // Hold item 1 -> 2's flight open for 30ms so item 2's 1-frame branch finishes
                    // while pipe.changing() is guaranteed true sequentially (A4-N8).
                    guard.hold_next_splice_start_ms = 30;
                }
                guard.pre_commit_hook = Some(Box::new(move || {
                    let mut prepared = prepare_file(&path_3_cb, ItemId(0)).unwrap();
                    let mut hook_guard = splice_cb.lock().unwrap();
                    let item_id = ItemId(hook_guard.next_item_seq);
                    hook_guard.next_item_seq = hook_guard.next_item_seq.saturating_add(1);
                    prepared.item_id = item_id;
                    hook_guard.deferred_queued_next = Some(prepared);
                    queued_cb.store(true, Ordering::Release);
                }));
            })
            .unwrap();
            let run_tid = player.run_thread.as_ref().unwrap().thread().id();
            let mut renderer = player.take_capture_renderer().unwrap();
            let mut scratch = [0.0f32; 512];
            player.play();

            let mut saw_track_two = false;
            let mut saw_track_three = false;
            let mut saw_tail_audio = false;
            let mut saw_eos = false;
            let mut splice_failed = 0usize;
            let deadline = Instant::now() + Duration::from_secs(30);
            while Instant::now() < deadline {
                let frames = renderer.render(&mut scratch);
                if frames > 0 && scratch[..frames * 2].iter().any(|sample| *sample > 0.48) {
                    saw_tail_audio = true;
                }
                while let Some(event) = player.poll_event() {
                    match event {
                        PlayerEvent::TrackChanged { item_id: ItemId(2), .. } => {
                            saw_track_two = true
                        }
                        PlayerEvent::TrackChanged { item_id: ItemId(3), .. } => {
                            saw_track_three = true
                        }
                        PlayerEvent::SpliceFailed(_) => splice_failed += 1,
                        PlayerEvent::Eos => saw_eos = true,
                        _ => {}
                    }
                }
                if saw_eos {
                    break;
                }
                if frames == 0 {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            let (last_tid, diag) = {
                let guard = player.splice.as_ref().unwrap().lock().unwrap();
                (
                    guard.last_splice_thread,
                    format!(
                        "active={:?} anchor={:?} has_next={} deferred={} queued={} pending={} paused={} pend_pause={} pos={:?} fin={}",
                        guard.active_item_id,
                        guard.active_anchor.state(),
                        guard.active_anchor.should_hold_eos(),
                        guard.has_deferred_splice.load(Ordering::Acquire),
                        guard.queued_next.is_some(),
                        guard.pending_splices.len(),
                        player.control().is_paused(),
                        player.pending_pause_cmd.load(Ordering::Acquire),
                        player.control().position(),
                        player.is_finished(),
                    ),
                )
            };
            player.stop();

            assert!(queued_three.load(Ordering::Acquire), "pre_commit_hook never queued item 3");
            assert_eq!(
                splice_failed, 0,
                "A4-N8 regression on {mid_frames}-frame middle item: unexpected SpliceFailed ({diag})"
            );
            assert!(
                saw_eos,
                "R4-1 deadlock/hang regression on {mid_frames}-frame middle item (round {idx}): {diag}"
            );
            assert_eq!(
                last_tid,
                Some(run_tid),
                "AG-style regression: splice did not run on pipeline run thread"
            );
            assert!(
                saw_tail_audio && saw_track_two && saw_track_three,
                "A4-N8 regression on {mid_frames}-frame middle item: tail={saw_tail_audio} t2={saw_track_two} t3={saw_track_three}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn real_change_failed_rollback_keeps_anchor_ended_until_seek_and_drops_stashed_queue() {
        let dir = std::env::temp_dir().join(format!("pf-play-r46-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path_1 = dir.join("r1.wav");
        let path_2 = dir.join("r2_fail.wav");
        let path_3 = dir.join("r3_stashed.wav");
        let path_4 = dir.join("r4_after_seek.wav");
        // 20 s of item 1 are more than fits between the file and the sink, so it still plays behind
        // the seek when item 4 is queued, 0.5s items 2/3/4.
        write_ramped_wav(&path_1, 960_000);
        write_test_wav(&path_2, 24_000, -10_000);
        write_test_wav(&path_3, 24_000, 15_000);
        write_test_wav(&path_4, 24_000, -18_000);

        // 1. Real core ChangeFailed rollback via FailOnStart element + stashed item 3 (R3-3, R4-6,
        //    A4-N3).
        {
            let config = PlayerConfig {
                audio: AudioTarget::Capture(OutConfig::default()),
                initial_next: Some(path_2.clone()),
                start_paused: true,
                buffer_config: PlaybackBufferConfig {
                    max_ahead_ns: 200_000_000,
                    ..PlaybackBufferConfig::default()
                },
                ..PlayerConfig::default()
            };
            // Inject real ChangeFailed on item 1 -> item 2 commit, and stash item 3 during
            // splice_in_edit, before the run thread starts (A10-N1).
            let path_3_for_hook = path_3.clone();
            let mut player = Player::open_file_with_splice_setup(&path_1, config, |splice_arc| {
                let mut guard = splice_arc.lock().unwrap();
                guard.fail_next_splice_start = true;
                let splice_for_hook = Arc::clone(splice_arc);
                guard.pre_commit_hook = Some(Box::new(move || {
                    let prepared_three = prepare_file(&path_3_for_hook, ItemId(3)).unwrap();
                    let mut hook_guard = splice_for_hook.lock().unwrap();
                    hook_guard.deferred_queued_next = Some(prepared_three);
                }));
            })
            .unwrap();
            let mut renderer = player.take_capture_renderer().unwrap();
            let mut scratch = [0.0f32; 2048];
            let splice_arc = Arc::clone(player.splice.as_ref().unwrap());
            player.play();

            let mut saw_splice_failed = false;
            let mut saw_queue_dropped = false;
            let mut paused_for_rollback = false;
            let fail_deadline = Instant::now() + Duration::from_secs(8);
            while Instant::now() < fail_deadline {
                // Pause once the splice starts so PipeWireSink freezes its EOS drain timer (PW-N5)
                // and cannot reach Finished before the post-rollback seek runs (R5-5).
                let splicing_or_held = {
                    let guard = splice_arc.lock().unwrap();
                    guard.splice_in_edit
                        || guard.active_item_id != ItemId(1)
                        || guard.active_anchor.state() != crate::gapless::AnchorState::Playing
                };
                if splicing_or_held && !paused_for_rollback {
                    player.pause();
                    paused_for_rollback = true;
                }
                let frames =
                    if splicing_or_held { 0 } else { renderer.render(&mut scratch[..512]) };
                while let Some(event) = player.poll_event() {
                    match event {
                        PlayerEvent::SpliceFailed(_) => saw_splice_failed = true,
                        PlayerEvent::QueueDropped { item_id: ItemId(3) } => {
                            saw_queue_dropped = true;
                        }
                        _ => {}
                    }
                }
                if saw_splice_failed
                    && saw_queue_dropped
                    && splice_arc.lock().unwrap().active_item_id == ItemId(1)
                {
                    break;
                }
                if frames == 0 {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            assert!(saw_splice_failed, "expected real core ChangeFailed -> SpliceFailed");
            assert!(
                saw_queue_dropped,
                "A4-N3 regression: stashed item 3 was lost silently on ChangeFailed rollback"
            );

            // R4-6: right after rollback (before seek), anchor keeps ended_mask & Ended, so queue
            // returns TooLate!
            assert!(
                matches!(player.queue_next_file(&path_4), Err(PlayError::TooLate)),
                "R4-6 regression: queue_next_file accepted item on rolled-back ended anchor before seek"
            );

            // Seek back to 0ms while paused (guaranteed backward/at-start CoreSeekPlan::Seek so
            // FlushStart reaches BranchStamper) -> flushes revived anchor back to Playing, then
            // queue item 4, resume, and finish!
            let pre_pos = player.control().position();
            let pre_fin = player.control().is_finished();
            let pre_gen = player.control().seek_gen();
            let pre_in_edit = splice_arc.lock().unwrap().splice_in_edit;
            let seek_status = player.seek(Timestamp::ZERO, SeekMode::Accurate).unwrap();
            let post_pending = player.control().pending();
            let post_init_seek = player.pending_initial_seek.is_some();
            let post_gen = player.control().seek_gen();
            let settle_deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < settle_deadline {
                let _ = player.poll_event();
                let anchor_state = splice_arc.lock().unwrap().active_anchor.state();
                if anchor_state == crate::gapless::AnchorState::Playing
                    && player.control().settled()
                {
                    break;
                }
                let _ = renderer.render(&mut scratch[..256]);
                thread::sleep(Duration::from_millis(2));
            }
            let state_after_seek = splice_arc.lock().unwrap().active_anchor.state();
            assert_eq!(
                state_after_seek,
                crate::gapless::AnchorState::Playing,
                "seek did not flush revived anchor back to Playing (pre_pos={pre_pos:?}, pre_fin={pre_fin}, pre_in_edit={pre_in_edit}, seek_status={seek_status:?}, post_pending={post_pending:?}, post_init_seek={post_init_seek}, gens={pre_gen}->{post_gen}->{}, settled={}, finished={}, pos={:?})",
                player.control().seek_gen(),
                player.control().settled(),
                player.control().is_finished(),
                player.control().position()
            );
            let queued_four = player.queue_next_file(&path_4).expect(
                "R3-3/R4-6 regression: queue_next_file failed after seeking revived anchor",
            );
            assert!(queued_four.0 >= 2);
            player.play();

            let mut saw_item_four_audio = false;
            let mut saw_eos = false;
            let finish_deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < finish_deadline {
                let frames = renderer.render(&mut scratch);
                if frames > 0 && scratch[..frames * 2].iter().any(|sample| *sample < -0.45) {
                    saw_item_four_audio = true;
                }
                while let Some(event) = player.poll_event() {
                    if matches!(event, PlayerEvent::Eos) {
                        saw_eos = true;
                    }
                }
                if saw_item_four_audio && saw_eos {
                    break;
                }
                if frames == 0 {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            assert!(
                saw_item_four_audio,
                "R3-3/R4-6 regression: newly queued item 4 never played after seek on revived anchor"
            );
            assert!(saw_eos);
            player.stop();
        }

        // 2. A4-N3 Failed path: stashed deferred_queued_next emits QueueDropped alongside
        //    SpliceFailed.
        {
            let config = PlayerConfig {
                audio: AudioTarget::Capture(OutConfig::default()),
                start_paused: true,
                buffer_config: PlaybackBufferConfig {
                    max_ahead_ns: 200_000_000,
                    ..PlaybackBufferConfig::default()
                },
                ..PlayerConfig::default()
            };
            let mut empty_prepared = prepare_file(&path_2, ItemId(2)).unwrap();
            empty_prepared.opened.tracks.clear();
            let stashed = prepare_file(&path_3, ItemId(3)).unwrap();
            let mut player = Player::open_file_with_splice_setup(&path_1, config, |splice_arc| {
                let mut guard = splice_arc.lock().unwrap();
                assert!(guard.active_anchor.try_mark_has_next());
                guard.queued_next = Some(empty_prepared);
                guard.deferred_queued_next = Some(stashed);
            })
            .unwrap();
            let mut renderer = player.take_capture_renderer().unwrap();
            let mut scratch = [0.0f32; 512];
            player.play();

            let mut saw_dropped = false;
            let mut saw_failed = false;
            let mut saw_eos = false;
            let deadline = Instant::now() + Duration::from_secs(30);
            while Instant::now() < deadline {
                let frames = renderer.render(&mut scratch);
                while let Some(event) = player.poll_event() {
                    match event {
                        PlayerEvent::QueueDropped { item_id: ItemId(3) } => {
                            saw_dropped = true;
                        }
                        PlayerEvent::SpliceFailed(_) => saw_failed = true,
                        PlayerEvent::Eos => saw_eos = true,
                        _ => {}
                    }
                }
                if saw_dropped && saw_failed && saw_eos {
                    break;
                }
                if frames == 0 {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            assert!(
                saw_dropped,
                "A4-N3 regression: Failed splice silently dropped deferred_queued_next"
            );
            assert!(saw_failed);
            assert!(saw_eos);
            player.stop();
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn queue_next_stashed_during_splice_edit_attaches_and_plays_end_to_end() {
        let dir = std::env::temp_dir().join(format!("pf-play-an5-e2e-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path_1 = dir.join("a1.wav");
        let path_2 = dir.join("a2.wav");
        let path_3 = dir.join("a3.wav");
        write_test_wav(&path_1, 24_000, 8_000);
        write_test_wav(&path_2, 24_000, -10_000);
        write_test_wav(&path_3, 24_000, 18_000);

        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            initial_next: Some(path_2.clone()),
            start_paused: true,
            buffer_config: PlaybackBufferConfig {
                max_ahead_ns: 200_000_000,
                ..PlaybackBufferConfig::default()
            },
            ..PlayerConfig::default()
        };
        // Queue item 3 from pre_commit_hook while item 1 -> 2 splice_in_edit is genuinely true
        // (A-N5, A10-N1).
        let path_3_for_hook = path_3.clone();
        let stashed_flag = Arc::new(AtomicBool::new(false));
        let stashed_flag_cb = Arc::clone(&stashed_flag);
        let mut player = Player::open_file_with_splice_setup(&path_1, config, |splice_arc| {
            let mut guard = splice_arc.lock().unwrap();
            let splice_for_hook = Arc::clone(splice_arc);
            guard.pre_commit_hook = Some(Box::new(move || {
                let mut prepared = prepare_file(&path_3_for_hook, ItemId(0)).unwrap();
                let mut hook_guard = splice_for_hook.lock().unwrap();
                assert!(hook_guard.splice_in_edit);
                let item_id = ItemId(hook_guard.next_item_seq);
                hook_guard.next_item_seq = hook_guard.next_item_seq.saturating_add(1);
                prepared.item_id = item_id;
                hook_guard.deferred_queued_next = Some(prepared);
                stashed_flag_cb.store(true, Ordering::Release);
            }));
        })
        .unwrap();
        let mut renderer = player.take_capture_renderer().unwrap();
        let mut scratch = [0.0f32; 512];
        player.play();

        let mut saw_item_two_audio = false;
        let mut saw_item_three_audio = false;
        let mut track_order = Vec::new();
        let mut saw_eos = false;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let frames = renderer.render(&mut scratch);
            if frames > 0 {
                if scratch[..frames * 2].iter().any(|sample| *sample < -0.25) {
                    saw_item_two_audio = true;
                }
                if scratch[..frames * 2].iter().any(|sample| *sample > 0.48) {
                    saw_item_three_audio = true;
                }
            }
            while let Some(event) = player.poll_event() {
                match event {
                    PlayerEvent::TrackChanged { item_id, .. } => track_order.push(item_id),
                    PlayerEvent::Eos => saw_eos = true,
                    _ => {}
                }
            }
            if saw_eos {
                break;
            }
            if frames == 0 {
                thread::sleep(Duration::from_millis(1));
            }
        }
        player.stop();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(stashed_flag.load(Ordering::Acquire));
        assert!(saw_item_two_audio, "item 2 never played");
        assert!(
            saw_item_three_audio,
            "A-N5 regression: stashed item 3 did not attach and play after item 2 committed"
        );
        assert!(saw_eos);
        assert_eq!(track_order, vec![ItemId(2), ItemId(3)]);
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn execute_local_cut_seek_real_deferred_by_edit_and_splice_committed_arms() {
        // Exercises BOTH DeferredByEdit and SpliceCommitted arms through a REAL gapless splice
        // (no hand-mutated splice_in_edit or active_item_id).
        struct ReleaseFlag(Arc<AtomicBool>);
        impl Drop for ReleaseFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        let dir = std::env::temp_dir().join(format!("pf-play-exec-cut-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path_1 = dir.join("ec1.wav");
        let path_2 = dir.join("ec2.wav");
        // 2.5s item 1 (larger than downstream ring + ahead queues) with 3.0s max_back_ns so real
        // PlaybackBuffer retains all backward RAM history when item 1->2 splices after >120ms.
        write_ramped_wav(&path_1, 120_000);
        write_test_wav(&path_2, 24_000, -10_000);

        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            initial_next: Some(path_2.clone()),
            start_paused: false,
            buffer_config: PlaybackBufferConfig {
                max_ahead_ns: 200_000_000,
                max_back_ns: 3_000_000_000,
                ..PlaybackBufferConfig::default()
            },
            ..PlayerConfig::default()
        };
        let entered_edit = Arc::new(AtomicBool::new(false));
        let release_edit = Arc::new(AtomicBool::new(false));
        let _guard_release = ReleaseFlag(Arc::clone(&release_edit));
        let entered_cb = Arc::clone(&entered_edit);
        let release_cb = Arc::clone(&release_edit);
        let mut player = Player::open_file_with_splice_setup(&path_1, config, |splice_arc| {
            let mut guard = splice_arc.lock().unwrap();
            guard.pre_commit_hook = Some(Box::new(move || {
                entered_cb.store(true, Ordering::Release);
                let deadline = Instant::now() + Duration::from_secs(5);
                while Instant::now() < deadline && !release_cb.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(1));
                }
            }));
        })
        .unwrap();
        let mut renderer = player.take_capture_renderer().unwrap();
        let mut scratch = [0.0f32; 512];

        // Drain at most 2.0s (96_000 frames) of the 2.5s item 1 so the remaining 0.5s stays in
        // downstream queues/ring and audible position stays strictly inside item 1 while the real
        // item 1 -> 2 splice enters pre_commit_hook.
        let mut rendered_frames = 0usize;
        let edit_deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < edit_deadline && !entered_edit.load(Ordering::Acquire) {
            let frames = if rendered_frames < 96_000 {
                let got = renderer.render(&mut scratch);
                rendered_frames += got;
                got
            } else {
                0
            };
            let _ = player.poll_event();
            if frames == 0 {
                thread::sleep(Duration::from_millis(1));
            }
        }
        assert!(entered_edit.load(Ordering::Acquire), "real item 1->2 splice never entered edit");
        let item_bufs_1 = lookup_item_buffers(&player.buffers_by_item, ItemId(1)).unwrap();
        let aud_handle_1 = item_bufs_1.audio.as_ref().unwrap().clone();
        let land_pts = Timestamp::from_millis(50);
        let audio_keys = aud_handle_1.query_keys(land_pts);
        let cut_pts = audio_keys.kept_by_pts;
        assert!(
            cut_pts.is_some() && cut_pts <= land_pts,
            "expected 50ms retained in backward RAM buffer, got {audio_keys:?}"
        );
        let dispatch =
            SeekDispatch { target: land_pts, snap: SeekSnap::Accurate, kind: SeekKind::Smart };
        let plan = SkipPlan::LocalBack { cut_pts, land_pts };

        // 1. Real DeferredByEdit arm in execute_local_cut_seek while run thread is inside real
        //    splice edit (the TOCTOU window after plan_skip): defers without arming item 1's
        //    PlaybackBuffer!
        let deferred = player
            .execute_local_cut_seek(
                ItemId(1),
                dispatch,
                plan,
                &item_bufs_1,
                audio_keys,
                ItemLine::OWN,
                cut_pts,
                land_pts,
            )
            .unwrap();
        assert!(
            matches!(deferred, SmartSeekOutcome::Deferred { .. }),
            "expected Deferred during real splice edit, got {deferred:?}"
        );
        assert!(player.pending_initial_seek.is_some());
        assert!(
            !aud_handle_1.has_pending_seek(),
            "DeferredByEdit arm left pending local seek armed on real buffer handle"
        );
        player.pending_initial_seek = None;

        // Release the real splice edit and wait for item 1 -> 2 to commit while keeping audible
        // position inside item 1 (stop draining capture renderer).
        release_edit.store(true, Ordering::Release);
        let commit_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < commit_deadline {
            let active = player.splice.as_ref().unwrap().lock().unwrap().active_item_id;
            if active == ItemId(2) {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(player.splice.as_ref().unwrap().lock().unwrap().active_item_id, ItemId(2));
        assert_eq!(player.current_item(), ItemId(1));

        // 2. Real SpliceCommitted arm in execute_local_cut_seek after real item 1 -> 2 commit while
        //    audible position is still in item 1: must NOT arm item 1's buffer and must route to
        //    dispatch_source_seek_resolved -> Err(ItemLeft)!
        let committed = player.execute_local_cut_seek(
            ItemId(1),
            dispatch,
            plan,
            &item_bufs_1,
            audio_keys,
            ItemLine::OWN,
            cut_pts,
            land_pts,
        );
        assert!(
            matches!(committed, Err(PlayError::ItemLeft { item_id: ItemId(1), .. })),
            "SpliceCommitted arm failed to reject item-left seek after real splice, got {committed:?}"
        );
        assert!(
            !aud_handle_1.has_pending_seek(),
            "SpliceCommitted arm left pending local seek armed on real buffer handle"
        );

        player.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn r5_4_busy_arm_drops_splice_lock_before_changing_and_retries_cleanly() {
        // Exercises both R4-1 (commit_at inline settle) and R5-4 Busy arm (changing() inline
        // settle) while item 1 -> 2 is pending/applied. Direct Pipeline::commit_at, changing, and
        // settle calls are forbidden across lib/play by clippy.toml (with no function-level allows
        // on Pipeline-taking production functions outside the two wrappers) and verified by CI.
        let dir = std::env::temp_dir().join(format!("pf-play-r54-busy-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path_1 = dir.join("b1.wav");
        let path_2 = dir.join("b2.wav");
        let path_3 = dir.join("b3.wav");
        write_test_wav(&path_1, 12_000, 8_000);
        write_test_wav(&path_2, 64, -10_000);
        write_test_wav(&path_3, 12_000, 18_000);

        for force_busy in [false, true] {
            let config = PlayerConfig {
                audio: AudioTarget::Capture(OutConfig::default()),
                initial_next: Some(path_2.clone()),
                start_paused: true,
                buffer_config: PlaybackBufferConfig {
                    max_ahead_ns: 200_000_000,
                    ..PlaybackBufferConfig::default()
                },
                ..PlayerConfig::default()
            };
            // During item 1 -> 2 pre_commit_hook: stash item 3, bypass the driver_hook's
            // pipe.changing() gate once so item 2 -> 3 enters splice_next_on_run_thread while
            // item 1 -> 2 is still unsettled, and install a second pre_commit_hook that waits
            // 25ms so 1 -> 2 is guaranteed applied_by_all right when commit_at (R4-1) or
            // SpliceOutcome::Busy's pipeline.changing() (R5-4) runs settle() inline (A10-N1).
            let path_3_cb = path_3.clone();
            let mut player = Player::open_file_with_splice_setup(&path_1, config, |splice_arc| {
                let splice_cb = Arc::clone(splice_arc);
                let mut guard = splice_arc.lock().unwrap();
                guard.pre_commit_hook = Some(Box::new(move || {
                    let mut prepared = prepare_file(&path_3_cb, ItemId(0)).unwrap();
                    let mut hook_guard = splice_cb.lock().unwrap();
                    let item_id = ItemId(hook_guard.next_item_seq);
                    hook_guard.next_item_seq = hook_guard.next_item_seq.saturating_add(1);
                    prepared.item_id = item_id;
                    hook_guard.deferred_queued_next = Some(prepared);
                    hook_guard.skip_driver_changing_once.store(true, Ordering::Release);
                    if force_busy {
                        hook_guard.force_busy_on_item = Some(item_id);
                    }
                    hook_guard.pre_commit_hook = Some(Box::new(move || {
                        thread::sleep(Duration::from_millis(25));
                    }));
                }));
            })
            .unwrap();
            let mut renderer = player.take_capture_renderer().unwrap();
            let mut scratch = [0.0f32; 512];
            let splice_arc = Arc::clone(player.splice.as_ref().unwrap());
            player.play();

            let mut saw_item_three_audio = false;
            let mut saw_eos = false;
            let mut splice_failed = 0usize;
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                let frames = renderer.render(&mut scratch);
                if frames > 0 && scratch[..frames * 2].iter().any(|sample| *sample > 0.48) {
                    saw_item_three_audio = true;
                }
                while let Some(event) = player.poll_event() {
                    match event {
                        PlayerEvent::SpliceFailed(_) => splice_failed += 1,
                        PlayerEvent::Eos => saw_eos = true,
                        PlayerEvent::Error(err) => {
                            panic!("unexpected run error in R5-4 test (busy={force_busy}): {err}")
                        }
                        _ => {}
                    }
                }
                if saw_eos {
                    break;
                }
                if frames == 0 {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            assert_eq!(splice_failed, 0);
            assert!(
                splice_arc.lock().unwrap().force_busy_on_item.is_none(),
                "SpliceOutcome::Busy arm was never exercised"
            );
            assert!(
                saw_item_three_audio,
                "R5-4 test (busy={force_busy}) did not splice and play item 3"
            );
            assert!(saw_eos);
            player.stop();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn dispatch_source_seek_commits_prev_pending_rebase_before_reading_timeline() {
        // Verifies A4-N7: a committed pending_rebase is applied BEFORE reading current_base and
        // live_base so the new seek sees base_pts=0 and does not spuriously fail with ItemLeft.
        let dir = std::env::temp_dir().join(format!("pf-play-a4n7-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("a4n7.wav");
        write_ramped_wav(&path, 96_000);

        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            ..PlayerConfig::default()
        };
        let mut player = Player::open_file(&path, config).unwrap();
        let mut renderer = player.take_capture_renderer().unwrap();
        let mut scratch = [0.0f32; 512];

        let start_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < start_deadline {
            let _ = renderer.render(&mut scratch);
            let pos = player.control().position();
            if pos.is_some() && pos >= Timestamp::from_millis(200) && player.control().settled() {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }

        // Advance seek_gen to >= 1 with a backward seek (CoreSeekPlan::Seek) so seek_gen >
        // pre_seek_gen(0).
        let _ = player.seek(Timestamp::from_millis(50), SeekMode::Accurate).unwrap();
        let seek_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < seek_deadline {
            let _ = renderer.render(&mut scratch);
            let _ = player.poll_event();
            if player.control().seek_gen() >= 1
                && player.control().settled()
                && !player.scrub.is_busy()
            {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert!(player.control().seek_gen() >= 1 && !player.scrub.is_busy());

        // Set up ItemId(1) at base=0 and ItemId(2) at base=10s (live_item=2), while audible
        // position is ~100ms (resolves to ItemId(1) before rebase) and pending_rebase for ItemId(2)
        // has already committed (seek_gen > pre_seek_gen=0).
        let anchor_two =
            GaplessAnchor::with_initial_base(BRANCH_AUDIO, false, Timestamp::from_secs(10));
        player.timeline.register_segment(TimelineSegment {
            item_id: ItemId(2),
            base_pts: Timestamp::from_secs(10),
            start_pts: Timestamp::ZERO,
            duration: Some(Timestamp::from_secs(5)),
            tracks: Vec::new(),
            elements: Vec::new(),
        });
        {
            let mut guard = player.splice.as_ref().unwrap().lock().unwrap();
            guard.active_item_id = ItemId(2);
            guard.active_anchor = Arc::clone(&anchor_two);
        }
        player.pending_rebase = Some(PendingRebase {
            item_id: ItemId(2),
            anchor: Arc::clone(&anchor_two),
            pre_seek_gen: 0,
            same_item: true,
        });

        // If prev_pending commits BEFORE timeline reads (A4-N7), timeline resets to ItemId(2) with
        // base=0 and seek(200ms) succeeds. If committed AFTER timeline reads, current_item=1 and
        // live_base=10s -> pipeline_target(200ms) < 10s -> spurious Err(ItemLeft)!
        let res = player.seek(Timestamp::from_millis(200), SeekMode::Accurate);
        assert!(
            matches!(res, Ok(SeekStatus::Dispatched | SeekStatus::Deferred)),
            "A4-N7 regression: prev_pending committed after timeline read caused {res:?}"
        );
        assert_eq!(player.timeline.base_and_frame_ns(ItemId(2)).0, Timestamp::ZERO);
        assert!(
            !anchor_two.is_rebase_armed(),
            "A4-N7 regression: stale live_base re-armed rebase_on_next_flush"
        );

        player.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "pipewire")]
    type Splice = Arc<Mutex<SpliceState>>;

    /// A player of a rising first item with a flat one queued, and the folder of both.
    #[cfg(feature = "pipewire")]
    fn two_items(
        name: &str,
        frames: [usize; 2],
        setup: impl FnOnce(&Splice),
    ) -> (Player, Renderer, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("pf-play-{name}-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let paths = [dir.join("1.wav"), dir.join("2.wav")];
        write_ramped_wav(&paths[0], frames[0]);
        write_test_wav(&paths[1], frames[1], -18_000);
        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            initial_next: Some(paths[1].clone()),
            start_paused: true,
            ..PlayerConfig::default()
        };
        let mut player = Player::open_file_with_splice_setup(&paths[0], config, setup).unwrap();
        let renderer = player.take_capture_renderer().unwrap();
        (player, renderer, dir)
    }

    /// Renders and polls until `done`, giving the events seen on the way.
    #[cfg(feature = "pipewire")]
    fn play_until(
        player: &mut Player,
        renderer: &mut Renderer,
        what: &str,
        mut done: impl FnMut(&Player, &[PlayerEvent], &[f32]) -> bool,
    ) -> Vec<PlayerEvent> {
        let mut events = Vec::new();
        let mut scratch = [0.0f32; 512];
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let frames = renderer.render(&mut scratch);
            while let Some(event) = player.poll_event() {
                events.push(event);
            }
            if done(player, &events, &scratch[..frames * 2]) {
                return events;
            }
            assert!(Instant::now() < deadline, "{what} never came, events {events:?}");
            if frames == 0 {
                thread::sleep(Duration::from_millis(1));
            }
        }
    }

    #[cfg(feature = "pipewire")]
    fn active_item(player: &Player) -> ItemId {
        player.splice.as_ref().unwrap().lock().unwrap().active_item_id
    }

    /// Has the seeks of the active item held from here on.
    #[cfg(feature = "pipewire")]
    fn withhold_index(player: &Player) {
        let splice = player.splice.as_ref().unwrap();
        splice.lock().unwrap().withhold_index = true;
        while splice.lock().unwrap().withhold_index {
            player.control().wake_driver();
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn a_seek_held_for_an_item_ends_with_it_and_not_on_the_next() {
        let (mut player, mut renderer, dir) = two_items("held", [960_000, 48_000], |_| {});
        let ready = |player: &Player, _: &[PlayerEvent], _: &[f32]| {
            player.control().position().is_some() && player.control().settled()
        };
        play_until(&mut player, &mut renderer, "the head", ready);
        withhold_index(&player);
        let target = Timestamp::from_millis(700);
        assert_eq!(player.seek(target, SeekMode::Accurate).unwrap(), SeekStatus::Deferred);
        assert_eq!(player.control().pending().map(|held| held.0), Some(target));
        player.play();
        let events = play_until(&mut player, &mut renderer, "item 2", |_, events, _| {
            events.iter().any(|event| matches!(event, PlayerEvent::Eos))
        });
        assert_eq!((player.control().pending(), player.control().seek_gen()), (None, 0));
        let left = |event: &PlayerEvent| {
            matches!(event, PlayerEvent::SeekFailed(err)
                if matches!(**err, PlayError::ItemLeft { item_id: ItemId(1), target: at } if at == target))
        };
        assert_eq!(events.iter().filter(|event| left(event)).count(), 1, "{events:?}");
        player.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn a_seek_held_for_an_item_that_fails_does_not_reach_the_one_before() {
        let (mut player, mut renderer, dir) = two_items("heldfail", [48_000, 240_000], |splice| {
            let mut guard = splice.lock().unwrap();
            guard.fail_next_splice_start = true;
            guard.hold_next_splice_start_ms = 500;
        });
        player.play();
        play_until(&mut player, &mut renderer, "the second", |player, _, _| {
            player.current_item() == ItemId(2)
        });
        // Behind the header, which takes the promise of an index back.
        thread::sleep(Duration::from_millis(50));
        withhold_index(&player);
        let status = player.seek(Timestamp::from_millis(200), SeekMode::Accurate).unwrap();
        assert_eq!(status, SeekStatus::Deferred);
        play_until(&mut player, &mut renderer, "the end", |_, events, _| {
            events.iter().any(|event| matches!(event, PlayerEvent::Eos))
        });
        assert_eq!((active_item(&player), player.control().seek_gen()), (ItemId(1), 0));
        let at = player.position();
        assert!(at >= Timestamp::from_secs(1), "at {at:?}, it was over and the seek not for it");
        player.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn an_item_a_failed_change_gives_back_behind_a_seek_is_on_the_timeline() {
        // The third fails behind the second, which was moved on the timeline.
        let (mut player, mut renderer, dir) = two_items("giveback", [48_000, 960_000], |_| {});
        let path_3 = dir.join("3.wav");
        write_test_wav(&path_3, 240_000, 22_000);
        player.play();
        play_until(&mut player, &mut renderer, "the second", |player, _, _| {
            active_item(player) == ItemId(2)
        });
        {
            let mut guard = player.splice.as_ref().unwrap().lock().unwrap();
            guard.fail_next_splice_start = true;
            guard.hold_next_splice_start_ms = 500;
        }
        assert_eq!(player.queue_next_file(&path_3).unwrap(), ItemId(3));
        play_until(&mut player, &mut renderer, "the third", |player, _, _| {
            player.current_item() == ItemId(3)
        });
        thread::sleep(Duration::from_millis(50));
        let status = player.seek(Timestamp::from_millis(500), SeekMode::Accurate).unwrap();
        assert_eq!((status, player.control().seek_gen()), (SeekStatus::Dispatched, 1));
        assert_eq!(active_item(&player), ItemId(3), "the change failed ahead of the seek");
        play_until(&mut player, &mut renderer, "the end", |_, events, _| {
            events.iter().any(|event| matches!(event, PlayerEvent::Eos))
        });
        assert_eq!((active_item(&player), player.current_item()), (ItemId(2), ItemId(2)));
        assert_eq!(player.timeline.line_of(ItemId(2)), ItemLine::OWN);
        let base = player.splice.as_ref().unwrap().lock().unwrap().active_anchor.latch_base(None);
        assert_eq!(base, (Timestamp::ZERO, false));
        assert!(player.timeline.segment_for(ItemId(2)).is_some());
        assert_eq!(player.position(), player.control().position());
        player.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn clear_next_in_an_edit_takes_its_item_out() {
        // Alone, with a seek that cancels the edit, and with another item queued after it.
        for mode in 0..3 {
            let (at_edit, edit_began) = std::sync::mpsc::channel::<()>();
            let (go_on, may_go_on) = std::sync::mpsc::channel::<()>();
            let name = format!("cleared{mode}");
            let (mut player, mut renderer, dir) = two_items(&name, [48_000, 24_000], |splice| {
                splice.lock().unwrap().pre_commit_hook = Some(Box::new(move || {
                    at_edit.send(()).unwrap();
                    may_go_on.recv().unwrap();
                }));
            });
            let path_3 = dir.join("3.wav");
            write_test_wav(&path_3, 24_000, 32_000);
            player.play();
            play_until(&mut player, &mut renderer, "the edit", |_, _, _| {
                edit_began.try_recv().is_ok()
            });
            player.clear_next();
            match mode {
                1 => drop(player.control().branch_flush(Timestamp::ZERO, &[], &[]).unwrap()),
                2 => assert_eq!(player.queue_next_file(&path_3).unwrap(), ItemId(3)),
                _ => {}
            }
            go_on.send(()).unwrap();
            let (mut heard_2, mut heard_3) = (false, false);
            let events = play_until(&mut player, &mut renderer, "the end", |_, events, sound| {
                heard_2 |= sound.iter().any(|sample| *sample < -0.45);
                heard_3 |= sound.iter().any(|sample| *sample > 0.93);
                events.iter().any(|event| matches!(event, PlayerEvent::Eos))
            });
            assert!(!heard_2, "mode {mode}, the cleared item played");
            assert_eq!(heard_3, mode == 2, "mode {mode}, {events:?}");
            let splice = Arc::clone(player.splice.as_ref().unwrap());
            assert!(splice.lock().unwrap().queued_next.is_none(), "mode {mode}");
            let replaced = |event: &PlayerEvent| matches!(event, PlayerEvent::QueueReplaced { .. });
            assert!(!events.iter().any(replaced), "mode {mode}, {events:?}");
            player.stop();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn a_failed_edit_lets_go_of_its_item_before_another_can_be_queued() {
        for _ in 0..32 {
            let (mut player, mut renderer, dir) =
                two_items("failedit", [24_000, 24_000], |splice| {
                    let mut guard = splice.lock().unwrap();
                    guard.queued_next.as_mut().unwrap().opened.tracks.clear();
                });
            let splice = Arc::clone(player.splice.as_ref().unwrap());
            // Whoever gets the lock first behind the failure finds nothing marked for a next item.
            let watcher = thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(10);
                while Instant::now() < deadline {
                    let guard = splice.lock().unwrap();
                    let failed =
                        |event: &PlayerEvent| matches!(event, PlayerEvent::SpliceFailed(_));
                    if guard.pending_events.iter().any(failed) {
                        return Some(guard.active_anchor.should_hold_eos());
                    }
                }
                None
            });
            player.play();
            let mut scratch = [0.0f32; 512];
            while !watcher.is_finished() {
                let _ = renderer.render(&mut scratch);
                thread::sleep(Duration::from_micros(200));
            }
            assert_eq!(watcher.join().unwrap(), Some(false));
            player.stop();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn a_rebase_seen_late_leaves_the_next_item_on_the_timeline() {
        let (mut player, mut renderer, dir) = two_items("late", [48_000, 240_000], |_| {});
        let anchor = {
            let guard = player.splice.as_ref().unwrap().lock().unwrap();
            Arc::clone(&guard.active_anchor)
        };
        player.play();
        play_until(&mut player, &mut renderer, "the second", |player, _, _| {
            active_item(player) == ItemId(2)
        });
        // As if the held seek of an item 1 that was moved landed, and nobody polled since.
        player.control().branch_flush(Timestamp::ZERO, &[], &[]).unwrap();
        player.pending_rebase =
            Some(PendingRebase { item_id: ItemId(1), anchor, pre_seek_gen: 0, same_item: true });
        player.apply_pending_rebase();
        assert!(player.timeline.segment_for(ItemId(2)).is_some());
        player.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn a_refused_seek_whose_rebase_an_older_flush_took_moves_the_timeline_too() {
        let refusals =
            [Ok(CoreSeekPlan::Unseekable), Err(CommandError::Full), Err(CommandError::NotRunning)];
        for (taken, refusal) in [true, false]
            .into_iter()
            .flat_map(|taken| refusals.into_iter().map(move |refusal| (taken, refusal)))
        {
            let (mut player, mut renderer, dir) = two_items("arm", [24_000, 240_000], |_| {});
            player.play();
            play_until(&mut player, &mut renderer, "the second", |_, _, sound| {
                sound.iter().any(|sample| *sample < -0.45)
            });
            assert!(player.timeline.line_of(ItemId(2)).is_moved());
            let anchor = {
                let guard = player.splice.as_ref().unwrap().lock().unwrap();
                Arc::clone(&guard.active_anchor)
            };
            if taken {
                let flushed = Arc::clone(&anchor);
                player.pre_seek_hook = Some(Box::new(move || {
                    let seek_gen = flushed.seek_gen();
                    flushed.reset_for_flush(StampKind::Audio, Timestamp::ZERO, seek_gen);
                }));
            }
            player.next_seek_override = Some(refusal);
            let _ = player.seek(Timestamp::from_millis(100), SeekMode::Accurate);
            let on_own = anchor.latch_base(None).0 == Timestamp::ZERO;
            assert_eq!((on_own, anchor.is_rebase_armed()), (taken, false));
            assert_eq!(player.timeline.line_of(ItemId(2)).is_moved(), !taken);
            player.stop();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn cancelled_splice_with_stashed_queue_emits_queue_replaced_and_plays_new_item() {
        // Exercises A4-N3 cancel path: a seek cancels item 1 -> 2 while item 3 was stashed during
        // splice_in_edit, emitting QueueReplaced { old: 2, new: 3 } and playing item 3 instead of
        // item 2.
        let dir = std::env::temp_dir().join(format!("pf-play-a4n3-cancel-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path_1 = dir.join("c1.wav");
        let path_2 = dir.join("c2_cancelled.wav");
        let path_3 = dir.join("c3_replacement.wav");
        write_ramped_wav(&path_1, 48_000);
        write_test_wav(&path_2, 24_000, -18_000);
        write_test_wav(&path_3, 24_000, 22_000);

        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            initial_next: Some(path_2.clone()),
            start_paused: true,
            buffer_config: PlaybackBufferConfig {
                max_ahead_ns: 200_000_000,
                ..PlaybackBufferConfig::default()
            },
            ..PlayerConfig::default()
        };
        // Inside item 1 -> 2 pre_commit_hook: stash item 3 AND bump seek_gen via branch_flush so
        // splice_next_on_run_thread takes SpliceOutcome::CancelledBySeek (A10-N1).
        let path_3_cb = path_3.clone();
        let mut player = Player::open_file_with_splice_setup(&path_1, config, |splice_arc| {
            let splice_cb = Arc::clone(splice_arc);
            let mut guard = splice_arc.lock().unwrap();
            let control_cb = Arc::clone(&guard.control);
            guard.pre_commit_hook = Some(Box::new(move || {
                let mut prepared = prepare_file(&path_3_cb, ItemId(0)).unwrap();
                {
                    let mut hook_guard = splice_cb.lock().unwrap();
                    let item_id = ItemId(hook_guard.next_item_seq);
                    hook_guard.next_item_seq = hook_guard.next_item_seq.saturating_add(1);
                    prepared.item_id = item_id;
                    hook_guard.deferred_queued_next = Some(prepared);
                }
                control_cb.branch_flush(Timestamp::ZERO, &[], &[]).unwrap();
            }));
        })
        .unwrap();
        let mut renderer = player.take_capture_renderer().unwrap();
        let mut scratch = [0.0f32; 512];
        player.play();

        let mut saw_queue_replaced = false;
        let mut resought_after_cancel = false;
        let mut saw_item_two_audio = false;
        let mut saw_item_three_audio = false;
        let mut saw_eos = false;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let frames = renderer.render(&mut scratch);
            if frames > 0 {
                if scratch[..frames * 2].iter().any(|sample| *sample < -0.45) {
                    saw_item_two_audio = true;
                }
                if scratch[..frames * 2].iter().any(|sample| *sample > 0.60) {
                    saw_item_three_audio = true;
                }
            }
            while let Some(event) = player.poll_event() {
                match event {
                    PlayerEvent::QueueReplaced { old: ItemId(2), new: ItemId(3) } => {
                        saw_queue_replaced = true;
                    }
                    PlayerEvent::Eos => saw_eos = true,
                    _ => {}
                }
            }
            if saw_queue_replaced && !resought_after_cancel {
                // Seek item 1 so its held anchor flushes back to Playing and splices item 3.
                let _ = player.seek(Timestamp::ZERO, SeekMode::Accurate).unwrap();
                resought_after_cancel = true;
            }
            if saw_eos {
                break;
            }
            if frames == 0 {
                thread::sleep(Duration::from_millis(1));
            }
        }
        player.stop();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(
            saw_queue_replaced,
            "A4-N3 cancel regression: expected QueueReplaced {{ old: 2, new: 3 }}"
        );
        assert!(!saw_item_two_audio, "cancelled item 2 unexpectedly played");
        assert!(saw_item_three_audio, "stashed replacement item 3 never played");
        assert!(saw_eos);
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn already_shown_in_post_splice_window_routes_through_committed_ahead_gate() {
        // NF4: when paused with a displayed video frame (so plan_skip returns AlreadyShown) while
        // item 2 has already committed ahead, the AlreadyShown arm's check_splice_gate must route
        // through dispatch_source_seek_resolved and return ItemLeft instead of returning
        // AlreadyShown.
        use profluens_core::buffer::BufferFlags;
        use profluens_core_elements::flow::PlaybackBuffer;

        let dir = std::env::temp_dir().join(format!("pf-play-nf4-shown-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path_1 = dir.join("nf4_shown.wav");
        write_ramped_wav(&path_1, 240_000);

        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            ..PlayerConfig::default()
        };
        let mut player = Player::open_file(&path_1, config).unwrap();
        let mut renderer = player.take_capture_renderer().unwrap();
        let mut scratch = [0.0f32; 512];

        // Advance audio position to ~105ms, then pause so position_pts > target_pts (100ms) by
        // < frame_ns/2 (16.6ms for 30fps).
        let adv_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < adv_deadline {
            let _ = renderer.render(&mut scratch);
            let _ = player.poll_event();
            let pos = player.control().position();
            if pos.is_some() && pos >= Timestamp::from_millis(100) {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
        player.pause();
        let wait_paused = Instant::now() + Duration::from_secs(3);
        while Instant::now() < wait_paused && !player.control().is_paused() {
            let _ = player.poll_event();
            thread::sleep(Duration::from_millis(1));
        }
        assert!(player.control().is_paused());
        let pos_now = player.control().position();
        assert!(pos_now.is_some() && pos_now >= Timestamp::from_millis(100));

        // Attach a video PlaybackBuffer, 30fps video track metadata, and a FrameSlot showing
        // target_pts = pos_now - 5ms so plan_skip returns SkipPlan::AlreadyShown.
        let (vid_elem, vid_handle) = PlaybackBuffer::new(PlaybackBufferConfig::default());
        let mut vid_harness = profluens_core::harness::Harness::new(vid_elem);
        let mut pkt = vid_harness.alloc(b"VID!");
        pkt.pts = Timestamp::ZERO;
        pkt.duration = Timestamp::from_millis(33);
        pkt.flags.insert(BufferFlags::KEYFRAME);
        vid_harness.push(pkt).unwrap();
        let _ = vid_harness.pull(PlaybackBuffer::OUT);

        let existing = lookup_item_buffers(&player.buffers_by_item, ItemId(1)).unwrap();
        push_item_buffers(
            &player.buffers_by_item,
            ItemId(1),
            ItemBuffers {
                video: Some(vid_handle),
                audio: existing.audio.clone(),
                branch_scope: existing.branch_scope.clone(),
            },
        );
        let (frame_sink, frame_slot) = crate::framesink::FrameSink::raw();
        let mut sink_harness = profluens_core::harness::Harness::new(frame_sink);
        let target_pts = pos_now.saturating_sub(Timestamp::from_millis(5));
        let mut frame_buf = sink_harness.alloc(&[0u8; 16]);
        frame_buf.pts = target_pts;
        sink_harness.push(frame_buf).unwrap();
        player.frame_slot = Some(frame_slot);

        // Give item 1 a 30fps video track (frame_ns ~33.3ms) and register item 2 committed ahead
        // at base 2s while audible position is still on item 1.
        player.timeline.reset_to(TimelineSegment {
            item_id: ItemId(1),
            base_pts: Timestamp::ZERO,
            start_pts: Timestamp::ZERO,
            duration: Some(Timestamp::from_secs(2)),
            tracks: vec![TrackInfo {
                id: 0,
                kind: profluens_probe::TrackKind::Video,
                family: "h264/annexb",
                language: String::new(),
                title: String::new(),
                default: true,
                forced: false,
                width: 2,
                height: 2,
                crop: Default::default(),
                rotation: 0,
                channels: 0,
                sample_rate: 0,
                frame_ns: 33_333_333,
            }],
            elements: Vec::new(),
        });
        player.timeline.register_segment(TimelineSegment {
            item_id: ItemId(2),
            base_pts: Timestamp::from_secs(2),
            start_pts: Timestamp::ZERO,
            duration: Some(Timestamp::from_secs(5)),
            tracks: Vec::new(),
            elements: Vec::new(),
        });
        {
            let mut guard = player.splice.as_ref().unwrap().lock().unwrap();
            guard.active_item_id = ItemId(2);
            guard.active_anchor =
                GaplessAnchor::with_initial_base(BRANCH_AUDIO, false, Timestamp::from_secs(2));
        }

        // Verify plan_skip itself chooses AlreadyShown for this exact state, then verify
        // seek_smart routes through the CommittedAhead gate to ItemLeft.
        let res = player.seek_smart(target_pts, SeekSnap::Accurate);
        assert!(
            matches!(res, Err(PlayError::ItemLeft { item_id: ItemId(1), .. })),
            "NF4 regression: AlreadyShown arm bypassed CommittedAhead gate, got {res:?}"
        );

        player.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn pre_commit_arming_and_clear_next_handle_pending_commit_anchor_window() {
        // Deterministically exercises the commit_at -> post-commit swap window using
        // post_commit_before_swap_hook so all three paths fail 3/3 sequentially if reverted:
        // 1. A4-N8 half 1: deferred_queued_next stashed before commit_at pre-arms incoming anchor.
        // 2. A4-N8 half 2: queue_next_file during commit_at arms pending_commit_anchor.
        // 3. A6-N3: clear_next during commit_at disarms pending_commit_anchor.
        let dir = std::env::temp_dir().join(format!("pf-play-commit-win-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path_1 = dir.join("cw1.wav");
        let path_2 = dir.join("cw2.wav");
        let path_3 = dir.join("cw3.wav");
        write_test_wav(&path_1, 12_000, 8_000);
        write_test_wav(&path_2, 24_000, -10_000);
        write_test_wav(&path_3, 12_000, 18_000);

        for mode in 0..3u8 {
            let config = PlayerConfig {
                audio: AudioTarget::Capture(OutConfig::default()),
                initial_next: Some(path_2.clone()),
                start_paused: true,
                buffer_config: PlaybackBufferConfig {
                    max_ahead_ns: 200_000_000,
                    ..PlaybackBufferConfig::default()
                },
                ..PlayerConfig::default()
            };
            let entered_window = Arc::new(AtomicBool::new(false));
            let release_window = Arc::new(AtomicBool::new(false));
            let entered_cb = Arc::clone(&entered_window);
            let release_cb = Arc::clone(&release_window);
            let path_3_cb = path_3.clone();
            let mut player = Player::open_file_with_splice_setup(&path_1, config, |splice_arc| {
                let mut guard = splice_arc.lock().unwrap();
                if mode == 0 || mode == 2 {
                    let splice_cb = Arc::clone(splice_arc);
                    guard.pre_commit_hook = Some(Box::new(move || {
                        let prepared = prepare_file(&path_3_cb, ItemId(3)).unwrap();
                        let mut hook_guard = splice_cb.lock().unwrap();
                        hook_guard.deferred_queued_next = Some(prepared);
                        hook_guard.next_item_seq = hook_guard.next_item_seq.max(4);
                    }));
                }
                guard.post_commit_before_swap_hook = Some(Box::new(move || {
                    entered_cb.store(true, Ordering::Release);
                    let wait = Instant::now() + Duration::from_secs(5);
                    while Instant::now() < wait && !release_cb.load(Ordering::Acquire) {
                        thread::sleep(Duration::from_millis(1));
                    }
                }));
            })
            .unwrap();
            let mut renderer = player.take_capture_renderer().unwrap();
            let mut scratch = [0.0f32; 512];
            let splice_arc = Arc::clone(player.splice.as_ref().unwrap());
            player.play();

            let win_deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < win_deadline && !entered_window.load(Ordering::Acquire) {
                let _ = renderer.render(&mut scratch);
                let _ = player.poll_event();
                thread::sleep(Duration::from_millis(1));
            }
            assert!(
                entered_window.load(Ordering::Acquire),
                "mode {mode}: splice never reached post_commit_before_swap_hook"
            );

            let incoming_anchor = {
                let guard = splice_arc.lock().unwrap();
                assert!(guard.splice_in_edit);
                Arc::clone(
                    guard
                        .pending_commit_anchor
                        .as_ref()
                        .expect("pending_commit_anchor missing during commit window"),
                )
            };

            match mode {
                0 => {
                    // A4-N8 half 1: stashed item 3 must have pre-armed incoming_anchor before
                    // commit_at, so an immediate EOS hits Held, not Ended.
                    incoming_anchor.mark_branch_eos(StampKind::Audio, incoming_anchor.seek_gen());
                    assert_eq!(
                        incoming_anchor.state(),
                        crate::gapless::AnchorState::Held,
                        "A4-N8 half-1 regression: pre-commit stash did not force_has_next on incoming anchor"
                    );
                }
                1 => {
                    // A4-N8 half 2: queue_next_file during commit_at must arm
                    // pending_commit_anchor immediately.
                    let queued_id = player.queue_next_file(&path_3).unwrap();
                    assert_eq!(queued_id, ItemId(3));
                    incoming_anchor.mark_branch_eos(StampKind::Audio, incoming_anchor.seek_gen());
                    assert_eq!(
                        incoming_anchor.state(),
                        crate::gapless::AnchorState::Held,
                        "A4-N8 half-2 regression: queue_next_file during commit did not arm pending_commit_anchor"
                    );
                }
                _ => {
                    // A6-N3: clear_next during commit_at must disarm pending_commit_anchor so EOS
                    // transitions to Ended instead of stalling in Held.
                    player.clear_next();
                    incoming_anchor.mark_branch_eos(StampKind::Audio, incoming_anchor.seek_gen());
                    assert_eq!(
                        incoming_anchor.state(),
                        crate::gapless::AnchorState::Ended,
                        "A6-N3 regression: clear_next left pending_commit_anchor armed"
                    );
                }
            }

            release_window.store(true, Ordering::Release);
            player.stop();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn a6_n3_clear_next_releases_held_pending_commit_anchor() {
        let dir = std::env::temp_dir().join(format!("pf-play-a6n3-hold-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path_1 = dir.join("h1.wav");
        let path_2 = dir.join("h2.wav");
        let path_3 = dir.join("h3.wav");
        write_test_wav(&path_1, 12_000, 8_000);
        write_test_wav(&path_2, 24_000, -10_000);
        write_test_wav(&path_3, 12_000, 18_000);

        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            initial_next: Some(path_2.clone()),
            start_paused: true,
            buffer_config: PlaybackBufferConfig {
                max_ahead_ns: 200_000_000,
                ..PlaybackBufferConfig::default()
            },
            ..PlayerConfig::default()
        };
        let entered_window = Arc::new(AtomicBool::new(false));
        let release_window = Arc::new(AtomicBool::new(false));
        let path_3_cb = path_3.clone();
        let entered_cb = Arc::clone(&entered_window);
        let release_cb = Arc::clone(&release_window);
        let mut player = Player::open_file_with_splice_setup(&path_1, config, |splice_arc| {
            let mut guard = splice_arc.lock().unwrap();
            let splice_cb = Arc::clone(splice_arc);
            guard.pre_commit_hook = Some(Box::new(move || {
                let prepared = prepare_file(&path_3_cb, ItemId(3)).unwrap();
                let mut hook_guard = splice_cb.lock().unwrap();
                hook_guard.deferred_queued_next = Some(prepared);
                hook_guard.next_item_seq = hook_guard.next_item_seq.max(4);
            }));
            guard.post_commit_before_swap_hook = Some(Box::new(move || {
                entered_cb.store(true, Ordering::Release);
                let wait = Instant::now() + Duration::from_secs(5);
                while Instant::now() < wait && !release_cb.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(1));
                }
            }));
        })
        .unwrap();
        let mut renderer = player.take_capture_renderer().unwrap();
        let mut scratch = [0.0f32; 512];
        let splice_arc = Arc::clone(player.splice.as_ref().unwrap());
        player.play();

        let win_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < win_deadline && !entered_window.load(Ordering::Acquire) {
            let _ = renderer.render(&mut scratch);
            let _ = player.poll_event();
            thread::sleep(Duration::from_millis(1));
        }
        assert!(entered_window.load(Ordering::Acquire));

        let incoming_anchor = {
            let guard = splice_arc.lock().unwrap();
            Arc::clone(guard.pending_commit_anchor.as_ref().expect("pending_commit_anchor"))
        };
        // Drive incoming_anchor into Held before clear_next runs so the release_hold branch runs.
        incoming_anchor.mark_branch_eos(StampKind::Audio, incoming_anchor.seek_gen());
        assert_eq!(incoming_anchor.state(), crate::gapless::AnchorState::Held);

        player.clear_next();
        assert_eq!(
            incoming_anchor.state(),
            crate::gapless::AnchorState::Released,
            "A6-N3 regression: clear_next did not release Held pending_commit_anchor"
        );
        assert!(!incoming_anchor.should_hold_eos());

        release_window.store(true, Ordering::Release);
        player.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn a7_n4_queue_next_rejects_already_ended_incoming_anchor_in_commit_window() {
        let dir = std::env::temp_dir().join(format!("pf-play-a7n4-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path_1 = dir.join("e1.wav");
        let path_2 = dir.join("e2.wav");
        let path_3 = dir.join("e3.wav");
        write_test_wav(&path_1, 12_000, 8_000);
        write_test_wav(&path_2, 24_000, -10_000);
        write_test_wav(&path_3, 12_000, 18_000);

        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            initial_next: Some(path_2.clone()),
            start_paused: true,
            buffer_config: PlaybackBufferConfig {
                max_ahead_ns: 200_000_000,
                ..PlaybackBufferConfig::default()
            },
            ..PlayerConfig::default()
        };
        let entered_window = Arc::new(AtomicBool::new(false));
        let release_window = Arc::new(AtomicBool::new(false));
        let entered_cb = Arc::clone(&entered_window);
        let release_cb = Arc::clone(&release_window);
        let mut player = Player::open_file_with_splice_setup(&path_1, config, |splice_arc| {
            let mut guard = splice_arc.lock().unwrap();
            guard.post_commit_before_swap_hook = Some(Box::new(move || {
                entered_cb.store(true, Ordering::Release);
                let wait = Instant::now() + Duration::from_secs(5);
                while Instant::now() < wait && !release_cb.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(1));
                }
            }));
        })
        .unwrap();
        let mut renderer = player.take_capture_renderer().unwrap();
        let mut scratch = [0.0f32; 512];
        let splice_arc = Arc::clone(player.splice.as_ref().unwrap());
        player.play();

        let win_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < win_deadline && !entered_window.load(Ordering::Acquire) {
            let _ = renderer.render(&mut scratch);
            let _ = player.poll_event();
            thread::sleep(Duration::from_millis(1));
        }
        assert!(entered_window.load(Ordering::Acquire));

        let incoming_anchor = {
            let guard = splice_arc.lock().unwrap();
            Arc::clone(guard.pending_commit_anchor.as_ref().expect("pending_commit_anchor"))
        };
        // Incoming anchor reaches EOS with has_next=false -> Ended before queue_next_file runs.
        incoming_anchor.mark_branch_eos(StampKind::Audio, incoming_anchor.seek_gen());
        assert_eq!(incoming_anchor.state(), crate::gapless::AnchorState::Ended);

        let queue_res = player.queue_next_file(&path_3);
        assert!(
            matches!(queue_res, Err(PlayError::TooLate)),
            "A7-N4 regression: queue_next_file accepted item for already-Ended incoming anchor, got {queue_res:?}"
        );

        // Also verify swap-side QueueDropped defense if a deferred item existed when anchor ended.
        {
            let prepared = prepare_file(&path_3, ItemId(3)).unwrap();
            let mut guard = splice_arc.lock().unwrap();
            guard.deferred_queued_next = Some(prepared);
        }
        release_window.store(true, Ordering::Release);

        let mut saw_dropped = false;
        let drop_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < drop_deadline && !saw_dropped {
            let _ = renderer.render(&mut scratch);
            while let Some(event) = player.poll_event() {
                if matches!(event, PlayerEvent::QueueDropped { item_id: ItemId(3) }) {
                    saw_dropped = true;
                }
            }
            thread::sleep(Duration::from_millis(1));
        }
        assert!(
            saw_dropped,
            "A7-N4 regression: swap did not emit QueueDropped for deferred item on Ended anchor"
        );

        player.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a7_n3_failed_or_unseekable_seek_preserves_held_pending_rebase() {
        use std::time::{Duration, Instant};

        use profluens_core::element::{
            Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
        };
        use profluens_core::format::OfferDesc;
        use profluens_core::pipeline::Serves;

        static OFFERS: [OfferDesc; 1] = [OfferDesc::wildcard()];
        static SRCS: [PadDesc; 1] = [PadDesc { name: "src", offers: &OFFERS }];
        static SINKS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &OFFERS }];
        static SRC_DESC: ElementDesc = ElementDesc {
            name: "a7n3-delayed-src",
            sinks: &[],
            srcs: &SRCS,
            props: &[],
            sched: SchedHint::Active,
            inputs: InputPolicy::None,
            latency: LatencyDesc::NONE,
            make_default: None,
            io: false,
            couplings: &[],
        };
        static UNSEEKABLE_SRC_DESC: ElementDesc = ElementDesc {
            name: "a7n3-unseekable-src",
            sinks: &[],
            srcs: &SRCS,
            props: &[],
            sched: SchedHint::Active,
            inputs: InputPolicy::None,
            latency: LatencyDesc::NONE,
            make_default: None,
            io: false,
            couplings: &[],
        };
        static SINK_DESC: ElementDesc = ElementDesc {
            name: "a7n3-drain-sink",
            sinks: &SINKS,
            srcs: &[],
            props: &[],
            sched: SchedHint::Active,
            inputs: InputPolicy::Any,
            latency: LatencyDesc::NONE,
            make_default: None,
            io: false,
            couplings: &[],
        };

        struct DelayedSrc {
            started: Arc<AtomicBool>,
            publish_index: Arc<AtomicBool>,
            published: bool,
            landed_seek_ns: Arc<std::sync::atomic::AtomicU64>,
            sent_first: bool,
        }
        impl Element for DelayedSrc {
            fn desc(&self) -> &'static ElementDesc {
                &SRC_DESC
            }
            fn start(&mut self, ctx: &mut profluens_core::ctx::Ctx) -> Result<(), CoreError> {
                ctx.publish_serves(Serves::FILE);
                ctx.will_index();
                self.started.store(true, Ordering::Release);
                Ok(())
            }
            fn process(
                &mut self,
                ctx: &mut profluens_core::ctx::Ctx,
                _inputs: profluens_core::batch::Inputs<'_>,
            ) -> Result<Flow, CoreError> {
                if !self.published && self.publish_index.load(Ordering::Acquire) {
                    let mut index = profluens_core::pipeline::Index::default();
                    index.entries.push(profluens_core::pipeline::IndexEntry::key(0, 0));
                    index.entries.push(profluens_core::pipeline::IndexEntry::key(
                        Timestamp::from_secs(1).0,
                        1_000,
                    ));
                    index.entries.push(profluens_core::pipeline::IndexEntry::key(
                        Timestamp::from_secs(4).0,
                        4_000,
                    ));
                    index.entries.push(profluens_core::pipeline::IndexEntry::key(
                        Timestamp::from_secs(9).0,
                        9_000,
                    ));
                    index.entries.push(profluens_core::pipeline::IndexEntry::key(
                        Timestamp::from_secs(10).0,
                        10_000,
                    ));
                    index.complete = true;
                    ctx.publish_index(index);
                    self.published = true;
                }
                if let Some(target) = ctx.seek_target() {
                    self.landed_seek_ns.store(target.at.0, Ordering::Release);
                }
                if !self.sent_first
                    && let Some(mut buf) = ctx.try_alloc()
                {
                    buf.memory.set_len(0);
                    buf.pts = Timestamp::ZERO;
                    buf.duration = Timestamp::from_millis(10);
                    ctx.out(profluens_core::id::SrcPad(0)).push(buf);
                    self.sent_first = true;
                }
                ctx.await_outside();
                Ok(Flow::Ok)
            }
        }

        struct DrainSink;
        impl Element for DrainSink {
            fn desc(&self) -> &'static ElementDesc {
                &SINK_DESC
            }
            fn process(
                &mut self,
                _ctx: &mut profluens_core::ctx::Ctx,
                mut inputs: profluens_core::batch::Inputs<'_>,
            ) -> Result<Flow, CoreError> {
                while inputs.pop().is_some() {}
                Ok(Flow::Ok)
            }
        }

        // 1. CommandError::Full, CoreSeekPlan::Unseekable, and CommandError::NotRunning must
        //    preserve a held pending_rebase, and NotRunning must replay its seek (A7-N3, A10-N3).
        {
            let started = Arc::new(AtomicBool::new(false));
            let publish_index = Arc::new(AtomicBool::new(false));
            let landed_seek_ns = Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX));
            let mut pipe = profluens_reactor::pipeline();
            let src = pipe.add(DelayedSrc {
                started: Arc::clone(&started),
                publish_index: Arc::clone(&publish_index),
                published: false,
                landed_seek_ns: Arc::clone(&landed_seek_ns),
                sent_first: false,
            });
            let sink = pipe.add(DrainSink);
            pipe.link(src.src(profluens_core::id::SrcPad(0)), sink.sink(SinkPad(0))).unwrap();

            let mut player = Player::start_pipeline(
                pipe,
                CustomHandles {
                    tracks: Vec::new(),
                    duration: Some(Timestamp::from_secs(10)),
                    frame_slot: None,
                    cue_board: None,
                    eq_handle: None,
                    gain_element: None,
                    audio_sink_element: None,
                    subtitle_sink_element: None,
                    video_buffer: None,
                    audio_buffer: None,
                    #[cfg(feature = "pipewire")]
                    audio_shared: None,
                    #[cfg(feature = "pipewire")]
                    capture_renderer: None,
                    rebuffer: RebufferConfig::default(),
                },
            )
            .unwrap();

            let anchor = GaplessAnchor::with_initial_base(1, false, Timestamp::from_secs(5));
            player.timeline.reset_to(TimelineSegment {
                item_id: ItemId(1),
                base_pts: Timestamp::ZERO,
                start_pts: Timestamp::ZERO,
                duration: Some(Timestamp::from_secs(5)),
                tracks: Vec::new(),
                elements: Vec::new(),
            });
            player.timeline.register_segment(TimelineSegment {
                item_id: ItemId(2),
                base_pts: Timestamp::from_secs(5),
                start_pts: Timestamp::ZERO,
                duration: Some(Timestamp::from_secs(10)),
                tracks: Vec::new(),
                elements: Vec::new(),
            });
            player.splice = Some(Arc::new(Mutex::new(SpliceState {
                tails: TailIds {
                    video_entry: None,
                    video_vpp: None,
                    video_sink: None,
                    gpu_channel: None,
                    audio_join: None,
                    audio_stretch: None,
                    audio_eq: None,
                    audio_gain: None,
                    audio_sink: None,
                    subtitle_sink: None,
                },
                build_config: BranchBuildConfig {
                    use_hardware_decode: false,
                    video_decoder_factory: None,
                    audio_sample_rate: DEFAULT_AUDIO_RATE,
                    buffer_config: PlaybackBufferConfig::default(),
                    tracks: TrackSelection::default(),
                },
                control: Arc::clone(&player.control),
                timeline: Arc::clone(&player.timeline),
                active_item_id: ItemId(2),
                active_elements: Vec::new(),
                active_anchor: Arc::clone(&anchor),
                buffers_by_item: Arc::clone(&player.buffers_by_item),
                pending_splices: VecDeque::new(),
                queued_next: None,
                deferred_queued_next: None,
                has_deferred_splice: Arc::new(AtomicBool::new(false)),
                pending_events: VecDeque::new(),
                pending_failed_errors: Vec::new(),
                failed_elements: Vec::new(),
                splice_in_edit: false,
                edit_cleared: false,
                pending_commit_anchor: None,
                signal: None,
                next_item_seq: 3,
                pre_commit_hook: None,
                post_commit_before_swap_hook: None,
                last_splice_thread: None,
                fail_next_splice_start: false,
                hold_next_splice_start_ms: 0,
                skip_driver_splice: Arc::new(AtomicBool::new(false)),
                skip_driver_changing_once: Arc::new(AtomicBool::new(false)),
                force_busy_on_item: None,
                withhold_index: false,
            })));

            let start_deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < start_deadline
                && (player.control.position().is_none() || !started.load(Ordering::Acquire))
            {
                thread::sleep(Duration::from_millis(2));
            }
            assert!(started.load(Ordering::Acquire));

            let first = player.seek(Timestamp::from_secs(6), SeekMode::Accurate).unwrap();
            assert_eq!(first, SeekStatus::Deferred);
            assert!(player.pending_rebase.is_some());
            assert!(anchor.is_rebase_armed());

            player.next_seek_override = Some(Err(CommandError::Full));
            let full_res = player.seek(Timestamp::from_secs(7), SeekMode::Accurate);
            assert!(
                matches!(full_res, Err(PlayError::Command(CommandError::Full))),
                "expected CommandError::Full, got {full_res:?}"
            );
            assert!(
                player.pending_rebase.is_some(),
                "CommandError::Full dropped held pending_rebase"
            );
            assert!(anchor.is_rebase_armed(), "CommandError::Full disarmed held anchor");

            player.next_seek_override = Some(Ok(CoreSeekPlan::Unseekable));
            let unseekable_res = player.seek(Timestamp::from_secs(8), SeekMode::Accurate);
            assert!(
                matches!(unseekable_res, Err(PlayError::Unseekable)),
                "expected PlayError::Unseekable, got {unseekable_res:?}"
            );
            assert!(player.pending_rebase.is_some(), "Unseekable dropped held pending_rebase");
            assert!(anchor.is_rebase_armed(), "Unseekable disarmed held anchor");

            // A9-N3: NotRunning must also keep a held pending_rebase and its armed anchor, and
            // store pending_initial_seek so poll_event replays it once running (A10-N3).
            player.next_seek_override = Some(Err(CommandError::NotRunning));
            let not_running_res = player.seek(Timestamp::from_secs(9), SeekMode::Accurate);
            assert!(
                matches!(not_running_res, Ok(SeekStatus::Deferred)),
                "expected Deferred on NotRunning, got {not_running_res:?}"
            );
            assert!(
                player.pending_rebase.is_some(),
                "CommandError::NotRunning dropped held pending_rebase"
            );
            assert!(anchor.is_rebase_armed(), "CommandError::NotRunning disarmed held anchor");
            assert_eq!(
                player.pending_initial_seek,
                Some(SeekDispatch {
                    target: Timestamp::from_secs(9),
                    snap: SeekSnap::Accurate,
                    kind: SeekKind::Source,
                }),
                "A10-N3 regression: CommandError::NotRunning lost pending_initial_seek"
            );

            // Publish the index so the earlier held 6s seek (live 1s) settles, then drive
            // poll_event() to replay pending_initial_seek (9s) and verify it lands on DelayedSrc.
            publish_index.store(true, Ordering::Release);
            player.control.wake();
            let first_land_deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < first_land_deadline {
                if player.control.seek_gen() >= 1
                    && player.control.settled()
                    && landed_seek_ns.load(Ordering::Acquire) == Timestamp::from_secs(1).0
                {
                    break;
                }
                thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(
                landed_seek_ns.load(Ordering::Acquire),
                Timestamp::from_secs(1).0,
                "held initial 6s seek did not land at live target 1s"
            );

            let replay_deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < replay_deadline {
                let _ = player.poll_event();
                if player.pending_initial_seek.is_none()
                    && player.control.seek_gen() >= 2
                    && player.control.settled()
                    && landed_seek_ns.load(Ordering::Acquire) == Timestamp::from_secs(9).0
                {
                    break;
                }
                thread::sleep(Duration::from_millis(2));
            }
            assert!(
                player.pending_initial_seek.is_none(),
                "A10-N3 regression: pending_initial_seek was not consumed by poll_event"
            );
            assert_eq!(
                landed_seek_ns.load(Ordering::Acquire),
                Timestamp::from_secs(9).0,
                "A10-N3 regression: replayed NotRunning seek did not land at 9s"
            );

            player.stop();
        }

        // 2. With no held pending_rebase, CoreSeekPlan::Unseekable disarms the anchor (NF8).
        {
            struct UnseekableSrc;
            impl Element for UnseekableSrc {
                fn desc(&self) -> &'static ElementDesc {
                    &UNSEEKABLE_SRC_DESC
                }
                fn process(
                    &mut self,
                    ctx: &mut profluens_core::ctx::Ctx,
                    _inputs: profluens_core::batch::Inputs<'_>,
                ) -> Result<Flow, CoreError> {
                    if let Some(mut buf) = ctx.try_alloc() {
                        buf.memory.set_len(0);
                        buf.pts = Timestamp::ZERO;
                        ctx.out(profluens_core::id::SrcPad(0)).push(buf);
                    }
                    ctx.wake_within(Duration::from_millis(5));
                    Ok(Flow::Ok)
                }
            }

            let mut pipe = profluens_reactor::pipeline();
            let src = pipe.add(UnseekableSrc);
            let sink = pipe.add(DrainSink);
            pipe.link(src.src(profluens_core::id::SrcPad(0)), sink.sink(SinkPad(0))).unwrap();
            let mut player = Player::start_pipeline(
                pipe,
                CustomHandles {
                    tracks: Vec::new(),
                    duration: None,
                    frame_slot: None,
                    cue_board: None,
                    eq_handle: None,
                    gain_element: None,
                    audio_sink_element: None,
                    subtitle_sink_element: None,
                    video_buffer: None,
                    audio_buffer: None,
                    #[cfg(feature = "pipewire")]
                    audio_shared: None,
                    #[cfg(feature = "pipewire")]
                    capture_renderer: None,
                    rebuffer: RebufferConfig::default(),
                },
            )
            .unwrap();
            let start_deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < start_deadline && player.control.position().is_none() {
                thread::sleep(Duration::from_millis(2));
            }
            let anchor = GaplessAnchor::with_initial_base(1, false, Timestamp::from_secs(5));
            anchor.arm_rebase_on_flush(true);
            player.timeline.update_base(ItemId(1), Timestamp::from_secs(5));
            assert_eq!(
                player.control.plan(Timestamp::from_secs(1), SeekMode::Accurate),
                CoreSeekPlan::Unseekable
            );
            let res = player.post_source_seek(
                SeekDispatch {
                    target: Timestamp::from_secs(1),
                    snap: SeekSnap::Accurate,
                    kind: SeekKind::Source,
                },
                Some((ItemId(1), &anchor)),
            );
            assert!(matches!(res, Err(PlayError::Unseekable)), "got {res:?}");
            assert!(!anchor.is_rebase_armed());
            player.stop();
        }
    }

    #[cfg(feature = "pipewire")]
    #[test]
    fn r8_1_swap_keeps_accepted_deferred_after_partial_eos() {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let run_id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("pf-play-r8-1-{}-{run_id}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path_1 = dir.join("p1.wav");
        let path_2 = dir.join("p2.wav");
        let path_3 = dir.join("p3.wav");
        write_test_wav(&path_1, 12_000, 8_000);
        write_test_wav(&path_2, 96_000, -10_000);
        write_test_wav(&path_3, 12_000, 18_000);
        let config = PlayerConfig {
            audio: AudioTarget::Capture(OutConfig::default()),
            initial_next: Some(path_2.clone()),
            start_paused: true,
            buffer_config: PlaybackBufferConfig {
                max_ahead_ns: 200_000_000,
                ..PlaybackBufferConfig::default()
            },
            ..PlayerConfig::default()
        };
        let entered_window = Arc::new(AtomicBool::new(false));
        let release_window = Arc::new(AtomicBool::new(false));
        let entered_cb = Arc::clone(&entered_window);
        let release_cb = Arc::clone(&release_window);
        let mut player = Player::open_file_with_splice_setup(&path_1, config, |splice_arc| {
            let mut guard = splice_arc.lock().unwrap();
            guard.post_commit_before_swap_hook = Some(Box::new(move || {
                entered_cb.store(true, Ordering::Release);
                let wait = Instant::now() + Duration::from_secs(5);
                while Instant::now() < wait && !release_cb.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(1));
                }
            }));
        })
        .unwrap();
        let mut renderer = player.take_capture_renderer().unwrap();
        let mut scratch = [0.0f32; 512];
        let splice_arc = Arc::clone(player.splice.as_ref().unwrap());
        player.play();
        let win_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < win_deadline && !entered_window.load(Ordering::Acquire) {
            let _ = renderer.render(&mut scratch);
            let _ = player.poll_event();
            thread::sleep(Duration::from_millis(1));
        }
        assert!(entered_window.load(Ordering::Acquire));
        let incoming_anchor = {
            let guard = splice_arc.lock().unwrap();
            Arc::clone(guard.pending_commit_anchor.as_ref().expect("pending_commit_anchor"))
        };
        incoming_anchor
            .set_active_mask(crate::gapless::BRANCH_AUDIO | crate::gapless::BRANCH_VIDEO);
        let queued = player.queue_next_file(&path_3);
        assert!(matches!(queued, Ok(ItemId(3))), "queue got {queued:?}");
        assert!(incoming_anchor.should_hold_eos());
        // Marked for a seek ahead of the stamper's own, which then leaves the marks alone.
        let by_hand = incoming_anchor.seek_gen() + 1;
        incoming_anchor.mark_branch_eos(StampKind::Audio, by_hand);
        assert_eq!(incoming_anchor.state(), crate::gapless::AnchorState::Playing);
        assert!(incoming_anchor.should_hold_eos(), "has_next still set before swap");
        release_window.store(true, Ordering::Release);
        let mut saw_dropped = false;
        let mut swapped = false;
        let drop_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < drop_deadline {
            while let Some(event) = player.poll_event() {
                if matches!(event, PlayerEvent::QueueDropped { item_id: ItemId(3) }) {
                    saw_dropped = true;
                }
            }
            if !swapped {
                let guard = splice_arc.lock().unwrap();
                swapped = guard.pending_commit_anchor.is_none() && !guard.splice_in_edit;
            }
            if swapped && Instant::now() + Duration::from_millis(1500) > drop_deadline {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        let still_holds = incoming_anchor.should_hold_eos();
        incoming_anchor.mark_branch_eos(StampKind::Video, by_hand);
        let final_state = incoming_anchor.state();
        release_window.store(true, Ordering::Release);
        player.stop();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(swapped, "swap did not run");
        assert!(!saw_dropped, "swap dropped an item queue_next_file had accepted");
        assert!(still_holds, "swap cleared has_next set by queue_next_file");
        assert_eq!(
            final_state,
            crate::gapless::AnchorState::Held,
            "incoming item ended instead of holding for the accepted next item"
        );
    }
}
