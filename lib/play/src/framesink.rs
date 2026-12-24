//! Video frame handoff sink supporting zero-copy `video/gpu` DMA-BUF frames and `video/raw`.
//!
//! Frame timestamps (`PresentedFrame::pts()`) are in pipeline stream time (base-shifted for
//! gapless items). Use `Player::shown_pts()` for item-relative timestamps.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use profluens_core::batch::Inputs;
use profluens_core::buffer::{Buffer, BufferFlags};
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::format::{OfferDesc, OfferSpec, Value};
use profluens_core::id::SinkPad;
use profluens_core::memory::Memory;
use profluens_core::time::Timestamp;
use profluens_video::color::{FIELD_ROTATION, StreamColor};
use profluens_video::format::{
    FIELD_HEIGHT, FIELD_PIXFMT, FIELD_WIDTH, PixelFormat, RAW_ANY_OFFER,
};
use profluens_video::gpuframe::{
    DRM_FORMAT_MOD_INVALID, DmabufFormat, FAMILY_VIDEO_GPU, FrameRx, GpuFrame, GpuFrameChannel,
    GpuFrameHeader, link_modifier, with_gpu_offers,
};

static RAW_SINKS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &RAW_ANY_OFFER }];

static PROBED_SINKS: [PadDesc; 1] = [PadDesc { name: "sink", offers: OfferDesc::PROBED }];

// Cold registry descriptor.
#[allow(clippy::disallowed_methods)]
pub static DESC_RAW: ElementDesc = ElementDesc {
    name: "framesink",
    sinks: &RAW_SINKS,
    srcs: &[],
    props: &[],
    sched: SchedHint::Active,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: Some(|| Box::new(FrameSink::raw().0)),
    io: false,
    couplings: &[],
};

// Cold registry descriptor.
#[allow(clippy::disallowed_methods)]
pub static DESC_GPU: ElementDesc = ElementDesc {
    name: "framesink_gpu",
    sinks: &PROBED_SINKS,
    srcs: &[],
    props: &[],
    sched: SchedHint::Active,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: None,
    io: false,
    couplings: &[],
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameSinkError {
    NoGpuChannel,
}

impl fmt::Display for FrameSinkError {
    fn fmt(&self, fmt_out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FrameSinkError::NoGpuChannel => {
                fmt_out.write_str("gpu frame channel receiver is missing or already claimed")
            }
        }
    }
}

impl std::error::Error for FrameSinkError {}

pub struct PresentedGpuFrame {
    pub pts: Timestamp,
    pub duration: Timestamp,
    pub frame: GpuFrame,
    pub modifier: u64,
    pub color: StreamColor,
    pub rotation: u16,
}

pub struct PresentedRawFrame {
    pub pts: Timestamp,
    pub duration: Timestamp,
    pub width: u32,
    pub height: u32,
    pub pixfmt: PixelFormat,
    pub color: StreamColor,
    pub rotation: u16,
    pub memory: Memory,
}

pub enum PresentedFrame {
    Gpu(PresentedGpuFrame),
    Raw(PresentedRawFrame),
}

impl PresentedFrame {
    /// Pipeline-domain timestamp of this frame.
    pub fn pts(&self) -> Timestamp {
        match self {
            PresentedFrame::Gpu(gpu) => gpu.pts,
            PresentedFrame::Raw(raw) => raw.pts,
        }
    }

    pub fn display_size(&self) -> (u32, u32) {
        match self {
            PresentedFrame::Gpu(gpu) => (gpu.frame.disp_w, gpu.frame.disp_h),
            PresentedFrame::Raw(raw) => (raw.width, raw.height),
        }
    }

    pub fn color(&self) -> StreamColor {
        match self {
            PresentedFrame::Gpu(gpu) => gpu.color,
            PresentedFrame::Raw(raw) => raw.color,
        }
    }

    pub fn rotation(&self) -> u16 {
        match self {
            PresentedFrame::Gpu(gpu) => gpu.rotation,
            PresentedFrame::Raw(raw) => raw.rotation,
        }
    }
}

type WakeCallback = Arc<dyn Fn() + Send + Sync>;

struct SlotState {
    latest: Mutex<Option<PresentedFrame>>,
    seq: AtomicU64,
    flushes: AtomicU64,
    last_presented_pts: AtomicU64,
    wake: OnceLock<WakeCallback>,
}

#[derive(Clone)]
pub struct FrameSlot {
    state: Arc<SlotState>,
}

