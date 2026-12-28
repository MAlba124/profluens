//! Gapless playback primitives for timestamp rebasing (`BranchStamper`), EOS coordination
//! (`GaplessAnchor`), and audible item timeline tracking (`GaplessTimeline`).

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use profluens_audio::format::{AudioFormat, announce_raw, negotiated_audio_format};
use profluens_audio::trim::{position_at, time_at};
use profluens_core::batch::Inputs;
use profluens_core::buffer::Buffer;
use profluens_core::command::Control;
use profluens_core::couple::Coupling;
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::format::OfferDesc;
use profluens_core::id::{ElementId, SinkPad, SrcPad};
use profluens_core::time::Timestamp;
use profluens_probe::TrackKind;

use crate::tracks::{ChapterInfo, TrackInfo};

pub const BRANCH_AUDIO: u8 = 1 << 0;
pub const BRANCH_VIDEO: u8 = 1 << 1;
pub const BRANCH_TEXT: u8 = 1 << 2;

const MAX_TIMELINE_SEGMENTS: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ItemId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StampKind {
    Audio,
    Video,
    Text,
}

impl StampKind {
    pub const fn mask(self) -> u8 {
        match self {
            StampKind::Audio => BRANCH_AUDIO,
            StampKind::Video => BRANCH_VIDEO,
            StampKind::Text => BRANCH_TEXT,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum AnchorState {
    Playing = 0,
    Ended = 1,
    Held = 2,
    Released = 3,
}

impl AnchorState {
    fn from_u8(raw: u8) -> Self {
        match raw {
            1 => Self::Ended,
            2 => Self::Held,
            3 => Self::Released,
            _ => Self::Playing,
        }
    }
}

/// Asks the pipeline run thread to look whether the active item holds its end for the next one.
/// Any item may ask, one whose change failed runs on for a while, so the look alone decides.
pub struct SpliceSignal {
    requested: AtomicBool,
    control: Option<Arc<Control>>,
}

impl SpliceSignal {
    #[allow(clippy::disallowed_methods)]
    pub fn new(control: Arc<Control>) -> Arc<Self> {
        Arc::new(Self { requested: AtomicBool::new(false), control: Some(control) })
    }

    #[cfg(test)]
    #[allow(clippy::disallowed_methods)]
    pub fn headless() -> Arc<Self> {
        Arc::new(Self { requested: AtomicBool::new(false), control: None })
    }

    pub fn request(&self) {
        self.requested.store(true, Ordering::Release);
        if let Some(ctrl) = &self.control {
            ctrl.wake_driver();
        }
    }

    pub fn take(&self) -> bool {
        self.requested.swap(false, Ordering::AcqRel)
    }
}

/// Where an item lies on the pipeline's timeline. What the item stamps `start` plays at `base`,
/// both are 0 for one that plays on its own stamps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ItemLine {
    pub base: Timestamp,
    pub start: Timestamp,
}

impl ItemLine {
    pub const OWN: ItemLine = ItemLine { base: Timestamp::ZERO, start: Timestamp::ZERO };

    pub fn to_pipeline(self, item_pts: Timestamp) -> Timestamp {
        self.base.saturating_add(item_pts.saturating_sub(self.start))
    }

    pub fn to_item(self, pipeline_pts: Timestamp) -> Timestamp {
        pipeline_pts.saturating_sub(self.base).saturating_add(self.start)
    }

    pub fn is_moved(self) -> bool {
        self != Self::OWN
    }
}

/// How far an item is, in one word so that each step is taken and seen whole. The group of every
/// branch applies a seek on its own, so an end counts only under the seek it was reached in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Phase {
    /// The newest seek a branch has started over for.
    seek_gen: u64,
    retired: bool,
    has_next: bool,
    state: AnchorState,
    /// The branches at their end under that seek.
    ended: u8,
}

impl Phase {
    const fn pack(self) -> u64 {
        (self.seek_gen << 8)
            | ((self.retired as u64) << 6)
            | ((self.has_next as u64) << 5)
            | ((self.state as u64) << 3)
            | self.ended as u64
    }

    fn unpack(word: u64) -> Self {
        Self {
            seek_gen: word >> 8,
            retired: word & (1 << 6) != 0,
            has_next: word & (1 << 5) != 0,
            state: AnchorState::from_u8((word >> 3) as u8 & 3),
            ended: word as u8 & (BRANCH_AUDIO | BRANCH_VIDEO | BRANCH_TEXT),
        }
    }

    fn holds(self) -> bool {
        self.state == AnchorState::Held || (self.state == AnchorState::Playing && self.has_next)
    }

    fn is_over(self, needed: u8) -> bool {
        needed != 0 && self.ended & needed == needed
    }

    /// The first branch to get to a newer seek starts the item over for all of them.
    fn under(self, seek_gen: u64) -> Self {
        if seek_gen <= self.seek_gen {
            return self;
        }
        let state = if self.retired { self.state } else { AnchorState::Playing };
        Self { seek_gen, state, ended: 0, ..self }
    }

    /// `branch` starts over for the seek, the ends others reached behind it stand.
    fn flushed(self, branch: u8, seek_gen: u64, needed: u8) -> Self {
        if seek_gen < self.seek_gen {
            return self;
        }
        let mut next = self.under(seek_gen);
        next.ended &= !branch;
        if !next.retired && !next.is_over(needed) {
            next.state = AnchorState::Playing;
        }
        next
    }

    /// `branch` is at its end behind the seek. One from before a newer seek is none.
    fn at_end(self, branch: u8, seek_gen: u64, needed: u8) -> Self {
        if seek_gen < self.seek_gen {
            return self;
        }
        let mut next = self.under(seek_gen);
        next.ended |= branch;
        if !next.retired && next.state == AnchorState::Playing && next.is_over(needed) {
            next.state = if next.has_next { AnchorState::Held } else { AnchorState::Ended };
        }
        next
    }
}

/// Coordinates EOS, shared item base latching, and exact end-PTS handoff across all active
/// branches of a single playing item.
pub struct GaplessAnchor {
    active_mask: AtomicU8,
    /// A packed `Phase`.
    phase: AtomicU64,
    audio_end_ns: AtomicU64,
    video_end_ns: AtomicU64,
    latched_base_ns: AtomicU64,
    start_ns: AtomicU64,
    begins: Timestamp,
    rebase_on_next_flush: AtomicBool,
    signal: OnceLock<Arc<SpliceSignal>>,
}

impl GaplessAnchor {
    // Cold setup, once per media item.
    #[allow(clippy::disallowed_methods)]
    pub fn new(active_mask: u8, has_next: bool) -> Arc<Self> {
        Self::with_initial_base(active_mask, has_next, Timestamp::NONE)
    }

    // Cold setup, once per media item.
    #[allow(clippy::disallowed_methods)]
    pub fn with_initial_base(
        active_mask: u8,
        has_next: bool,
        initial_base: Timestamp,
    ) -> Arc<Self> {
        Self::with_line(
            active_mask,
            has_next,
            ItemLine { base: initial_base, start: Timestamp::ZERO },
        )
    }

    /// The base may be `NONE`, it is latched from the end of the item before then.
    // Cold setup, once per media item.
    #[allow(clippy::disallowed_methods)]
    pub fn with_line(active_mask: u8, has_next: bool, line: ItemLine) -> Arc<Self> {
        let phase =
            Phase { seek_gen: 0, retired: false, has_next, state: AnchorState::Playing, ended: 0 };
        Arc::new(Self {
            active_mask: AtomicU8::new(active_mask),
            phase: AtomicU64::new(phase.pack()),
            audio_end_ns: AtomicU64::new(0),
            video_end_ns: AtomicU64::new(0),
            latched_base_ns: AtomicU64::new(line.base.0),
            start_ns: AtomicU64::new(line.start.0),
            begins: line.start,
            rebase_on_next_flush: AtomicBool::new(false),
            signal: OnceLock::new(),
        })
    }

    pub fn set_active_mask(&self, mask: u8) {
        self.active_mask.store(mask, Ordering::Release);
    }

    pub fn active_mask(&self) -> u8 {
        self.active_mask.load(Ordering::Acquire)
    }

    /// The branches whose ends make up the end of the item.
    fn needed(&self) -> u8 {
        let active = self.active_mask();
        let media = active & (BRANCH_AUDIO | BRANCH_VIDEO);
        if media != 0 { media } else { active }
    }

    fn phase(&self) -> Phase {
        Phase::unpack(self.phase.load(Ordering::SeqCst))
    }

    /// Takes one step and gives the phase before and after it.
    fn turn(&self, step: impl Fn(Phase) -> Phase) -> (Phase, Phase) {
        let order = Ordering::SeqCst;
        let was = self.phase.update(order, order, |word| step(Phase::unpack(word)).pack());
        let was = Phase::unpack(was);
        (was, step(was))
    }

    pub fn state(&self) -> AnchorState {
        self.phase().state
    }

    pub fn is_ended(&self) -> bool {
        matches!(self.state(), AnchorState::Ended | AnchorState::Released)
    }

    pub fn is_retired(&self) -> bool {
        self.phase().retired
    }

    /// The seek behind which the item holds its end for the next one.
    pub fn held_under(&self) -> Option<u64> {
        let phase = self.phase();
        (phase.state == AnchorState::Held).then_some(phase.seek_gen)
    }