impl FrameSlot {
    // Cold constructor, once per video branch.
    #[allow(clippy::disallowed_methods)]
    pub fn new() -> Self {
        Self {
            state: Arc::new(SlotState {
                latest: Mutex::new(None),
                seq: AtomicU64::new(0),
                flushes: AtomicU64::new(0),
                last_presented_pts: AtomicU64::new(Timestamp::NONE.0),
                wake: OnceLock::new(),
            }),
        }
    }

    /// Registers a one-time wake callback invoked after each presented frame.
    /// Returns false if a callback was already installed.
    pub fn set_wake(&self, callback: WakeCallback) -> bool {
        self.state.wake.set(callback).is_ok()
    }

    pub fn seq(&self) -> u64 {
        self.state.seq.load(Ordering::Acquire)
    }

    pub fn flushes(&self) -> u64 {
        self.state.flushes.load(Ordering::Acquire)
    }

    /// Pipeline-domain timestamp of the last presented frame, preserved across `take()` until
    /// flush.
    pub fn last_presented_pts(&self) -> Timestamp {
        Timestamp(self.state.last_presented_pts.load(Ordering::Acquire))
    }

    /// Takes the latest presented frame, if any. Dropping the returned frame releases its
    /// DMA-BUF lease or pool slot immediately.
    pub fn take(&self) -> Option<PresentedFrame> {
        let mut guard = self.state.latest.lock().unwrap_or_else(|err| err.into_inner());
        guard.take()
    }

    /// Takes the latest frame along with its sequence number so a UI can inspect/upload without
    /// holding the mutex and optionally return it via [`put_back`](Self::put_back).
    pub fn take_with_seq(&self) -> Option<(u64, PresentedFrame)> {
        let mut guard = self.state.latest.lock().unwrap_or_else(|err| err.into_inner());
        let frame = guard.take()?;
        let seq = self.state.seq.load(Ordering::Acquire);
        Some((seq, frame))
    }

    /// Returns a previously taken frame to the slot for repaints if no newer frame has arrived.
    pub fn put_back(&self, seq: u64, frame: PresentedFrame) {
        let rejected = {
            let mut guard = self.state.latest.lock().unwrap_or_else(|err| err.into_inner());
            if guard.is_none() && self.state.seq.load(Ordering::Acquire) == seq {
                *guard = Some(frame);
                None
            } else {
                Some(frame)
            }
        };
        drop(rejected);
    }

    /// Inspects the latest frame in place. Prefer [`take_with_seq`](Self::take_with_seq) and
    /// [`put_back`](Self::put_back) for slow GPU uploads so the media thread is never blocked.
    pub fn with_latest<Res>(&self, inspect: impl FnOnce(Option<&PresentedFrame>) -> Res) -> Res {
        let guard = self.state.latest.lock().unwrap_or_else(|err| err.into_inner());
        inspect(guard.as_ref())
    }

    pub fn clear(&self) {
        let old = {
            let mut guard = self.state.latest.lock().unwrap_or_else(|err| err.into_inner());
            self.state.seq.fetch_add(1, Ordering::AcqRel);
            guard.take()
        };
        self.state.last_presented_pts.store(Timestamp::NONE.0, Ordering::Release);
        drop(old);
    }

    fn publish(&self, frame: PresentedFrame) {
        let pts = frame.pts();
        let old = {
            let mut guard = self.state.latest.lock().unwrap_or_else(|err| err.into_inner());
            self.state.seq.fetch_add(1, Ordering::AcqRel);
            guard.replace(frame)
        };
        // Drop previous frame (and its DMA-BUF fds/lease) outside the lock.
        drop(old);
        self.state.last_presented_pts.store(pts.0, Ordering::Release);
        if let Some(callback) = self.state.wake.get() {
            callback();
        }
    }
}

impl Default for FrameSlot {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy)]
struct LinkMeta {
    is_gpu: bool,
    modifier: u64,
    width: u32,
    height: u32,
    pixfmt: PixelFormat,
    color: StreamColor,
    rotation: u16,
}

impl Default for LinkMeta {
    fn default() -> Self {
        Self {
            is_gpu: false,
            modifier: DRM_FORMAT_MOD_INVALID,
            width: 0,
            height: 0,
            pixfmt: PixelFormat::I420,
            color: StreamColor::default(),
            rotation: 0,
        }
    }
}

/// The time the last picture has on the screen, which the end of the stream waits for.
#[derive(Clone, Copy, Debug)]
struct LastPicture {
    pts: Timestamp,
    /// From the picture before it, for one that does not state its duration.
    step: Timestamp,
    until: Timestamp,
}