    /// The newest seek a branch has started over for.
    #[cfg(test)]
    pub fn seek_gen(&self) -> u64 {
        self.phase().seek_gen
    }

    pub fn set_signal(&self, signal: Arc<SpliceSignal>) {
        let _ = self.signal.set(signal);
    }

    /// Retires this anchor once a successor splice is committed or playback stops. It holds its
    /// end until it is released, whatever seek comes, as sinks at their end cancel the change.
    pub fn retire(&self) {
        self.turn(|phase| {
            let released = phase.state == AnchorState::Released;
            let state = if released { phase.state } else { AnchorState::Held };
            Phase { retired: true, has_next: false, state, ..phase }
        });
    }

    /// Reverses retirement when a committed splice fails at start and core rolls back (R3-3, R4-6,
    /// A5-N5). An item still at its end is `Ended` so `queue_next_file` returns `TooLate`, one
    /// sought since then plays.
    pub fn revive(&self) {
        let needed = self.needed();
        self.turn(|phase| {
            let over = phase.is_over(needed);
            let state = if over { AnchorState::Ended } else { AnchorState::Playing };
            Phase { retired: false, has_next: false, state, ..phase }
        });
    }

    /// Marks `has_next` on an item that is not over, also with branches at their end, when
    /// restoring a cancelled splice (R3-6).
    pub fn force_has_next(&self) -> bool {
        let step = |phase: Phase| {
            let over = matches!(phase.state, AnchorState::Ended | AnchorState::Released);
            Phase { has_next: !over && !phase.retired, ..phase }
        };
        self.turn(step).1.has_next
    }

    pub fn clear_has_next(&self) {
        self.turn(|phase| Phase { has_next: false, ..phase });
    }

    /// Updates the per-kind end timestamp. Text cues are excluded from gapless media boundaries.
    pub fn advance_end(&self, kind: StampKind, pts: Timestamp) {
        let Some(nanos) = pts.nanos() else {
            return;
        };
        match kind {
            StampKind::Audio => {
                self.audio_end_ns.fetch_max(nanos, Ordering::AcqRel);
            }
            StampKind::Video => {
                self.video_end_ns.fetch_max(nanos, Ordering::AcqRel);
            }
            StampKind::Text => {}
        }
    }

    fn end_of(&self, kind: StampKind) -> Timestamp {
        match kind {
            StampKind::Audio => Timestamp::from_nanos(self.audio_end_ns.load(Ordering::Acquire)),
            StampKind::Video => Timestamp::from_nanos(self.video_end_ns.load(Ordering::Acquire)),
            StampKind::Text => Timestamp::ZERO,
        }
    }

    /// Returns the gapless boundary end PTS. When audio is active, audio masters the boundary so
    /// a slightly longer video or subtitle track never introduces an audible gap.
    pub fn end_pts(&self) -> Timestamp {
        let mask = self.active_mask();
        if (mask & BRANCH_AUDIO) != 0 {
            Timestamp::from_nanos(self.audio_end_ns.load(Ordering::Acquire))
        } else {
            Timestamp::from_nanos(self.video_end_ns.load(Ordering::Acquire))
        }
    }

    /// Latches the shared item base once across all branches via compare-exchange so audio, video,
    /// and text stampers for the same item always observe the exact same base.
    pub fn latch_base(&self, prev: Option<&GaplessAnchor>) -> (Timestamp, bool) {
        let existing = self.latched_base_ns.load(Ordering::Acquire);
        if existing != Timestamp::NONE.0 {
            return (Timestamp::from_nanos(existing), false);
        }
        let computed = prev.map_or(0, |anchor| anchor.end_pts().nanos().unwrap_or(0));
        match self.latched_base_ns.compare_exchange(
            Timestamp::NONE.0,
            computed,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => (Timestamp::from_nanos(computed), true),
            Err(winner) => (Timestamp::from_nanos(winner), false),
        }
    }

    /// The first item of a player begins at pipeline time 0.
    fn begin_alone(&self) {
        self.latched_base_ns.store(0, Ordering::Release);
        self.audio_end_ns.store(0, Ordering::Release);
        self.video_end_ns.store(0, Ordering::Release);
    }

    /// The item stamp that plays at the base, 0 from the first seek on.
    pub fn start(&self) -> Timestamp {
        Timestamp::from_nanos(self.start_ns.load(Ordering::Acquire))
    }

    /// The item stamp it was first played from, seeks aside.
    pub fn begins(&self) -> Timestamp {
        self.begins
    }

    /// Puts the item on its own stamps and its end trackers to zero when a seek rebases it.
    pub fn reset_base_to_zero(&self) {
        self.clear_latched_base();
        self.audio_end_ns.store(0, Ordering::Release);
        self.video_end_ns.store(0, Ordering::Release);
    }

    /// Puts the item on its own stamps without wiping freshly stamped end trackers.
    pub fn clear_latched_base(&self) {
        self.start_ns.store(0, Ordering::Release);
        self.latched_base_ns.store(0, Ordering::Release);
    }

    /// Arms or disarms an atomic rebase-to-zero on the next `FlushStart`. Whether it was armed,
    /// a flush for an older seek takes it too.
    pub fn arm_rebase_on_flush(&self, arm: bool) -> bool {
        self.rebase_on_next_flush.swap(arm, Ordering::AcqRel)
    }

    pub fn is_rebase_armed(&self) -> bool {
        self.rebase_on_next_flush.load(Ordering::Acquire)
    }

    /// Marks `has_next` unless an active audio or video branch is at its end or the item is over.
    pub fn try_mark_has_next(&self) -> bool {
        let needed = self.needed();
        let step = |phase: Phase| {
            let over = matches!(phase.state, AnchorState::Ended | AnchorState::Released);
            Phase { has_next: !over && !phase.retired && phase.ended & needed == 0, ..phase }
        };
        self.turn(step).1.has_next
    }

    /// The branch is at its end behind the seek of `seek_gen`, the one its group applied last.
    pub fn mark_branch_eos(&self, kind: StampKind, seek_gen: u64) {
        let needed = self.needed();
        let (was, now) = self.turn(|phase| phase.at_end(kind.mask(), seek_gen, needed));
        if was.state != AnchorState::Held
            && now.state == AnchorState::Held
            && let Some(signal) = self.signal.get()
        {
            signal.request();
        }
    }

    /// Whether silence follows the last sound of the item up to the end of its pictures, which
    /// a next item waits for. The sound branch counts as ended once that is put out.
    fn fills_sound(&self, seek_gen: u64) -> bool {
        if self.active_mask() & BRANCH_VIDEO == 0 {
            return false;
        }
        // One step, so a next item is let in or finds the sound at its end.
        let needed = self.needed();
        let step = |phase: Phase| {
            if phase.holds() { phase } else { phase.at_end(BRANCH_AUDIO, seek_gen, needed) }
        };
        self.turn(step).1.holds()
    }

    fn has_ended(&self, kind: StampKind) -> bool {
        self.phase().ended & kind.mask() != 0
    }

    pub fn should_hold_eos(&self) -> bool {
        self.phase().holds()
    }

    /// Lets go of an end held for a next item, one that plays on behind a seek is left alone.
    pub fn release_hold(&self) {
        self.turn(|phase| match phase.state {
            AnchorState::Held => Phase { state: AnchorState::Released, ..phase },
            _ => phase,
        });
    }

    /// The branch starts over at `from` on the pipeline's timeline, its end if nothing follows,
    /// for the seek of `seek_gen`.
    pub fn reset_for_flush(&self, kind: StampKind, from: Timestamp, seek_gen: u64) {
        let needed = self.needed();
        if !self.is_retired() {
            if self.rebase_on_next_flush.swap(false, Ordering::AcqRel) {
                self.reset_base_to_zero();
            }
            let from = from.nanos().unwrap_or(0);
            match kind {
                StampKind::Audio => self.audio_end_ns.store(from, Ordering::Release),
                StampKind::Video => self.video_end_ns.store(from, Ordering::Release),
                StampKind::Text => {}
            }
        }
        self.turn(|phase| phase.flushed(kind.mask(), seek_gen, needed));
    }
}

#[derive(Clone, Debug)]
pub struct TimelineSegment {
    pub item_id: ItemId,
    pub base_pts: Timestamp,
    /// The item stamp that plays at `base_pts`.
    pub start_pts: Timestamp,
    pub duration: Option<Timestamp>,
    pub tracks: Vec<TrackInfo>,
    pub elements: Vec<ElementId>,
}

impl TimelineSegment {
    fn line(&self) -> ItemLine {
        let base = if self.base_pts.is_some() { self.base_pts } else { Timestamp::ZERO };
        ItemLine { base, start: self.start_pts }
    }

    /// The item position at `pipeline_pos`, where it starts before it plays.
    fn position_at(&self, pipeline_pos: Timestamp) -> Timestamp {
        if pipeline_pos.is_some() && self.base_pts.is_some() {
            self.line().to_item(pipeline_pos)
        } else {
            self.start_pts
        }
    }
}

/// Shared timeline mapping monotonic pipeline timestamps back to individual gapless items.
pub struct GaplessTimeline {
    segments: Mutex<Vec<TimelineSegment>>,
    chapters: Mutex<Vec<(ItemId, Vec<ChapterInfo>)>>,
}

impl GaplessTimeline {
    // Cold constructor, once per player.
    #[allow(clippy::disallowed_methods)]
    pub fn new(first: TimelineSegment) -> Arc<Self> {
        let mut segments = Vec::with_capacity(4);
        segments.push(first);
        Arc::new(Self {
            segments: Mutex::new(segments),
            chapters: Mutex::new(Vec::with_capacity(4)),
        })
    }