impl LastPicture {
    const NONE: Self = Self { pts: Timestamp::NONE, step: Timestamp::ZERO, until: Timestamp::NONE };

    fn shown(&mut self, pts: Timestamp, duration: Timestamp) {
        if pts.is_none() {
            return;
        }
        if self.pts.is_some() && pts > self.pts {
            self.step = pts.saturating_sub(self.pts);
        }
        let lasts = if duration.is_some() { duration } else { self.step };
        (self.pts, self.until) = (pts, pts.saturating_add(lasts));
    }
}

/// A look at the clock while the end is held.
#[derive(Clone, Copy)]
struct Look {
    wall: Instant,
    clock: Timestamp,
    /// How long the clock stood in all.
    stood: Duration,
}

impl Look {
    /// The look after `before`, `runs` while the clock is not paused.
    fn after(before: Option<Look>, wall: Instant, clock: Timestamp, runs: bool) -> Look {
        let mut stood = Duration::ZERO;
        if let Some(before) = before {
            let moved = clock.saturating_sub(before.clock).nanos().unwrap_or(0);
            let still = (wall - before.wall).saturating_sub(Duration::from_nanos(moved));
            stood = before.stood + if runs { still } else { Duration::ZERO };
        }
        Look { wall, clock, stood }
    }
}

/// How often a held end looks at the clock, and how long that may stand without a pause before
/// the end is let go.
const HOLD_LOOK: Duration = Duration::from_millis(100);
const STOOD_MAX: Duration = Duration::from_millis(300);

pub struct FrameSink {
    slot: FrameSlot,
    gpu_channel: Option<Arc<GpuFrameChannel>>,
    gpu_formats: Vec<DmabufFormat>,
    frame_rx: Option<FrameRx>,
    meta: LinkMeta,
    fresh: bool,
    last: LastPicture,
    ending: bool,
    look: Option<Look>,
    last_gpu_token: u64,
}

impl FrameSink {
    pub const IN: SinkPad = SinkPad(0);

    // Cold constructor.
    #[allow(clippy::disallowed_methods)]
    pub fn raw() -> (Self, FrameSlot) {
        let slot = FrameSlot::new();
        let sink = Self {
            slot: slot.clone(),
            gpu_channel: None,
            gpu_formats: Vec::new(),
            frame_rx: None,
            meta: LinkMeta::default(),
            fresh: false,
            last: LastPicture::NONE,
            ending: false,
            look: None,
            last_gpu_token: 0,
        };
        (sink, slot)
    }

    pub fn dmabuf(channel: Arc<GpuFrameChannel>, formats: Vec<DmabufFormat>) -> (Self, FrameSlot) {
        let slot = FrameSlot::new();
        let sink = Self {
            slot: slot.clone(),
            gpu_channel: Some(channel),
            gpu_formats: formats,
            frame_rx: None,
            meta: LinkMeta::default(),
            fresh: false,
            last: LastPicture::NONE,
            ending: false,
            look: None,
            last_gpu_token: 0,
        };
        (sink, slot)
    }

    fn refresh_meta(&mut self, ctx: &Ctx) {
        if let Some(fixed) = ctx.negotiated_sink(Self::IN).cloned() {
            self.apply_format(ctx, &fixed);
        }
    }

    fn apply_format(&mut self, ctx: &Ctx, fixed: &profluens_core::format::FixedFormat) {
        let is_gpu = ctx.family_name(fixed.family) == Some(FAMILY_VIDEO_GPU);
        let modifier = link_modifier(ctx, Some(fixed)).unwrap_or(DRM_FORMAT_MOD_INVALID);

        let width =
            read_int(ctx, fixed, FIELD_WIDTH).and_then(|val| u32::try_from(val).ok()).unwrap_or(0);
        let height =
            read_int(ctx, fixed, FIELD_HEIGHT).and_then(|val| u32::try_from(val).ok()).unwrap_or(0);
        let pixfmt = read_id(ctx, fixed, FIELD_PIXFMT)
            .and_then(PixelFormat::from_caps_name)
            .unwrap_or(PixelFormat::I420);
        let rotation = read_int(ctx, fixed, FIELD_ROTATION)
            .and_then(|val| u16::try_from(val).ok())
            .unwrap_or(0);
        let color = StreamColor::read(ctx, fixed);

        self.meta = LinkMeta { is_gpu, modifier, width, height, pixfmt, color, rotation };
    }

    fn begin(&mut self) {
        (self.fresh, self.last, self.ending, self.look) = (true, LastPicture::NONE, false, None);
    }

    /// Holds the end until the last picture had its time.
    // The wall clock is read some 10 times a second, once the stream is over.
    #[allow(clippy::disallowed_methods)]
    fn hold_last(&mut self, ctx: &mut Ctx) {
        if self.last.until.is_none() || ctx.due(self.last.until) {
            return;
        }
        // no lateness is told while paused
        let runs = ctx.lateness(Timestamp::ZERO).is_some();
        let look = Look::after(self.look, Instant::now(), ctx.now(), runs);
        self.look = Some(look);
        if look.stood < STOOD_MAX {
            ctx.hold_end();
            ctx.wake_within(HOLD_LOOK);
        }
    }

    fn publish_buffer(&mut self, ctx: &Ctx, buf: Buffer) {
        if self.meta.is_gpu {
            self.present_gpu(ctx, buf.pts, buf.duration, buf.memory.data());
        } else {
            let raw = PresentedRawFrame {
                pts: buf.pts,
                duration: buf.duration,
                width: self.meta.width,
                height: self.meta.height,
                pixfmt: self.meta.pixfmt,
                color: self.meta.color,
                rotation: self.meta.rotation,
                memory: buf.memory,
            };
            self.slot.publish(PresentedFrame::Raw(raw));
        }
    }
}

impl Element for FrameSink {
    fn desc(&self) -> &'static ElementDesc {
        if self.gpu_channel.is_some() { &DESC_GPU } else { &DESC_RAW }
    }

    // Cold, once per preroll.
    #[allow(clippy::disallowed_methods)]
    fn preroll(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        if self.gpu_channel.is_none() {
            return Ok(());
        }
        with_gpu_offers(&self.gpu_formats, |gpu_offers| {
            let mut combined: Vec<OfferSpec<'_>> = Vec::with_capacity(gpu_offers.len() + 1);
            combined.extend_from_slice(gpu_offers);
            combined.push(RAW_ANY_OFFER[0]);
            ctx.offer_sink(Self::IN, &combined)
        })
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        self.begin();
        self.last_gpu_token = 0;
        self.refresh_meta(ctx);
        if let Some(channel) = &self.gpu_channel
            && self.frame_rx.is_none()
        {
            let rx = channel.take_rx().ok_or_else(|| {
                Error::element_failed(ctx.element(), FrameSinkError::NoGpuChannel)
            })?;
            self.frame_rx = Some(rx);
        }
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let mut newest_due: Option<Buffer> = None;
        while let Some(front) = inputs.front() {
            let is_preview = front.flags.contains(BufferFlags::PREVIEW);
            if !is_preview && ctx.before_presentation(front.pts, Timestamp::ZERO) {
                ctx.count_drop();
                if let Some(buf) = inputs.pop() {
                    self.discard_gpu_token(buf.memory.data());
                }
                continue;
            }
            let ready = if is_preview || front.pts.is_none() {
                true
            } else if self.fresh {
                self.fresh = false;
                true
            } else {
                ctx.due(front.pts)
            };
            if !ready {
                break;
            }
            let Some(buf) = inputs.pop() else {
                break;
            };
            if !is_preview {
                self.last.shown(buf.pts, buf.duration);
            }
            if let Some(superseded) = newest_due.replace(buf) {
                ctx.count_drop();
                self.discard_gpu_token(superseded.memory.data());
            }
        }
        if let Some(buf) = newest_due {
            self.publish_buffer(ctx, buf);
        }
        if self.ending {
            self.hold_last(ctx);
        }
        Ok(Flow::Ok)
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        match event {
            Event::FormatChange(fixed) => self.apply_format(ctx, fixed),
            Event::SkippedTo { .. } => {
                self.fresh = true;
            }
            // An item without pictures, the first one of the next item waits for its time.
            Event::Gap { .. } => self.fresh = false,
            Event::Eos => {
                self.ending = true;
                self.hold_last(ctx);
            }
            Event::FlushStart => {
                self.begin();
                let seek_gen = ctx.applied_seek_gen();
                if let Some(frame_rx) = self.frame_rx.as_mut() {
                    frame_rx.flush_before(seek_gen);
                }
                self.slot.clear();
                self.slot.state.flushes.fetch_add(1, Ordering::AcqRel);
            }
            _ => {}
        }
        Ok(())
    }

    fn stop(&mut self, _ctx: &mut Ctx) {
        self.fresh = false;
        self.last_gpu_token = 0;
        self.slot.clear();
        if let (Some(channel), Some(frame_rx)) = (&self.gpu_channel, self.frame_rx.take()) {
            channel.put_rx(frame_rx);
        }
    }
}