    pub fn set_chapters(&self, item_id: ItemId, list: Vec<ChapterInfo>) {
        let mut guard = self.chapters.lock().unwrap_or_else(|err| err.into_inner());
        if let Some((_, existing)) = guard.iter_mut().find(|(id, _)| *id == item_id) {
            *existing = list;
            return;
        }
        guard.push((item_id, list));
        if guard.len() > MAX_TIMELINE_SEGMENTS {
            guard.remove(0);
        }
    }

    // Cold UI query, once per opened or spliced item.
    #[allow(clippy::disallowed_methods)]
    pub fn chapters_for(&self, item_id: ItemId) -> Vec<ChapterInfo> {
        let guard = self.chapters.lock().unwrap_or_else(|err| err.into_inner());
        guard.iter().find(|(id, _)| *id == item_id).map_or_else(Vec::new, |(_, list)| list.clone())
    }

    pub fn register_segment(&self, segment: TimelineSegment) {
        let mut guard = self.segments.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(existing) = guard.iter_mut().find(|entry| entry.item_id == segment.item_id) {
            existing.base_pts = segment.base_pts;
            existing.start_pts = segment.start_pts;
            existing.duration = segment.duration;
            existing.tracks = segment.tracks;
            existing.elements = segment.elements;
            return;
        }
        guard.push(segment);
        if guard.len() > MAX_TIMELINE_SEGMENTS {
            guard.remove(0);
        }
    }

    pub fn remove(&self, item_id: ItemId) {
        let mut guard = self.segments.lock().unwrap_or_else(|err| err.into_inner());
        guard.retain(|entry| entry.item_id != item_id);
        let mut ch_guard = self.chapters.lock().unwrap_or_else(|err| err.into_inner());
        ch_guard.retain(|(id, _)| *id != item_id);
    }

    pub fn update_base(&self, item_id: ItemId, base_pts: Timestamp) {
        let mut guard = self.segments.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(existing) = guard.iter_mut().find(|entry| entry.item_id == item_id) {
            existing.base_pts = base_pts;
        }
    }

    pub fn update_duration(&self, item_id: ItemId, duration: Timestamp) {
        let mut guard = self.segments.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(existing) = guard.iter_mut().find(|entry| entry.item_id == item_id) {
            existing.duration = Some(duration);
        }
    }

    pub fn item_for_element(&self, element: ElementId) -> Option<ItemId> {
        let guard = self.segments.lock().unwrap_or_else(|err| err.into_inner());
        guard.iter().find(|entry| entry.elements.contains(&element)).map(|entry| entry.item_id)
    }

    pub fn register_elements(&self, item_id: ItemId, extra: &[ElementId]) {
        let mut guard = self.segments.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(existing) = guard.iter_mut().find(|entry| entry.item_id == item_id) {
            for &elem in extra {
                if !existing.elements.contains(&elem) {
                    existing.elements.push(elem);
                }
            }
        }
    }

    /// Puts the item on its own stamps and takes the ones before it off. One spliced in behind it
    /// since then stays. False where the item is not on the timeline.
    pub fn rebase(&self, item_id: ItemId) -> bool {
        let mut guard = self.segments.lock().unwrap_or_else(|err| err.into_inner());
        let Some(segment) = guard.iter_mut().find(|entry| entry.item_id == item_id) else {
            return false;
        };
        (segment.base_pts, segment.start_pts) = (Timestamp::ZERO, Timestamp::ZERO);
        guard.retain(|entry| entry.item_id >= item_id);
        let mut ch_guard = self.chapters.lock().unwrap_or_else(|err| err.into_inner());
        ch_guard.retain(|(id, _)| *id >= item_id);
        true
    }

    #[cfg(test)]
    pub fn reset_to(&self, segment: TimelineSegment) {
        let keep_id = segment.item_id;
        let mut guard = self.segments.lock().unwrap_or_else(|err| err.into_inner());
        guard.clear();
        guard.push(segment);
        let mut ch_guard = self.chapters.lock().unwrap_or_else(|err| err.into_inner());
        ch_guard.retain(|(id, _)| *id == keep_id);
    }

    /// Zero-allocation lookup of `(base_pts, video_frame_ns)` for hot scrub paths.
    pub fn base_and_frame_ns(&self, item_id: ItemId) -> (Timestamp, u64) {
        let guard = self.segments.lock().unwrap_or_else(|err| err.into_inner());
        let Some(seg) = guard.iter().find(|entry| entry.item_id == item_id) else {
            return (Timestamp::ZERO, 0);
        };
        let base = if seg.base_pts.is_some() { seg.base_pts } else { Timestamp::ZERO };
        let frame_ns = seg
            .tracks
            .iter()
            .find(|track| track.kind == TrackKind::Video)
            .map_or(0, |track| track.frame_ns);
        (base, frame_ns)
    }

    /// Resolves a pipeline timestamp to `(item_id, item_position, item_duration)`.
    /// When `pipeline_pos` is `NONE`, resolves to the earliest active segment rather than a
    /// pre-spliced future item that has not started playing yet.
    pub fn resolve(
        &self,
        pipeline_pos: Timestamp,
    ) -> Option<(ItemId, Timestamp, Option<Timestamp>)> {
        let guard = self.segments.lock().unwrap_or_else(|err| err.into_inner());
        let active = if pipeline_pos.is_none() {
            guard.first()?
        } else {
            guard
                .iter()
                .rev()
                .find(|seg| seg.base_pts.is_some() && pipeline_pos >= seg.base_pts)
                .or_else(|| guard.first())?
        };
        Some((active.item_id, active.position_at(pipeline_pos), active.duration))
    }

    /// Resolves `(item_id, item_pos, line, frame_ns)` in a single lock for hot scrub paths
    /// (PL-P17).
    pub fn resolve_with_line(
        &self,
        pipeline_pos: Timestamp,
    ) -> Option<(ItemId, Timestamp, ItemLine, u64)> {
        let guard = self.segments.lock().unwrap_or_else(|err| err.into_inner());
        let active = if pipeline_pos.is_none() {
            guard.first()?
        } else {
            guard
                .iter()
                .rev()
                .find(|seg| seg.base_pts.is_some() && pipeline_pos >= seg.base_pts)
                .or_else(|| guard.first())?
        };
        let frame_ns = active
            .tracks
            .iter()
            .find(|track| track.kind == TrackKind::Video)
            .map_or(0, |track| track.frame_ns);
        Some((active.item_id, active.position_at(pipeline_pos), active.line(), frame_ns))
    }

    pub fn line_of(&self, item_id: ItemId) -> ItemLine {
        let guard = self.segments.lock().unwrap_or_else(|err| err.into_inner());
        guard.iter().find(|seg| seg.item_id == item_id).map_or(ItemLine::OWN, TimelineSegment::line)
    }

    pub fn segment_for(&self, item_id: ItemId) -> Option<TimelineSegment> {
        let guard = self.segments.lock().unwrap_or_else(|err| err.into_inner());
        guard.iter().find(|seg| seg.item_id == item_id).cloned()
    }

    /// Returns the next segment strictly after `announced` up to `target` so back-to-back
    /// gapless splices emit `TrackChanged` in exact order even if polled late.
    pub fn next_segment_toward(
        &self,
        announced: ItemId,
        target: ItemId,
    ) -> Option<TimelineSegment> {
        let guard = self.segments.lock().unwrap_or_else(|err| err.into_inner());
        let target_idx = guard.iter().position(|seg| seg.item_id == target)?;
        if let Some(announced_idx) = guard.iter().position(|seg| seg.item_id == announced)
            && announced_idx < target_idx
        {
            return Some(guard[announced_idx + 1].clone());
        }
        Some(guard[target_idx].clone())
    }
}

static WILDCARD_OFFERS: [OfferDesc; 1] = [OfferDesc::wildcard()];
static SINKS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &WILDCARD_OFFERS }];
static SRCS: [PadDesc; 1] = [PadDesc { name: "src", offers: &WILDCARD_OFFERS }];
static COUPLINGS: [Coupling; 1] = [Coupling::through(0, 0)];

pub static DESC: ElementDesc = ElementDesc {
    name: "branchstamper",
    sinks: &SINKS,
    srcs: &SRCS,
    props: &[],
    sched: SchedHint::Active,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: None,
    io: false,
    couplings: &COUPLINGS,
};

/// What the sound branch of an item puts out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SoundState {
    /// The sound of the item.
    Sound,
    /// Silence behind its last sound while its pictures go on.
    Filling { begun: bool },
    /// Nothing more, the branch is marked ended.
    Ended,
}

/// The most a buffer of silence lasts, and how often a fill looks for new pictures.
const FILL_NS: u64 = 20_000_000;
const FILL_LOOK: Duration = Duration::from_millis(10);
/// Pictures that go on for no longer than this behind the sound are cut by the next item.
const FILL_FROM_NS: u64 = 40_000_000;