impl FrameSink {
    fn take_gpu_frame(&mut self, header: GpuFrameHeader) -> Option<GpuFrame> {
        let frame_rx = self.frame_rx.as_mut()?;
        let frame = if self.last_gpu_token > 0 && header.token <= self.last_gpu_token {
            frame_rx.take_after_reset(header.token, self.last_gpu_token)
        } else {
            frame_rx.take(header.token)
        };
        if frame.is_some() {
            self.last_gpu_token = header.token;
        }
        frame
    }

    fn discard_gpu_token(&mut self, data: &[u8]) {
        if !self.meta.is_gpu {
            return;
        }
        if let Some(header) = GpuFrameHeader::from_bytes(data) {
            drop(self.take_gpu_frame(header));
        }
    }

    fn present_gpu(&mut self, ctx: &Ctx, pts: Timestamp, duration: Timestamp, data: &[u8]) {
        let Some(header) = GpuFrameHeader::from_bytes(data) else {
            ctx.count_drop();
            return;
        };
        let Some(frame) = self.take_gpu_frame(header) else {
            ctx.count_drop();
            return;
        };
        self.slot.publish(PresentedFrame::Gpu(PresentedGpuFrame {
            pts,
            duration,
            frame,
            modifier: self.meta.modifier,
            color: self.meta.color,
            rotation: self.meta.rotation,
        }));
    }
}

fn read_int(ctx: &Ctx, fixed: &profluens_core::format::FixedFormat, name: &str) -> Option<i64> {
    let field_id = ctx.field_id(name)?;
    match fixed.get(field_id)? {
        Value::Int(val) => Some(val),
        _ => None,
    }
}

fn read_id<'ctx>(
    ctx: &'ctx Ctx,
    fixed: &profluens_core::format::FixedFormat,
    name: &str,
) -> Option<&'ctx str> {
    let field_id = ctx.field_id(name)?;
    match fixed.get(field_id)? {
        Value::Id(val_id) => ctx.value_name(val_id),
        _ => None,
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::expect_used, clippy::panic, clippy::unwrap_used)]
mod tests {
    use super::*;
    use profluens_core::batch::Batch;
    use profluens_core::format::ValueDesc;
    use profluens_core::harness::Harness;
    use profluens_video::gpuframe::{DRM_FORMAT_MOD_LINEAR, DRM_FORMAT_NV12, DmabufFds, Planes};

    fn fake_gpu_frame(token: u64, epoch: u64) -> (GpuFrame, Vec<u8>) {
        let frame = GpuFrame {
            token,
            fds: DmabufFds::default(),
            drm_format: DRM_FORMAT_NV12,
            coded_w: 1920,
            coded_h: 1080,
            disp_w: 1920,
            disp_h: 1080,
            crop_x: 0,
            crop_y: 0,
            planes: Planes::default(),
            epoch,
            lease: None,
        };
        let header = GpuFrameHeader {
            token,
            coded_w: 1920,
            coded_h: 1080,
            disp_w: 1920,
            disp_h: 1080,
            crop_x: 0,
            crop_y: 0,
        };
        (frame, header.to_bytes())
    }

    #[test]
    fn a_clock_that_stands_without_a_pause_lets_a_held_end_go() {
        let begun = Instant::now();
        // the wall and the clock in ms, and whether the clock runs
        let steps = [(0, 0, true), (100, 100, true), (400, 100, false), (500, 200, true)];
        let mut look = None;
        for (wall, clock, runs) in steps {
            let wall = begun + Duration::from_millis(wall);
            look = Some(Look::after(look, wall, Timestamp::from_millis(clock), runs));
        }
        assert_eq!(look.unwrap().stood, Duration::ZERO, "a pause does not count");
        let stands = begun + Duration::from_millis(800);
        let look = Look::after(look, stands, Timestamp::from_millis(200), true);
        assert!(look.stood >= STOOD_MAX);
    }