/// Zero-copy pass-through element that offsets an item's timestamps onto the continuous
/// gapless pipeline timeline and holds EOS while a queued next item is spliced in.
pub struct BranchStamper {
    item_id: ItemId,
    kind: StampKind,
    prev_anchor: Option<Arc<GaplessAnchor>>,
    own_anchor: Arc<GaplessAnchor>,
    timeline: Arc<GaplessTimeline>,
    audio_fmt: Option<AudioFormat>,
    eos_seen: bool,
    sound: SoundState,
    /// Where the sound of the track ends in item time, what is decoded past it is padding of its
    /// coder. `NONE` for unknown.
    sound_end: Timestamp,
    /// The time a picture has that does not state its own, 0 for unknown.
    frame_ns: u64,
    /// The last picture's end where neither it nor the track states one, from the step before it.
    last_picture: Option<(Timestamp, Timestamp)>,
    discard_retired: bool,
}

impl BranchStamper {
    pub const IN: SinkPad = SinkPad(0);
    pub const OUT: SrcPad = SrcPad(0);

    pub fn new(
        item_id: ItemId,
        kind: StampKind,
        prev_anchor: Option<Arc<GaplessAnchor>>,
        own_anchor: Arc<GaplessAnchor>,
        timeline: Arc<GaplessTimeline>,
    ) -> Self {
        if prev_anchor.is_none() {
            own_anchor.begin_alone();
        }
        Self {
            item_id,
            kind,
            prev_anchor,
            own_anchor,
            timeline,
            audio_fmt: None,
            eos_seen: false,
            sound: SoundState::Sound,
            sound_end: Timestamp::NONE,
            frame_ns: 0,
            last_picture: None,
            discard_retired: false,
        }
    }

    /// Cuts the sound at `end_ns` in item time, 0 for a track that does not state its end.
    pub fn with_sound_end(mut self, end_ns: u64) -> Self {
        self.sound_end = if end_ns > 0 { Timestamp::from_nanos(end_ns) } else { Timestamp::NONE };
        self
    }

    /// Takes what lies past the end of the sound off a buffer. False where nothing is left.
    fn cut_padding(&self, sound: &mut Buffer) -> bool {
        let format = self.audio_fmt.filter(|format| format.frame_stride() > 0);
        let Some(format) = format.filter(|_| self.sound_end.is_some() && sound.pts.is_some())
        else {
            return true;
        };
        let (rate, stride) = (format.sample_rate, format.frame_stride());
        let from = position_at(sound.pts, rate);
        let room = position_at(self.sound_end, rate).saturating_sub(from);
        if room >= (sound.memory.len() / stride) as u64 {
            return true;
        }
        let Some(kept) = sound.memory.slice(0, room as usize * stride).filter(|_| room > 0) else {
            return false;
        };
        sound.memory = kept;
        sound.duration = time_at(from + room, rate).saturating_sub(sound.pts);
        true
    }

    /// The time each picture of the track has where it does not state its own.
    pub fn with_frame_ns(mut self, frame_ns: u64) -> Self {
        self.frame_ns = frame_ns;
        self
    }

    /// Gives a picture without a duration the one of the track, else keeps the step from the
    /// picture before for the last one.
    fn time_picture(&mut self, picture: &mut Buffer, line: ItemLine) {
        let pts = if picture.pts.is_some() { line.to_pipeline(picture.pts) } else { picture.pts };
        if pts.is_none() || picture.duration.is_some() {
            self.last_picture = None;
        } else if self.frame_ns > 0 {
            picture.duration = Timestamp::from_nanos(self.frame_ns);
        } else {
            let (last, step) = self.last_picture.unwrap_or((pts, Timestamp::ZERO));
            let now = if pts > last { pts.saturating_sub(last) } else { step };
            self.last_picture = Some((pts.max(last), now));
        }
    }

    /// Puts out silence from the end of the sound up to the end of the pictures known so far, and
    /// marks the branch ended once those are over.
    fn fill(&mut self, ctx: &mut Ctx) {
        let SoundState::Filling { mut begun } = self.sound else { return };
        let anchor = Arc::clone(&self.own_anchor);
        // read ahead of the end, which no longer grows then
        let over = anchor.has_ended(StampKind::Video);
        let picture = anchor.end_of(StampKind::Video);
        let further = picture.saturating_sub(anchor.end_of(StampKind::Audio));
        begun |= further > Timestamp::from_nanos(FILL_FROM_NS);
        let format = self.audio_fmt.filter(|format| format.frame_stride() > 0);
        let done = match format.filter(|_| anchor.should_hold_eos()) {
            Some(format) if begun => put_silence(ctx, Self::OUT, &anchor, format, picture) && over,
            Some(_) => over,
            None => true,
        };
        self.sound = SoundState::Filling { begun };
        if done {
            anchor.mark_branch_eos(StampKind::Audio, ctx.applied_seek_gen());
            self.sound = SoundState::Ended;
        }
    }

    /// Holds the end of the branch while a next item is waited for.
    fn hold(&self, ctx: &mut Ctx) {
        if !self.own_anchor.should_hold_eos() {
            return;
        }
        ctx.hold_end();
        match self.sound {
            SoundState::Filling { .. } => ctx.wake_within(FILL_LOOK),
            SoundState::Sound | SoundState::Ended => ctx.await_outside(),
        }
    }

    fn active_line(&self) -> ItemLine {
        let (base, latched_now) = self.own_anchor.latch_base(self.prev_anchor.as_deref());
        if latched_now {
            self.timeline.update_base(self.item_id, base);
        }
        ItemLine { base, start: self.own_anchor.start() }
    }

    fn refresh_audio_format(&mut self, ctx: &Ctx) {
        if self.kind == StampKind::Audio {
            self.audio_fmt = negotiated_audio_format(ctx, Self::IN);
        }
    }
}

/// Puts out silence from the end of the item's sound up to `until`, as far as there is room.
/// Whether it got there.
fn put_silence(
    ctx: &mut Ctx,
    pad: SrcPad,
    anchor: &GaplessAnchor,
    format: AudioFormat,
    until: Timestamp,
) -> bool {
    let rate = format.sample_rate;
    let to = position_at(until, rate);
    let most = position_at(Timestamp::from_nanos(FILL_NS), rate);
    loop {
        let pts = anchor.end_of(StampKind::Audio);
        let from = position_at(pts, rate);
        let frames = to.saturating_sub(from).min(most);
        if frames == 0 {
            return true;
        }
        if !ctx.room(pad) {
            return false;
        }
        let bytes = frames as usize * format.frame_stride();
        let Ok(Some(mut silence)) = ctx.try_alloc_sized(bytes) else { return false };
        silence.memory.as_mut_full()[..bytes].fill(0);
        silence.memory.set_len(bytes);
        silence.pts = pts;
        anchor.advance_end(StampKind::Audio, time_at(from + frames, rate));
        ctx.out(pad).push(silence);
    }
}

/// Takes what lies before `start` off a cue. False for one that is over by then.
fn cut_cue(cue: &mut Buffer, start: Timestamp) -> bool {
    if cue.pts.is_none() || cue.pts >= start || cue.duration.is_none() {
        return true;
    }
    cue.duration = cue.duration.saturating_sub(start.saturating_sub(cue.pts));
    cue.duration > Timestamp::ZERO
}

impl Element for BranchStamper {
    fn desc(&self) -> &'static ElementDesc {
        &DESC
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        self.eos_seen = false;
        self.sound = SoundState::Sound;
        self.last_picture = None;
        self.discard_retired = false;
        self.refresh_audio_format(ctx);
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        if self.kind == StampKind::Audio && self.audio_fmt.is_none() {
            self.refresh_audio_format(ctx);
        }
        while let Some(mut buf) = inputs.pop() {
            if self.discard_retired && self.own_anchor.is_retired() {
                continue;
            }
            let line = self.active_line();
            let left = match self.kind {
                StampKind::Audio => self.cut_padding(&mut buf),
                StampKind::Text => cut_cue(&mut buf, line.start),
                StampKind::Video => {
                    self.time_picture(&mut buf, line);
                    true
                }
            };
            if !left {
                continue;
            }
            if buf.pts.is_some() {
                buf.pts = line.to_pipeline(buf.pts);
            }
            if buf.dts.is_some() {
                buf.dts = line.to_pipeline(buf.dts);
            }
            let end_pts = match (self.kind, self.audio_fmt, buf.pts.is_some()) {
                (StampKind::Audio, Some(fmt), true) if fmt.frame_stride() > 0 => {
                    let frames = (buf.memory.len() / fmt.frame_stride()) as u64;
                    let start_samples = position_at(buf.pts, fmt.sample_rate);
                    time_at(start_samples.saturating_add(frames), fmt.sample_rate)
                }
                (_, _, true) if buf.duration.is_some() => buf.pts.saturating_add(buf.duration),
                (_, _, true) => buf.pts,
                _ => Timestamp::NONE,
            };
            self.own_anchor.advance_end(self.kind, end_pts);
            ctx.out(Self::OUT).push(buf);
        }

        if self.eos_seen {
            self.fill(ctx);
            self.hold(ctx);
        }
        Ok(Flow::Ok)
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        match event {
            Event::FormatChange(fmt) => {
                self.refresh_audio_format(ctx);
                ctx.forward_format(Self::OUT, fmt.clone());
            }
            Event::Gap { until } => {
                let line = self.active_line();
                let shifted = if until.is_some() { line.to_pipeline(*until) } else { *until };
                ctx.push_event(Self::OUT, Event::Gap { until: shifted });
            }
            Event::Segment { base: seg_base, rate } => {
                let line = self.active_line();
                let shifted =
                    if seg_base.is_some() { line.to_pipeline(*seg_base) } else { *seg_base };
                ctx.push_event(Self::OUT, Event::Segment { base: shifted, rate: *rate });
            }
            Event::Tags(_) | Event::Patch { .. } => {
                ctx.push_event(Self::OUT, event.clone());
            }
            Event::FlushStart => {
                self.eos_seen = false;
                self.sound = SoundState::Sound;
                self.last_picture = None;
                // Drop re-sought audio from a draining retired item, but clear if revived (R3-3).
                self.discard_retired = self.own_anchor.is_retired();
                let from = ctx.presentation_point().unwrap_or(Timestamp::ZERO);
                self.own_anchor.reset_for_flush(self.kind, from, ctx.applied_seek_gen());
            }
            Event::Eos => {
                self.eos_seen = true;
                let seek_gen = ctx.applied_seek_gen();
                if let Some((pts, step)) = self.last_picture {
                    self.own_anchor.advance_end(self.kind, pts.saturating_add(step));
                }
                if self.kind == StampKind::Audio && self.own_anchor.fills_sound(seek_gen) {
                    self.sound = SoundState::Filling { begun: false };
                } else {
                    self.own_anchor.mark_branch_eos(self.kind, seek_gen);
                }
                self.hold(ctx);
            }
            _ => {}
        }
        Ok(())
    }
}

static SILENCE_DESC: ElementDesc = ElementDesc {
    name: "silentbranch",
    sinks: &[],
    srcs: &SILENCE_SRCS,
    props: &[],
    sched: SchedHint::Active,
    inputs: InputPolicy::None,
    latency: LatencyDesc::NONE,
    make_default: None,
    io: false,
    couplings: &[],
};
static SILENCE_SRCS: [PadDesc; 1] =
    [PadDesc { name: "src", offers: &profluens_audio::format::RAW_ANY_OFFER }];

/// The sound branch of an item without sound. Silence for as long as its pictures last, which
/// keeps the sound tail linked and the clock running from the item before to the next.
pub struct SilentBranch {
    prev_anchor: Option<Arc<GaplessAnchor>>,
    own_anchor: Arc<GaplessAnchor>,
    format: AudioFormat,
    over: bool,
}

impl SilentBranch {
    pub const OUT: SrcPad = SrcPad(0);

    pub fn new(
        prev_anchor: Option<Arc<GaplessAnchor>>,
        own_anchor: Arc<GaplessAnchor>,
        format: AudioFormat,
    ) -> Self {
        Self { prev_anchor, own_anchor, format, over: false }
    }
}

impl Element for SilentBranch {
    fn desc(&self) -> &'static ElementDesc {
        &SILENCE_DESC
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        self.over = false;
        announce_raw(ctx, Self::OUT, self.format, None);
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        if !self.over {
            // The pictures latch the base, the item before it is over by then.
            let over = self.own_anchor.has_ended(StampKind::Video) || self.own_anchor.is_retired();
            let picture = self.own_anchor.end_of(StampKind::Video);
            if picture > Timestamp::ZERO || over {
                let base = self.own_anchor.latch_base(self.prev_anchor.as_deref()).0;
                self.own_anchor.advance_end(StampKind::Audio, base);
            }
            let filled = put_silence(ctx, Self::OUT, &self.own_anchor, self.format, picture);
            if !(filled && over) {
                ctx.wake_within(FILL_LOOK);
                return Ok(Flow::Ok);
            }
            self.over = true;
            self.own_anchor.mark_branch_eos(StampKind::Audio, ctx.applied_seek_gen());
        }
        if self.own_anchor.should_hold_eos() {
            ctx.await_outside();
            return Ok(Flow::Ok);
        }
        Ok(Flow::Eos)
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if let Event::FlushStart = event {
            self.over = false;
            let from = ctx.presentation_point().unwrap_or(Timestamp::ZERO);
            self.own_anchor.reset_for_flush(StampKind::Audio, from, ctx.applied_seek_gen());
        }
        Ok(())
    }
}