    #[test]
    fn raw_frame_sink_paces_publishes_and_clears_on_flush() {
        let (sink, slot) = FrameSink::raw();
        let wakes = Arc::new(AtomicU64::new(0));
        let wakes_clone = Arc::clone(&wakes);
        assert!(slot.set_wake(Arc::new(move || {
            wakes_clone.fetch_add(1, Ordering::Relaxed);
        })));

        let mut harness = Harness::new(sink);
        // First frame after start presents immediately (fresh preroll).
        let mut first_buf = harness.alloc(&[0x11; 32]);
        first_buf.pts = Timestamp::from_millis(10);
        harness.push(first_buf).unwrap();
        assert_eq!(slot.seq(), 1);
        assert_eq!(slot.last_presented_pts(), Timestamp::from_millis(10));
        let taken = slot.take().unwrap();
        assert_eq!(taken.pts(), Timestamp::from_millis(10));
        // last_presented_pts survives take().
        assert_eq!(slot.last_presented_pts(), Timestamp::from_millis(10));

        // Second frame waits until clock reaches 40ms.
        let mut frame_buf = harness.alloc(&[0x55; 32]);
        frame_buf.pts = Timestamp::from_millis(40);
        harness.push(frame_buf).unwrap();
        assert_eq!(slot.seq(), 1);

        harness.clock().advance(Timestamp::from_millis(40));
        harness.crank().unwrap();
        assert_eq!(slot.seq(), 2);
        assert_eq!(wakes.load(Ordering::Relaxed), 2);
        assert_eq!(slot.take().unwrap().pts(), Timestamp::from_millis(40));

        harness.push_event(Event::FlushStart).unwrap();
        assert_eq!(slot.flushes(), 1);
        assert_eq!(slot.last_presented_pts(), Timestamp::NONE);
        assert!(slot.take().is_none());
    }

    #[test]
    fn paused_seek_and_preview_present_immediately_and_none_pts_never_wedges() {
        let (sink, slot) = FrameSink::raw();
        let mut harness = Harness::new(sink);
        // Prime past initial fresh frame.
        let mut init = harness.alloc(&[0x01; 16]);
        init.pts = Timestamp::ZERO;
        harness.push(init).unwrap();
        assert_eq!(slot.seq(), 1);

        // Simulate paused seek (FlushStart sets fresh=true) with presentation point at 100ms.
        harness.seek(0, Timestamp::from_millis(100)).unwrap();

        // PREVIEW buffer before presentation point must still present without consuming fresh.
        // FlushStart inside seek() cleared the slot and bumped seq to 2 (SK-N4).
        let mut preview = harness.alloc(&[0x22; 16]);
        preview.pts = Timestamp::from_millis(50);
        preview.flags.insert(BufferFlags::PREVIEW);
        harness.push(preview).unwrap();
        assert_eq!(slot.seq(), 3);
        assert_eq!(slot.take().unwrap().pts(), Timestamp::from_millis(50));

        // Non-preview buffer before presentation point is dropped.
        let mut early = harness.alloc(&[0x33; 16]);
        early.pts = Timestamp::from_millis(80);
        harness.push(early).unwrap();
        assert_eq!(slot.seq(), 3);

        // Landing frame at 100ms presents immediately via fresh flag even though clock is at 0.
        let mut land = harness.alloc(&[0x44; 16]);
        land.pts = Timestamp::from_millis(100);
        harness.push(land).unwrap();
        assert_eq!(slot.seq(), 4);
        assert_eq!(slot.take().unwrap().pts(), Timestamp::from_millis(100));

        // NONE pts never wedges.
        let mut unstamped = harness.alloc(&[0x55; 16]);
        unstamped.pts = Timestamp::NONE;
        harness.push(unstamped).unwrap();
        assert_eq!(slot.seq(), 5);
    }

    #[test]
    fn multiple_due_frames_in_one_batch_collapse_to_newest() {
        let (sink, slot) = FrameSink::raw();
        let mut harness = Harness::new(sink);
        harness.clock().advance(Timestamp::from_millis(200));

        let mut batch = Batch::new(profluens_core::id::FormatId(0));
        for ms in [10u64, 50, 100] {
            let mut buf = harness.alloc(&[ms as u8; 16]);
            buf.pts = Timestamp::from_millis(ms);
            batch.push(buf);
        }
        harness.push_batch(batch).unwrap();
        assert_eq!(slot.seq(), 1);
        assert_eq!(slot.take().unwrap().pts(), Timestamp::from_millis(100));
    }