static EMPTY_DESC: ElementDesc = ElementDesc {
    name: "emptybranch",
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

/// How often an empty branch looks whether its item is over.
const EMPTY_LOOK: Duration = Duration::from_millis(50);

/// The picture branch of an item without pictures. It puts out nothing and tells no format, its
/// link alone lets the picture tail play out the pictures of the item before and keeps the tail
/// for those of the next.
pub struct EmptyBranch {
    own_anchor: Arc<GaplessAnchor>,
    /// The tail knows that no picture is to come for now.
    told: bool,
}

impl EmptyBranch {
    pub const OUT: SrcPad = SrcPad(0);

    pub fn new(own_anchor: Arc<GaplessAnchor>) -> Self {
        Self { own_anchor, told: false }
    }
}

impl Element for EmptyBranch {
    fn desc(&self) -> &'static ElementDesc {
        &EMPTY_DESC
    }

    fn start(&mut self, _ctx: &mut Ctx) -> Result<(), Error> {
        self.told = false;
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        if !self.told {
            let until = ctx.presentation_point().unwrap_or(Timestamp::ZERO);
            ctx.push_event(Self::OUT, Event::Gap { until });
            self.told = true;
        }
        let over = self.own_anchor.is_retired() || self.own_anchor.has_ended(StampKind::Audio);
        if over && !self.own_anchor.should_hold_eos() {
            return Ok(Flow::Eos);
        }
        ctx.wake_within(EMPTY_LOOK);
        Ok(Flow::Ok)
    }

    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        self.told &= !matches!(event, Event::FlushStart);
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use profluens_audio::format::{FAMILY, FIELD_CHANNELS, FIELD_RATE, FIELD_SAMPLE};
    use profluens_core::format::ValueDesc;
    use profluens_core::harness::Harness;

    fn sample_segment(id: u64, base_ms: u64) -> TimelineSegment {
        TimelineSegment {
            item_id: ItemId(id),
            base_pts: Timestamp::from_millis(base_ms),
            start_pts: Timestamp::ZERO,
            duration: Some(Timestamp::from_millis(10)),
            tracks: Vec::new(),
            elements: vec![ElementId(id as u32)],
        }
    }

    #[test]
    fn stamper_chains_sample_exact_timestamps_across_items_and_rebases_dts() {
        let timeline = GaplessTimeline::new(sample_segment(1, 0));

        let anchor_one = GaplessAnchor::new(BRANCH_AUDIO, true);
        let stamper_one = BranchStamper::new(
            ItemId(1),
            StampKind::Audio,
            None,
            Arc::clone(&anchor_one),
            Arc::clone(&timeline),
        );

        let mut harness_one = Harness::new(stamper_one);
        let fields = [
            (FIELD_RATE, ValueDesc::Int(48_000)),
            (FIELD_CHANNELS, ValueDesc::Int(2)),
            (FIELD_SAMPLE, ValueDesc::Id("f32")),
        ];
        harness_one.fix_sink_format(BranchStamper::IN, FAMILY, &fields);

        let mut buf_one = harness_one.alloc(&vec![0u8; 480 * 8]);
        buf_one.pts = Timestamp::ZERO;
        buf_one.dts = Timestamp::ZERO;
        harness_one.push(buf_one).unwrap();
        let out_one = harness_one.pull(BranchStamper::OUT).unwrap();
        assert_eq!(out_one.pts, Timestamp::ZERO);
        assert_eq!(anchor_one.end_pts(), Timestamp::from_millis(10));

        timeline.register_segment(TimelineSegment {
            item_id: ItemId(2),
            base_pts: Timestamp::NONE,
            start_pts: Timestamp::ZERO,
            duration: Some(Timestamp::from_millis(10)),
            tracks: Vec::new(),
            elements: vec![ElementId(2)],
        });
        let anchor_two = GaplessAnchor::new(BRANCH_AUDIO, false);
        let stamper_two = BranchStamper::new(
            ItemId(2),
            StampKind::Audio,
            Some(Arc::clone(&anchor_one)),
            Arc::clone(&anchor_two),
            Arc::clone(&timeline),
        );
        let mut harness_two = Harness::new(stamper_two);
        harness_two.fix_sink_format(BranchStamper::IN, FAMILY, &fields);

        let mut buf_two = harness_two.alloc(&vec![0u8; 480 * 8]);
        buf_two.pts = Timestamp::ZERO;
        buf_two.dts = Timestamp::from_millis(2);
        harness_two.push(buf_two).unwrap();
        let out_two = harness_two.pull(BranchStamper::OUT).unwrap();
        assert_eq!(out_two.pts, Timestamp::from_millis(10));
        assert_eq!(out_two.dts, Timestamp::from_millis(12));
        assert_eq!(anchor_two.end_pts(), Timestamp::from_millis(20));

        // Resetting base to zero clears base and stale end trackers (NF2).
        anchor_two.reset_base_to_zero();
        assert_eq!(anchor_two.end_pts(), Timestamp::ZERO);
        let mut buf_three = harness_two.alloc(&vec![0u8; 480 * 8]);
        buf_three.pts = Timestamp::from_millis(5);
        harness_two.push(buf_three).unwrap();
        let out_three = harness_two.pull(BranchStamper::OUT).unwrap();
        assert_eq!(out_three.pts, Timestamp::from_millis(5));
        assert_eq!(anchor_two.end_pts(), Timestamp::from_millis(15));
    }

    /// A stamper of `kind` for an item whose own stamp 5 s plays at 1 s.
    fn from_5_at_1(kind: StampKind) -> (Harness, Arc<GaplessAnchor>, Arc<GaplessTimeline>) {
        let line = ItemLine { base: Timestamp::NONE, start: Timestamp::from_secs(5) };
        let timeline = GaplessTimeline::new(sample_segment(1, 0));
        timeline.register_segment(TimelineSegment {
            base_pts: Timestamp::NONE,
            start_pts: line.start,
            ..sample_segment(2, 0)
        });
        let before = GaplessAnchor::new(BRANCH_VIDEO, true);
        before.advance_end(StampKind::Video, Timestamp::from_secs(1));
        let own = GaplessAnchor::with_line(BRANCH_VIDEO, false, line);
        let stamper = BranchStamper::new(
            ItemId(2),
            kind,
            Some(before),
            Arc::clone(&own),
            Arc::clone(&timeline),
        );
        (Harness::new(stamper), own, timeline)
    }

    #[test]
    fn an_item_that_starts_at_5_s_is_put_on_from_the_end_of_the_one_before() {
        let (mut harness, own, timeline) = from_5_at_1(StampKind::Video);
        let stamped = |harness: &mut Harness, pts, dts| {
            let mut unit = harness.alloc(&[0u8; 8]);
            (unit.pts, unit.dts) = (Timestamp::from_millis(pts), Timestamp::from_millis(dts));
            harness.push(unit).unwrap();
            let out = harness.pull(BranchStamper::OUT).unwrap();
            (out.pts, out.dts)
        };
        let first = stamped(&mut harness, 5_040, 4_960);
        assert_eq!(first, (Timestamp::from_millis(1_040), Timestamp::from_secs(1)));

        let (item, shown, line, _) =
            timeline.resolve_with_line(Timestamp::from_millis(1_040)).unwrap();
        assert_eq!((item, shown), (ItemId(2), Timestamp::from_millis(5_040)));
        assert_eq!(line.to_pipeline(shown), Timestamp::from_millis(1_040));
        assert_eq!(timeline.line_of(ItemId(2)), line);

        own.reset_base_to_zero();
        let sought = stamped(&mut harness, 7_000, 7_000);
        assert_eq!(sought, (Timestamp::from_secs(7), Timestamp::from_secs(7)), "behind a seek");
    }

    #[test]
    fn a_cue_that_began_before_the_item_starts_is_cut_to_what_is_left_of_it() {
        let (mut harness, ..) = from_5_at_1(StampKind::Text);
        for (pts, duration) in [(3_000, 1_000), (4_000, 1_500), (5_200, 300)] {
            let mut cue = harness.alloc(b"cue");
            cue.pts = Timestamp::from_millis(pts);
            cue.duration = Timestamp::from_millis(duration);
            harness.push(cue).unwrap();
        }
        let shown: Vec<_> = std::iter::from_fn(|| harness.pull(BranchStamper::OUT))
            .map(|cue| (cue.pts, cue.duration))
            .collect();
        let at = |pts, duration| (Timestamp::from_millis(pts), Timestamp::from_millis(duration));
        assert_eq!(shown, [at(1_000, 500), at(1_200, 300)]);
    }

    /// The sound stamper of a film whose sound ends at 20 ms, 10 ms of it put out.
    fn sound_until_20(has_next: bool) -> (Harness, Arc<GaplessAnchor>) {
        let anchor = GaplessAnchor::new(BRANCH_AUDIO | BRANCH_VIDEO, has_next);
        let stamper = BranchStamper::new(
            ItemId(1),
            StampKind::Audio,
            None,
            Arc::clone(&anchor),
            GaplessTimeline::new(sample_segment(1, 0)),
        );
        let mut harness = Harness::new(stamper);
        let fields = [
            (FIELD_RATE, ValueDesc::Int(48_000)),
            (FIELD_CHANNELS, ValueDesc::Int(2)),
            (FIELD_SAMPLE, ValueDesc::Id("f32")),
        ];
        harness.fix_sink_format(BranchStamper::IN, FAMILY, &fields);
        let mut sound = harness.alloc(&vec![1u8; 960 * 8]);
        sound.pts = Timestamp::ZERO;
        harness.push(sound).unwrap();
        assert!(harness.pull(BranchStamper::OUT).is_some());
        (harness, anchor)
    }

    /// Where the silence put out since the last look starts and ends in ms.
    fn silence(harness: &mut Harness) -> Option<(u64, u64)> {
        harness.crank().unwrap();
        let mut span: Option<(u64, u64)> = None;
        while let Some(quiet) = harness.pull(BranchStamper::OUT) {
            assert!(quiet.memory.data().iter().all(|&byte| byte == 0));
            let from = quiet.pts.nanos().unwrap() / 1_000_000;
            assert!(span.is_none_or(|(_, end)| end == from), "{span:?} then {from}");
            let to = from + quiet.memory.len() as u64 / 8 / 48;
            assert!(to - from <= 20, "a buffer of {from} to {to}");
            span = Some((span.map_or(from, |(first, _)| first), to));
        }
        span
    }

    #[test]
    fn silence_follows_the_sound_as_far_as_the_pictures_are_known_while_a_film_is_queued() {
        let (mut harness, anchor) = sound_until_20(true);
        anchor.advance_end(StampKind::Video, Timestamp::from_millis(100));
        harness.push_event(Event::Eos).unwrap();
        assert_eq!(silence(&mut harness), Some((20, 100)));
        assert_eq!(silence(&mut harness), None, "no new picture");
        anchor.advance_end(StampKind::Video, Timestamp::from_millis(140));
        assert_eq!(silence(&mut harness), Some((100, 140)));
        assert_eq!(anchor.state(), AnchorState::Playing);
        assert!(anchor.try_mark_has_next(), "another film may still be queued");

        anchor.advance_end(StampKind::Video, Timestamp::from_millis(150));
        anchor.mark_branch_eos(StampKind::Video, anchor.seek_gen());
        assert_eq!(anchor.state(), AnchorState::Playing, "the last 10 ms are to be filled");
        assert_eq!(silence(&mut harness), Some((140, 150)));
        assert_eq!(anchor.state(), AnchorState::Held);
        assert_eq!(anchor.end_pts(), Timestamp::from_millis(150));
    }

    #[test]
    fn pictures_that_go_on_for_less_than_40_ms_and_films_without_a_next_one_get_no_silence() {
        for (has_next, picture, state) in
            [(true, 55, AnchorState::Held), (false, 500, AnchorState::Ended)]
        {
            let (mut harness, anchor) = sound_until_20(has_next);
            anchor.advance_end(StampKind::Video, Timestamp::from_millis(picture));
            harness.push_event(Event::Eos).unwrap();
            assert_eq!(silence(&mut harness), None);
            anchor.mark_branch_eos(StampKind::Video, anchor.seek_gen());
            assert_eq!(silence(&mut harness), None);
            assert_eq!((anchor.state(), anchor.end_pts()), (state, Timestamp::from_millis(20)));
        }
    }

    #[test]
    fn a_fill_ends_with_its_queue_and_starts_over_behind_a_flush() {
        let (mut harness, anchor) = sound_until_20(true);
        anchor.advance_end(StampKind::Video, Timestamp::from_millis(100));
        harness.push_event(Event::Eos).unwrap();
        assert!(silence(&mut harness).is_some());
        anchor.clear_has_next();
        anchor.advance_end(StampKind::Video, Timestamp::from_millis(200));
        assert_eq!(silence(&mut harness), None, "the queue was cleared");
        assert!(!anchor.should_hold_eos());
        assert!(!anchor.try_mark_has_next(), "the end of the sound is let go");

        harness.push_event(Event::FlushStart).unwrap();
        assert!(anchor.try_mark_has_next());
        anchor.advance_end(StampKind::Video, Timestamp::from_millis(300));
        assert_eq!(silence(&mut harness), None, "the sound is not over");
    }

    #[test]
    fn an_item_sought_behind_its_end_ends_at_the_target_and_the_next_follows_there() {
        for armed in [false, true] {
            let (mut harness, anchor) = sound_until_20(true);
            anchor.arm_rebase_on_flush(armed);
            harness.seek_to(Timestamp::from_millis(300), None).unwrap();
            harness.push_event(Event::Eos).unwrap();
            assert_eq!(silence(&mut harness), None);
            anchor.advance_end(StampKind::Video, Timestamp::from_millis(400));
            assert_eq!(silence(&mut harness), Some((300, 400)), "from the target on");
            anchor.mark_branch_eos(StampKind::Video, anchor.seek_gen());
            silence(&mut harness);
            let next = GaplessAnchor::new(BRANCH_AUDIO, false);
            assert_eq!(next.latch_base(Some(&anchor)).0, Timestamp::from_millis(400));
        }
    }

    #[test]
    fn the_last_picture_ends_by_its_own_duration_or_its_track_s_or_the_step_before_it() {
        for (duration, frame_ns, end) in [(70, 40_000_000, 170), (0, 40_000_000, 140), (0, 0, 150)]
        {
            let anchor = GaplessAnchor::new(BRANCH_VIDEO, true);
            let timeline = GaplessTimeline::new(sample_segment(1, 0));
            let kind = StampKind::Video;
            let stamper = BranchStamper::new(ItemId(1), kind, None, Arc::clone(&anchor), timeline);
            let mut harness = Harness::new(stamper.with_frame_ns(frame_ns));
            for pts in [0, 50, 100] {
                let mut picture = harness.alloc(&[1]);
                picture.pts = Timestamp::from_millis(pts);
                if duration > 0 {
                    picture.duration = Timestamp::from_millis(duration);
                }
                harness.push(picture).unwrap();
            }
            harness.push_event(Event::Eos).unwrap();
            assert_eq!(anchor.end_pts(), Timestamp::from_millis(end), "{duration} {frame_ns}");
        }
    }

    #[test]
    fn what_a_coder_padded_behind_the_end_of_the_sound_is_cut_to_the_sample() {
        // item time 5 s plays at 1 s, the sound ends 1000 samples into the second buffer
        let line = ItemLine { base: Timestamp::NONE, start: Timestamp::from_secs(5) };
        let before = GaplessAnchor::new(BRANCH_AUDIO, true);
        before.advance_end(StampKind::Audio, Timestamp::from_secs(1));
        let own = GaplessAnchor::with_line(BRANCH_AUDIO, false, line);
        let end = time_at(5 * 48_000 + 2_024, 48_000);
        let stamper = BranchStamper::new(
            ItemId(1),
            StampKind::Audio,
            Some(before),
            Arc::clone(&own),
            GaplessTimeline::new(sample_segment(1, 0)),
        );
        let mut harness = Harness::new(stamper.with_sound_end(end.0));
        let fields = [
            (FIELD_RATE, ValueDesc::Int(48_000)),
            (FIELD_CHANNELS, ValueDesc::Int(2)),
            (FIELD_SAMPLE, ValueDesc::Id("f32")),
        ];
        harness.fix_sink_format(BranchStamper::IN, FAMILY, &fields);
        for unit in 0..4 {
            let mut sound = harness.alloc(&[1u8; 1024 * 8]);
            sound.pts = time_at(5 * 48_000 + unit * 1024, 48_000);
            harness.push(sound).unwrap();
        }
        let frames: Vec<usize> = std::iter::from_fn(|| harness.pull(BranchStamper::OUT))
            .map(|sound| sound.memory.len() / 8)
            .collect();
        assert_eq!(frames, [1024, 1000]);
        assert_eq!(own.end_pts(), time_at(48_000 + 2_024, 48_000), "the next item follows there");
    }

    #[test]
    fn anchor_audio_masters_boundary_over_longer_video_and_text() {
        let anchor = GaplessAnchor::new(BRANCH_AUDIO | BRANCH_VIDEO | BRANCH_TEXT, false);
        anchor.advance_end(StampKind::Audio, Timestamp::from_secs(10));
        anchor.advance_end(StampKind::Video, Timestamp::from_millis(10_040));
        anchor.advance_end(StampKind::Text, Timestamp::from_secs(15));
        assert_eq!(anchor.end_pts(), Timestamp::from_secs(10));

        // Video-only anchor uses video end and still ignores text.
        let video_only = GaplessAnchor::new(BRANCH_VIDEO | BRANCH_TEXT, false);
        video_only.advance_end(StampKind::Video, Timestamp::from_secs(8));
        video_only.advance_end(StampKind::Text, Timestamp::from_secs(12));
        assert_eq!(video_only.end_pts(), Timestamp::from_secs(8));
    }

    #[test]
    fn anchor_state_machine_truth_table_and_fire_once() {
        let signal = SpliceSignal::headless();
        let anchor = GaplessAnchor::new(BRANCH_AUDIO | BRANCH_VIDEO | BRANCH_TEXT, true);
        anchor.set_signal(Arc::clone(&signal));

        // Text alone does not trigger.
        anchor.mark_branch_eos(StampKind::Text, anchor.seek_gen());
        assert_eq!(anchor.state(), AnchorState::Playing);
        assert!(!signal.take());

        // Audio alone does not trigger while video is active.
        anchor.mark_branch_eos(StampKind::Audio, anchor.seek_gen());
        assert_eq!(anchor.state(), AnchorState::Playing);
        assert!(anchor.should_hold_eos());

        // Video completes A|V -> transitions to Held and fires trigger once.
        anchor.mark_branch_eos(StampKind::Video, anchor.seek_gen());
        assert_eq!(anchor.state(), AnchorState::Held);
        assert!(anchor.should_hold_eos());
        assert!(signal.take());

        // Repeating mark_branch_eos does not double-fire.
        anchor.mark_branch_eos(StampKind::Video, anchor.seek_gen());
        assert!(!signal.take());

        // Release hold transitions to Released.
        anchor.release_hold();
        assert_eq!(anchor.state(), AnchorState::Released);
        assert!(!anchor.should_hold_eos());

        // Flush resets an unretired anchor to Playing and keeps signal armed (NF9).
        anchor.reset_for_flush(StampKind::Audio, Timestamp::ZERO, anchor.seek_gen());
        assert_eq!(anchor.state(), AnchorState::Playing);

        // Second EOS after a flush re-fires the armed signal cleanly.
        anchor.mark_branch_eos(StampKind::Audio, anchor.seek_gen());
        anchor.mark_branch_eos(StampKind::Video, anchor.seek_gen());
        assert_eq!(anchor.state(), AnchorState::Held);
        assert!(signal.take());
        anchor.reset_for_flush(StampKind::Audio, Timestamp::ZERO, anchor.seek_gen());

        // Without has_next, partial audio EOS rejects try_mark_has_next (PL-P11 / PL-N6).
        anchor.clear_has_next();
        anchor.mark_branch_eos(StampKind::Audio, anchor.seek_gen());
        assert!(!anchor.try_mark_has_next());
        anchor.mark_branch_eos(StampKind::Video, anchor.seek_gen());
        assert_eq!(anchor.state(), AnchorState::Ended);
        assert!(anchor.is_ended());
        assert!(!anchor.should_hold_eos());
    }

    /// Where the branches of a film stand after each took a seek behind its end and got there,
    /// one branch after the other.
    fn sought_in_order(order: [StampKind; 3]) -> (AnchorState, bool) {
        let anchor = GaplessAnchor::new(BRANCH_AUDIO | BRANCH_VIDEO | BRANCH_TEXT, true);
        let signal = SpliceSignal::headless();
        anchor.set_signal(Arc::clone(&signal));
        let timeline = GaplessTimeline::new(sample_segment(1, 0));
        let mut branches = order.map(|kind| {
            let (own, line) = (Arc::clone(&anchor), Arc::clone(&timeline));
            Harness::new(BranchStamper::new(ItemId(1), kind, None, own, line))
        });
        for branch in &mut branches {
            branch.seek_to(Timestamp::from_millis(3_400), None).unwrap();
            branch.push_event(Event::Eos).unwrap();
        }
        for branch in &mut branches {
            branch.crank().unwrap();
        }
        (anchor.state(), signal.take())
    }

    #[test]
    fn an_end_reached_behind_a_seek_outlives_the_later_flush_of_another_branch() {
        use StampKind::{Audio, Text, Video};
        for order in [
            [Video, Audio, Text],
            [Video, Text, Audio],
            [Audio, Video, Text],
            [Audio, Text, Video],
            [Text, Video, Audio],
            [Text, Audio, Video],
        ] {
            let held = (AnchorState::Held, true);
            assert_eq!(sought_in_order(order), held, "the next item is asked for, {order:?}");
        }
    }

    #[test]
    fn an_end_from_before_a_seek_counts_for_nothing_behind_it() {
        let anchor = GaplessAnchor::new(BRANCH_AUDIO | BRANCH_VIDEO, true);
        anchor.mark_branch_eos(StampKind::Audio, 0);
        anchor.reset_for_flush(StampKind::Video, Timestamp::ZERO, 1);
        anchor.mark_branch_eos(StampKind::Video, 1);
        assert_eq!(anchor.held_under(), None, "the sound has yet to start over");
        anchor.mark_branch_eos(StampKind::Audio, 0);
        assert_eq!(anchor.held_under(), None, "it ends on its way there");
        anchor.reset_for_flush(StampKind::Audio, Timestamp::ZERO, 1);
        anchor.mark_branch_eos(StampKind::Audio, 1);
        assert_eq!(anchor.held_under(), Some(1));
        // a seek the pictures have left behind already
        anchor.reset_for_flush(StampKind::Video, Timestamp::ZERO, 3);
        anchor.mark_branch_eos(StampKind::Video, 3);
        anchor.reset_for_flush(StampKind::Audio, Timestamp::ZERO, 2);
        anchor.mark_branch_eos(StampKind::Audio, 2);
        assert_eq!(anchor.held_under(), None);
        anchor.reset_for_flush(StampKind::Audio, Timestamp::ZERO, 3);
        anchor.mark_branch_eos(StampKind::Audio, 3);
        assert_eq!(anchor.held_under(), Some(3));
    }

    #[test]
    fn an_item_sought_while_its_change_is_on_its_way_holds_its_end_until_that_settles() {
        let anchor = GaplessAnchor::new(BRANCH_AUDIO, true);
        anchor.mark_branch_eos(StampKind::Audio, 0);
        anchor.reset_for_flush(StampKind::Audio, Timestamp::ZERO, 1);
        anchor.retire();
        anchor.mark_branch_eos(StampKind::Audio, 1);
        assert!(anchor.should_hold_eos(), "the sinks would end ahead of the next item");
        anchor.release_hold();
        assert!(!anchor.should_hold_eos());
    }

    #[test]
    fn a_phase_comes_back_from_its_word() {
        use AnchorState::{Ended, Held, Playing, Released};
        for (seek_gen, state) in [(0, Playing), (1, Ended), (77, Held), ((1 << 56) - 1, Released)] {
            for bits in 0..32u8 {
                let (retired, has_next) = (bits & 8 != 0, bits & 16 != 0);
                let phase = Phase { seek_gen, retired, has_next, state, ended: bits & 7 };
                assert_eq!(Phase::unpack(phase.pack()), phase);
            }
        }
    }

    /// A next item is queued while the only branch gets to its end. Either it is let in and the
    /// item holds, or it is refused and the item ends.
    #[test]
    fn a_next_item_queued_at_the_end_is_held_for_or_refused() {
        for round in 0..2_000 {
            let anchor = GaplessAnchor::new(BRANCH_AUDIO, false);
            let gate = std::sync::Barrier::new(2);
            let let_in = std::thread::scope(|scope| {
                scope.spawn(|| {
                    gate.wait();
                    anchor.mark_branch_eos(StampKind::Audio, 0);
                });
                gate.wait();
                anchor.try_mark_has_next()
            });
            let state = if let_in { AnchorState::Held } else { AnchorState::Ended };
            assert_eq!(anchor.state(), state, "round {round}, let in {let_in}");
        }
    }

    #[test]
    fn retired_anchor_flush_and_eos_never_rehold_eos() {
        let signal = SpliceSignal::headless();
        let anchor = GaplessAnchor::new(BRANCH_AUDIO, true);
        anchor.set_signal(Arc::clone(&signal));

        anchor.mark_branch_eos(StampKind::Audio, anchor.seek_gen());
        assert_eq!(anchor.state(), AnchorState::Held);
        assert!(signal.take());

        // Commit retires anchor and hook settles to release the hold.
        anchor.retire();
        anchor.release_hold();
        assert_eq!(anchor.state(), AnchorState::Released);
        assert!(!anchor.should_hold_eos());
        assert!(!anchor.try_mark_has_next());

        // A post-splice source seek flushes the draining stamper and re-delivers EOS (R2-1).
        anchor.reset_for_flush(StampKind::Audio, Timestamp::ZERO, anchor.seek_gen());
        assert_eq!(anchor.state(), AnchorState::Released);
        assert!(!anchor.should_hold_eos());
        anchor.mark_branch_eos(StampKind::Audio, anchor.seek_gen());
        assert_eq!(anchor.state(), AnchorState::Released);
        assert!(!anchor.should_hold_eos());
        assert!(!signal.take());
    }

    #[test]
    fn subtitle_eos_does_not_reject_queue_next_before_media_ends() {
        let anchor = GaplessAnchor::new(BRANCH_AUDIO | BRANCH_VIDEO | BRANCH_TEXT, false);
        // Text branch reaches EOS ~15s early because subtitles are not held in PlaybackBuffer.
        anchor.mark_branch_eos(StampKind::Text, anchor.seek_gen());
        assert_eq!(anchor.state(), AnchorState::Playing);
        // Queuing the next item must still succeed until an active audio/video branch ends (R2-2).
        assert!(anchor.try_mark_has_next());
        assert!(anchor.should_hold_eos());
    }

    #[test]
    fn shared_base_latches_identically_across_branches() {
        let prev = GaplessAnchor::new(BRANCH_AUDIO, false);
        prev.advance_end(StampKind::Audio, Timestamp::from_secs(12));

        let next = GaplessAnchor::new(BRANCH_AUDIO | BRANCH_VIDEO, false);
        let (base_a, won_a) = next.latch_base(Some(&prev));
        assert_eq!(base_a, Timestamp::from_secs(12));
        assert!(won_a);

        // Even if prev changes later, second branch sees the exact same latched base.
        prev.advance_end(StampKind::Audio, Timestamp::from_secs(99));
        let (base_v, won_v) = next.latch_base(Some(&prev));
        assert_eq!(base_v, Timestamp::from_secs(12));
        assert!(!won_v);
    }

    #[test]
    fn timeline_handles_none_remove_eviction_and_demux_lookup() {
        let timeline = GaplessTimeline::new(sample_segment(1, 0));
        timeline.register_segment(sample_segment(2, 10));
        // NONE resolves to first segment, not pre-spliced future item.
        assert_eq!(
            timeline.resolve(Timestamp::NONE),
            Some((ItemId(1), Timestamp::ZERO, Some(Timestamp::from_millis(10))))
        );
        assert_eq!(timeline.item_for_element(ElementId(2)), Some(ItemId(2)));

        timeline.remove(ItemId(2));
        assert!(timeline.segment_for(ItemId(2)).is_none());

        for idx in 2..=10u64 {
            timeline.register_segment(sample_segment(idx, idx * 10));
        }
        assert!(timeline.segment_for(ItemId(1)).is_none());
        assert!(timeline.segment_for(ItemId(10)).is_some());
    }

    #[test]
    fn revived_anchor_accepts_queue_next_and_stamper_flows_audio_after_flush() {
        let timeline = GaplessTimeline::new(sample_segment(1, 0));
        let anchor = GaplessAnchor::new(BRANCH_AUDIO, true);
        let stamper = BranchStamper::new(
            ItemId(1),
            StampKind::Audio,
            None,
            Arc::clone(&anchor),
            Arc::clone(&timeline),
        );
        let mut harness = Harness::new(stamper);
        let fields = [
            (FIELD_RATE, ValueDesc::Int(48_000)),
            (FIELD_CHANNELS, ValueDesc::Int(2)),
            (FIELD_SAMPLE, ValueDesc::Id("f32")),
        ];
        harness.fix_sink_format(BranchStamper::IN, FAMILY, &fields);

        // Simulate commit retiring the anchor, then ChangeFailed calling revive() (R3-3).
        anchor.mark_branch_eos(StampKind::Audio, anchor.seek_gen());
        anchor.retire();
        assert!(anchor.is_retired());
        assert!(!anchor.try_mark_has_next());

        anchor.revive();
        assert!(!anchor.is_retired());
        // R4-6: revive() keeps ended_mask and sets Ended so queue_next returns TooLate until a
        // flush.
        assert_eq!(anchor.state(), AnchorState::Ended);
        assert!(!anchor.should_hold_eos());
        assert!(
            !anchor.try_mark_has_next(),
            "R4-6 regression: revived ended anchor accepted queue_next before flush"
        );

        // Flush restores Playing so queue_next succeeds and stamper flows audio without
        // discard_retired (R3-3, R4-6).
        harness.push_event(Event::FlushStart).unwrap();
        assert_eq!(anchor.state(), AnchorState::Playing);
        assert!(
            anchor.try_mark_has_next(),
            "R3-3 regression: revived anchor rejected queue_next after flush"
        );
        let mut buf = harness.alloc(&vec![0u8; 480 * 8]);
        buf.pts = Timestamp::from_millis(100);
        harness.push(buf).unwrap();
        let out = harness
            .pull(BranchStamper::OUT)
            .expect("R3-3 regression: revived stamper dropped buffer after flush");
        assert_eq!(out.pts, Timestamp::from_millis(100));
    }

    #[test]
    fn clear_latched_base_preserves_end_pts_while_zeroing_base() {
        let anchor = GaplessAnchor::with_initial_base(BRANCH_AUDIO, false, Timestamp::from_secs(5));
        anchor.advance_end(StampKind::Audio, Timestamp::from_secs(2));
        // App-side seek rebase zeroes only latched_base_ns, preserving freshly stamped end_pts
        // (A-N6).
        anchor.clear_latched_base();
        let (base, _) = anchor.latch_base(None);
        assert_eq!(base, Timestamp::ZERO);
        assert_eq!(anchor.end_pts(), Timestamp::from_secs(2));
    }

    #[test]
    fn revive_restores_playing_when_flush_moved_since_retire() {
        let anchor = GaplessAnchor::new(BRANCH_AUDIO, true);
        anchor.mark_branch_eos(StampKind::Audio, anchor.seek_gen());
        anchor.retire();
        assert!(anchor.is_retired());

        // A seek flush arrives between retire() (at commit) and revive() (at ChangeFailed).
        anchor.reset_for_flush(StampKind::Audio, Timestamp::ZERO, anchor.seek_gen());
        anchor.revive();
        assert!(!anchor.is_retired());
        assert_eq!(
            anchor.state(),
            AnchorState::Playing,
            "A5-N5 regression: revive() did not restore Playing after mid-retirement flush"
        );
        assert!(
            anchor.try_mark_has_next(),
            "A5-N5 regression: queue_next_file rejected after mid-retirement flush + revive"
        );
    }
}