    #[test]
    fn gpu_path_handles_epoch_flush_token_regression_and_restart() {
        let channel = GpuFrameChannel::queued();
        let mut tx = channel.take_tx().unwrap();
        let formats =
            vec![DmabufFormat { fourcc: DRM_FORMAT_NV12, modifiers: vec![DRM_FORMAT_MOD_LINEAR] }];
        let (sink, slot) = FrameSink::dmabuf(Arc::clone(&channel), formats);
        let mut harness = Harness::new(sink);
        let fields = [
            (profluens_video::gpuframe::F_WIDTH, ValueDesc::Int(1920)),
            (profluens_video::gpuframe::F_HEIGHT, ValueDesc::Int(1080)),
            (
                profluens_video::gpuframe::F_LAYOUT,
                ValueDesc::Id(profluens_video::gpuframe::LAYOUT_NV12_DMABUF),
            ),
            (profluens_video::gpuframe::F_MODIFIER, ValueDesc::Int(DRM_FORMAT_MOD_LINEAR as i64)),
        ];
        harness.fix_sink_format(FrameSink::IN, FAMILY_VIDEO_GPU, &fields);

        let (frame1, hdr1) = fake_gpu_frame(10, 0);
        let slot1 = harness.alloc(&[]).memory;
        assert!(tx.push(frame1, slot1));
        let mut buf1 = harness.alloc(&hdr1);
        buf1.pts = Timestamp::ZERO;
        harness.push(buf1).unwrap();
        assert_eq!(slot.seq(), 1);
        let (seq, taken) = slot.take_with_seq().unwrap();
        assert_eq!(taken.display_size(), (1920, 1080));
        slot.put_back(seq, taken);
        assert!(slot.take().is_some());

        // Push stale epoch-0 frame and fresh epoch-1 frame before seek flush.
        let (stale_frame, _) = fake_gpu_frame(11, 0);
        let (fresh_frame, fresh_hdr) = fake_gpu_frame(12, 1);
        let slot2 = harness.alloc(&[]).memory;
        let slot3 = harness.alloc(&[]).memory;
        assert!(tx.push(stale_frame, slot2));
        assert!(tx.push(fresh_frame, slot3));
        harness.seek(0, Timestamp::from_millis(500)).unwrap();

        let mut buf2 = harness.alloc(&fresh_hdr);
        buf2.pts = Timestamp::from_millis(500);
        harness.push(buf2).unwrap();
        assert_eq!(slot.seq(), 3);
        let taken2 = slot.take().expect("fresh epoch-1 frame");
        assert_eq!(taken2.pts(), Timestamp::from_millis(500));
        match taken2 {
            PresentedFrame::Gpu(gpu) => assert_eq!(gpu.frame.token, 12),
            PresentedFrame::Raw(_) => panic!("expected gpu frame"),
        }

        // Simulate gapless decoder swap with stale token 99 followed by new decoder token 1.
        let (orphan_old, _) = fake_gpu_frame(99, 1);
        let (next_dec_frame, next_dec_hdr) = fake_gpu_frame(1, 1);
        let slot4 = harness.alloc(&[]).memory;
        let slot5 = harness.alloc(&[]).memory;
        assert!(tx.push(orphan_old, slot4));
        assert!(tx.push(next_dec_frame, slot5));
        harness.clock().advance(Timestamp::from_secs(1));
        let mut buf3 = harness.alloc(&next_dec_hdr);
        buf3.pts = Timestamp::from_millis(600);
        harness.push(buf3).unwrap();
        assert_eq!(slot.seq(), 4);
        let taken3 = slot.take().expect("post-swap token 1 frame");
        assert_eq!(taken3.pts(), Timestamp::from_millis(600));
        match taken3 {
            PresentedFrame::Gpu(gpu) => assert_eq!(gpu.frame.token, 1),
            PresentedFrame::Raw(_) => panic!("expected gpu frame"),
        }

        // BranchFlush flushes GPU frames, clears the slot, and increments flushes and seq (SK-S5).
        let (pre_bf_stale, _) = fake_gpu_frame(50, 1);
        let (post_bf_frame, post_bf_hdr) = fake_gpu_frame(51, 1);
        let slot_bf1 = harness.alloc(&[]).memory;
        let slot_bf2 = harness.alloc(&[]).memory;
        assert!(tx.push(pre_bf_stale, slot_bf1));
        assert!(tx.push(post_bf_frame, slot_bf2));
        let flushes_before = slot.flushes();
        let seq_before = slot.seq();
        harness.push_event(Event::FlushStart).unwrap();
        assert_eq!(slot.flushes(), flushes_before + 1);
        assert!(slot.seq() > seq_before);
        let mut buf_bf = harness.alloc(&post_bf_hdr);
        buf_bf.pts = Timestamp::from_millis(650);
        harness.push(buf_bf).unwrap();
        let taken_bf = slot.take().expect("post-branch-flush frame");
        assert_eq!(taken_bf.pts(), Timestamp::from_millis(650));
        match taken_bf {
            PresentedFrame::Gpu(gpu) => assert_eq!(gpu.frame.token, 51),
            PresentedFrame::Raw(_) => panic!("expected gpu frame"),
        }

        // Stop returns rx to channel and restart reclaims it cleanly.
        harness.stop();
        harness.start().unwrap();
        let (restarted_frame, restarted_hdr) = fake_gpu_frame(2, 1);
        let slot6 = harness.alloc(&[]).memory;
        assert!(tx.push(restarted_frame, slot6));
        let mut buf4 = harness.alloc(&restarted_hdr);
        buf4.pts = Timestamp::from_millis(700);
        harness.push(buf4).unwrap();
        let taken4 = slot.take().expect("restarted frame");
        match taken4 {
            PresentedFrame::Gpu(gpu) => assert_eq!(gpu.frame.token, 2),
            PresentedFrame::Raw(_) => panic!("expected gpu frame"),
        }
    }

    #[test]
    fn missing_gpu_rx_returns_explicit_error_on_start() {
        let channel = GpuFrameChannel::queued();
        let _stolen_rx = channel.take_rx().unwrap();
        let (sink, _slot) = FrameSink::dmabuf(channel, Vec::new());
        let mut harness = Harness::new(sink);
        assert!(harness.start().is_err());
    }

    #[test]
    fn format_change_refreshes_meta_and_clamps_negative_caps() {
        let (sink, slot) = FrameSink::raw();
        let mut harness = Harness::new(sink);
        let bad_fields = [
            (FIELD_WIDTH, ValueDesc::Int(-100)),
            (FIELD_HEIGHT, ValueDesc::Int(720)),
            (FIELD_ROTATION, ValueDesc::Int(-90)),
        ];
        harness.change_sink_format(FrameSink::IN, profluens_video::FAMILY, &bad_fields).unwrap();
        let mut buf = harness.alloc(&[0u8; 16]);
        buf.pts = Timestamp::ZERO;
        harness.push(buf).unwrap();
        let frame = slot.take().unwrap();
        assert_eq!(frame.display_size(), (0, 720));
        assert_eq!(frame.rotation(), 0);
    }

    #[test]
    fn clear_bumps_seq_so_stale_put_back_cannot_restore_flushed_frame() {
        let (sink, slot) = FrameSink::raw();
        let mut harness = Harness::new(sink);
        let mut buf = harness.alloc(&[7u8; 16]);
        buf.pts = Timestamp::from_millis(10);
        harness.push(buf).unwrap();

        let (seq, taken) = slot.take_with_seq().unwrap();
        // Flush clears the slot and bumps seq inside the lock (SK-N4).
        harness.push_event(Event::FlushStart).unwrap();
        assert!(slot.seq() > seq);

        slot.put_back(seq, taken);
        assert!(slot.take().is_none(), "stale pre-flush frame must not be restored");
    }

    #[test]
    fn gpu_take_after_reset_preserves_newer_frames_when_wanted_token_missing() {
        let channel = GpuFrameChannel::queued();
        let mut tx = channel.take_tx().unwrap();
        let mut rx = channel.take_rx().unwrap();
        let pool = profluens_core::memory::Pool::new(64);

        // Old producer left token 50, new producer pushed tokens 2 and 3 (token 1 missing).
        for tok in [50u64, 2, 3] {
            let (frame, _) = fake_gpu_frame(tok, 1);
            assert!(tx.push(frame, pool.acquire()));
        }
        assert!(rx.take_after_reset(1, 49).is_none());
        // Token 2 and 3 must still be preserved in the ring (SK-N8).
        assert_eq!(rx.take(2).map(|frame| frame.token), Some(2));
        assert_eq!(rx.take(3).map(|frame| frame.token), Some(3));

        // Even with no preceding old/lower token, newer tokens 2 and 3 stay preserved (B-7).
        for tok in [2u64, 3] {
            let (frame, _) = fake_gpu_frame(tok, 2);
            assert!(tx.push(frame, pool.acquire()));
        }
        assert!(rx.take_after_reset(1, 50).is_none());
        assert_eq!(rx.take(2).map(|frame| frame.token), Some(2));
        assert_eq!(rx.take(3).map(|frame| frame.token), Some(3));
    }
}
