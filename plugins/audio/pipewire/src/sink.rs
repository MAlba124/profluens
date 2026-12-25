//! `pipewiresink`, profluens Element writing stereo f32 PCM into `AudioOut`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use profluens_audio::format::{
    FAMILY, FIELD_CHANNELS, FIELD_RATE, FIELD_SAMPLE, negotiated_audio_format,
};
use profluens_audio::trim::{Trim, trim_frames};
use profluens_core::batch::Inputs;
use profluens_core::buffer::Buffer;
use profluens_core::clock::Clock;
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, PropDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::format::{Constraint, ConstraintDesc, FieldDesc, OfferDesc, Value, ValueDesc};
use profluens_core::id::SinkPad;
use profluens_core::time::Timestamp;

#[cfg(test)]
use crate::out::MockDeviceHandle;
use crate::out::{
    AudioClock, AudioOut, CHANNELS, DEFAULT_RATE, MAX_RATE, OpenPoll, OutConfig, OutError,
    OutShared, Renderer, StreamState,
};

const SAMPLE_BYTES: usize = 4;
const FRAME_BYTES: usize = CHANNELS * SAMPLE_BYTES;
const NS_PER_SEC: u128 = 1_000_000_000;
const GAP_TOLERANCE_NS: u64 = 10_000_000;
/// The longest pause played as silence, a jump past it is taken for broken timestamps.
const MAX_GAP_FILL_NS: u64 = 600_000_000_000;
const MAX_OVERLAP_SKIP_NS: u64 = 2_000_000_000;
/// A parting of the stamps this wide is one at once, a smaller one has to last some buffers.
const SURE_PARTING_NS: u64 = 50_000_000;
const PARTED_BUFFERS: i64 = 8;
/// Added to running time to cut in, a span at a slow rate can reach under zero.
const CUT_LIFT: Timestamp = Timestamp::from_secs(3_600);
const MIN_WAKE_MS: u64 = 1;
// Errors and a pause set outside wait this long at most, a ring under 200 ms is asked sooner.
const MAX_WAKE_MS: u64 = 50;
const DEFAULT_EOS_DRAIN_CAP_MS: u64 = 2_000;
const EOS_QUANTUM_MARGIN_FRAMES: usize = 1024;
const PAUSED_WATCHDOG_TIMEOUT: Duration = Duration::from_secs(1);
const DEFAULT_MAX_RECONNECTS: u32 = 3;
const DEFAULT_RECONNECT_BACKOFF: Duration = Duration::from_millis(100);
const MAX_RECONNECT_BACKOFF: Duration = Duration::from_secs(2);

static FIELDS: [FieldDesc; 3] = [
    FieldDesc {
        field: FIELD_RATE,
        allowed: ConstraintDesc::Range {
            min: ValueDesc::Int(1),
            max: ValueDesc::Int(MAX_RATE as i64),
            step: ValueDesc::Int(1),
        },
        preferred: Some(ValueDesc::Int(DEFAULT_RATE as i64)),
    },
    FieldDesc {
        field: FIELD_CHANNELS,
        allowed: ConstraintDesc::Eq(ValueDesc::Int(CHANNELS as i64)),
        preferred: None,
    },
    FieldDesc {
        field: FIELD_SAMPLE,
        allowed: ConstraintDesc::Eq(ValueDesc::Id("f32")),
        preferred: None,
    },
];

static FIXED_RATE_FIELDS: [FieldDesc; 3] = [
    FieldDesc {
        field: FIELD_RATE,
        allowed: ConstraintDesc::Eq(ValueDesc::Int(DEFAULT_RATE as i64)),
        preferred: None,
    },
    FieldDesc {
        field: FIELD_CHANNELS,
        allowed: ConstraintDesc::Eq(ValueDesc::Int(CHANNELS as i64)),
        preferred: None,
    },
    FieldDesc {
        field: FIELD_SAMPLE,
        allowed: ConstraintDesc::Eq(ValueDesc::Id("f32")),
        preferred: None,
    },
];

static OFFERS: [OfferDesc; 1] = [OfferDesc { family: FAMILY, fields: &FIELDS }];

static FIXED_RATE_OFFERS: [OfferDesc; 1] =
    [OfferDesc { family: FAMILY, fields: &FIXED_RATE_FIELDS }];

static SINKS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &OFFERS }];

static FIXED_RATE_SINKS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &FIXED_RATE_OFFERS }];

static PROPS: [PropDesc; 2] = [
    PropDesc { name: "volume", allowed: Constraint::Any, live: true },
    PropDesc { name: "mute", allowed: Constraint::Any, live: true },
];

#[allow(clippy::disallowed_methods)]
pub static DESC: ElementDesc = ElementDesc {
    name: "pipewiresink",
    sinks: &SINKS,
    srcs: &[],
    props: &PROPS,
    sched: SchedHint::Active,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: Some(|| Box::new(PipeWireSink::new("profluens", OutConfig::default()))),
    io: false,
    couplings: &[],
};

#[allow(clippy::disallowed_methods)]
pub static DESC_FIXED_RATE: ElementDesc = ElementDesc {
    name: "pipewiresink",
    sinks: &FIXED_RATE_SINKS,
    srcs: &[],
    props: &PROPS,
    sched: SchedHint::Active,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: Some(|| {
        Box::new(PipeWireSink::new(
            "profluens",
            OutConfig { follow_rate: false, ..OutConfig::default() },
        ))
    }),
    io: false,
    couplings: &[],
};

/// Where the frames handed on stand in running time.
#[derive(Clone, Copy)]
struct Count {
    from: Timestamp,
    frames: u64,
    rate: u32,
}

impl Count {
    fn at(self) -> Timestamp {
        let ns = u128::from(self.frames) * NS_PER_SEC / u128::from(self.rate.max(1));
        self.from.saturating_add(Timestamp::from_nanos(ns as u64))
    }
}

/// The last buffers whose stamps left the count to one side.
#[derive(Clone, Copy, Default)]
struct Parting {
    sum_ns: i64,
    buffers: i64,
}

impl Parting {
    /// By how much the count has to move, zero while the stamps agree with it or may only jitter.
    fn settle(&mut self, apart_ns: i64) -> i64 {
        let width = apart_ns.unsigned_abs();
        if width <= GAP_TOLERANCE_NS {
            *self = Self::default();
            return 0;
        }
        if width > SURE_PARTING_NS {
            *self = Self::default();
            return apart_ns;
        }
        if self.sum_ns.signum() != apart_ns.signum() {
            *self = Self::default();
        }
        self.sum_ns += apart_ns;
        self.buffers += 1;
        if self.buffers < PARTED_BUFFERS {
            return 0;
        }
        std::mem::take(self).sum_ns / PARTED_BUFFERS
    }
}

pub struct PipeWireSink {
    out: AudioOut,
    opened_rate: Option<u32>,
    pending_rate_change: Option<u32>,
    rate_drain_remaining: Duration,
    rate_drain_poll: Option<Instant>,
    rate_drain_deadline: Option<Instant>,
    pending_offset: usize,
    front_prepared: bool,
    front_cursor: Option<Timestamp>,
    provides_clock: bool,
    from_start: bool,
    count: Option<Count>,
    parting: Parting,
    /// The frames of pending silence that lead up to the front by its stamp.
    front_gap: usize,
    ring_tail: Option<Timestamp>,
    offset_ns: i64,
    offset_applied: bool,
    in_ring_skip_active: bool,
    pending_silence_frames: usize,
    pending_skip_frames: usize,
    paused: bool,
    draining: bool,
    drain_remaining: Duration,
    last_drain_poll: Option<Instant>,
    ring_drain_deadline: Option<Instant>,
    stalled_paused_since: Option<Instant>,
    reconnect_attempts: u32,
    max_reconnects: u32,
    reconnect_base_backoff: Duration,
    reconnect_at: Option<Instant>,
    #[cfg(test)]
    before_in_ring_skip: Option<Box<dyn FnMut() + Send>>,
}

impl PipeWireSink {
    pub const IN: SinkPad = SinkPad(0);

    pub fn new(stream_name: &str, config: OutConfig) -> Self {
        Self::from_out(AudioOut::device(stream_name, config))
    }

    pub fn capture(config: OutConfig) -> (Self, Renderer) {
        let (out, renderer) = AudioOut::capture(config);
        (Self::from_out(out), renderer)
    }

    #[cfg(test)]
    pub(crate) fn mock_device(config: OutConfig) -> (Self, MockDeviceHandle) {
        let (out, handle) = AudioOut::mock_device(config);
        (Self::from_out(out), handle)
    }

    #[cfg(test)]
    pub(crate) fn set_reconnect_policy(&mut self, max_attempts: u32, base_backoff: Duration) {
        self.max_reconnects = max_attempts;
        self.reconnect_base_backoff = base_backoff;
    }

    #[cfg(test)]
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn set_before_in_ring_skip(&mut self, hook: impl FnMut() + Send + 'static) {
        self.before_in_ring_skip = Some(Box::new(hook));
    }

    #[cfg(all(test, target_os = "linux", feature = "pipewire"))]
    pub(crate) fn test_opening_device(
        config: OutConfig,
    ) -> (
        Self,
        pipewire::channel::Receiver<crate::pw::PwCmd>,
        std::sync::mpsc::SyncSender<Result<(), OutError>>,
    ) {
        let (out, cmd_rx, ready_tx) = AudioOut::test_opening_device(config);
        (Self::from_out(out), cmd_rx, ready_tx)
    }

    fn from_out(out: AudioOut) -> Self {
        Self {
            out,
            opened_rate: None,
            pending_rate_change: None,
            rate_drain_remaining: Duration::ZERO,
            rate_drain_poll: None,
            rate_drain_deadline: None,
            pending_offset: 0,
            front_prepared: false,
            front_cursor: None,
            provides_clock: true,
            from_start: false,
            count: None,
            parting: Parting::default(),
            front_gap: 0,
            ring_tail: None,
            offset_ns: 0,
            offset_applied: false,
            in_ring_skip_active: false,
            pending_silence_frames: 0,
            pending_skip_frames: 0,
            paused: false,
            draining: false,
            drain_remaining: Duration::ZERO,
            last_drain_poll: None,
            ring_drain_deadline: None,
            stalled_paused_since: None,
            reconnect_attempts: 0,
            max_reconnects: DEFAULT_MAX_RECONNECTS,
            reconnect_base_backoff: DEFAULT_RECONNECT_BACKOFF,
            reconnect_at: None,
            #[cfg(test)]
            before_in_ring_skip: None,
        }
    }

    /// Leads a first sound that is stamped late with silence from running time 0 on, as a file
    /// has it. Without it the first sound of a run plays at once, as a live source has it.
    pub fn lead_from_start(mut self) -> Self {
        self.from_start = true;
        self
    }

    pub fn shared(&self) -> &Arc<OutShared> {
        self.out.shared()
    }

    pub fn audio_clock(&self) -> Arc<AudioClock> {
        self.out.clock()
    }

    fn current_rate(&self, ctx: &Ctx) -> u32 {
        negotiated_audio_format(ctx, Self::IN)
            .map(|fmt| fmt.sample_rate)
            .or(self.opened_rate)
            .unwrap_or(DEFAULT_RATE)
    }

    fn negotiated_rate(&self, ctx: &Ctx) -> u32 {
        negotiated_audio_format(ctx, Self::IN).map(|fmt| fmt.sample_rate).unwrap_or(DEFAULT_RATE)
    }

    #[allow(clippy::disallowed_methods)]
    fn begin_rate_change(&mut self, target_rate: u32) {
        if self.pending_rate_change == Some(target_rate) {
            return;
        }
        self.pending_rate_change = Some(target_rate);
        self.rate_drain_remaining = self.eos_drain_limit();
        self.rate_drain_poll = (!self.is_paused()).then(Instant::now);
        self.rate_drain_deadline = None;
    }

    #[allow(clippy::disallowed_methods)]
    fn poll_rate_change(&mut self, ctx: &mut Ctx, target_rate: u32) -> Result<bool, Error> {
        if self.is_paused() {
            self.rate_drain_poll = None;
            self.rate_drain_deadline = None;
            ctx.await_outside();
            return Ok(false);
        }
        let now = Instant::now();
        if let Some(prev) = self.rate_drain_poll.replace(now) {
            self.rate_drain_remaining =
                self.rate_drain_remaining.saturating_sub(now.saturating_duration_since(prev));
        }
        let timed_out = self.rate_drain_remaining.is_zero();
        let ring_empty = self.out.ring().is_empty();
        // Latch deadline when the ring empties so decaying delay_ns does not end the drain early
        // (R4-3).
        let delay_elapsed = if ring_empty {
            let rate = self.opened_rate.unwrap_or(DEFAULT_RATE);
            let deadline = *self.rate_drain_deadline.get_or_insert_with(|| {
                let delay_ns = self.out.shared().delay_ns();
                let margin_ns =
                    if delay_ns > 0 { frames_to_ns(EOS_QUANTUM_MARGIN_FRAMES, rate) } else { 0 };
                now + Duration::from_nanos(delay_ns.saturating_add(margin_ns))
            });
            now >= deadline
        } else {
            self.rate_drain_deadline = None;
            false
        };

        if !((ring_empty && delay_elapsed) || timed_out) {
            ctx.wake_within(Duration::from_millis(5));
            return Ok(false);
        }
        self.pending_rate_change = None;
        self.rate_drain_remaining = Duration::ZERO;
        self.rate_drain_poll = None;
        self.rate_drain_deadline = None;

        match self
            .out
            .begin_open(target_rate)
            .map_err(|err| Error::element_failed(ctx.element(), err))?
        {
            OpenPoll::Ready => {
                self.opened_rate = Some(target_rate);
                Ok(true)
            }
            OpenPoll::Pending => {
                ctx.wake_within(Duration::from_millis(5));
                Ok(false)
            }
        }
    }

    #[allow(clippy::disallowed_methods)]
    fn ensure_ready(&mut self, ctx: &mut Ctx) -> Result<Option<u32>, Error> {
        let target_rate = self.negotiated_rate(ctx);
        if self.out.is_opening() {
            return match self
                .out
                .poll_open()
                .map_err(|err| Error::element_failed(ctx.element(), err))?
            {
                OpenPoll::Ready => {
                    self.opened_rate = Some(self.out.shared().rate());
                    Ok(self.opened_rate)
                }
                OpenPoll::Pending => {
                    ctx.wake_within(Duration::from_millis(5));
                    Ok(None)
                }
            };
        }

        if let Some(pending_rate) = self.pending_rate_change {
            if self.poll_rate_change(ctx, pending_rate)? {
                return Ok(self.opened_rate);
            }
            return Ok(None);
        }

        match self.opened_rate {
            Some(rate) if rate == target_rate => Ok(Some(rate)),
            Some(_) => {
                // Drain old-rate ring and PipeWire queue before reopening at the new rate (R2-6).
                self.begin_rate_change(target_rate);
                if self.poll_rate_change(ctx, target_rate)? {
                    Ok(self.opened_rate)
                } else {
                    Ok(None)
                }
            }
            None => match self
                .out
                .begin_open(target_rate)
                .map_err(|err| Error::element_failed(ctx.element(), err))?
            {
                OpenPoll::Ready => {
                    self.opened_rate = Some(target_rate);
                    Ok(Some(target_rate))
                }
                OpenPoll::Pending => {
                    ctx.wake_within(Duration::from_millis(5));
                    Ok(None)
                }
            },
        }
    }

    fn check_stream_health(&self, ctx: &Ctx) -> Result<(), Error> {
        let state = self.out.shared().stream_state();
        if state == StreamState::Failed
            || (state == StreamState::Disconnected && self.out.is_pipewire_active())
        {
            let detail = self
                .out
                .shared()
                .stream_error()
                .unwrap_or_else(|| String::from("pipewire stream disconnected"));
            return Err(Error::element_failed(ctx.element(), OutError::StreamError(detail)));
        }
        Ok(())
    }

    fn is_paused(&self) -> bool {
        self.paused || self.out.shared().paused()
    }

    fn wake_for_ring(&self, ctx: &mut Ctx, rate: u32) {
        if self.is_paused() {
            ctx.await_outside();
            return;
        }
        let filled_frames = self.out.ring().len() / CHANNELS;
        let quarter_ms = (u128::from(filled_frames as u64) * 250 / u128::from(rate.max(1))) as u64;
        let wait_ms = quarter_ms.clamp(MIN_WAKE_MS, MAX_WAKE_MS);
        ctx.wake_within(Duration::from_millis(wait_ms));
    }

    fn drain_pending_silence(&mut self, ctx: &mut Ctx, rate: u32) -> bool {
        while self.pending_silence_frames > 0 {
            let want_samples = self.pending_silence_frames.saturating_mul(CHANNELS);
            let pushed = self.out.producer().push_silence(want_samples);
            if pushed == 0 {
                self.wake_for_ring(ctx, rate);
                return false;
            }
            let pushed_frames = pushed / CHANNELS;
            self.pending_silence_frames = self.pending_silence_frames.saturating_sub(pushed_frames);
            // Advance ring_tail across pushed silence so an immediate SkippedTo computes the
            // right suffix instead of over-dropping (B5-N4).
            self.ring_tail = self.ring_tail.map(|tail| {
                tail.saturating_add(Timestamp::from_nanos(frames_to_ns(pushed_frames, rate)))
            });
        }
        true
    }

    fn clear_drain_and_free_run(&mut self) {
        self.draining = false;
        self.drain_remaining = Duration::ZERO;
        self.last_drain_poll = None;
        self.ring_drain_deadline = None;
        self.stalled_paused_since = None;
        self.out.shared().clear_eos_free_run();
    }

    fn reset_stream_tracking(&mut self, reset_offset_applied: bool) {
        self.pending_offset = 0;
        self.front_prepared = false;
        self.front_cursor = None;
        self.count = None;
        self.parting = Parting::default();
        self.front_gap = 0;
        self.ring_tail = None;
        self.in_ring_skip_active = false;
        if reset_offset_applied {
            self.offset_applied = false;
        }
        self.pending_silence_frames = 0;
        self.pending_skip_frames = 0;
        self.clear_drain_and_free_run();
    }

    #[allow(clippy::disallowed_methods)]
    fn schedule_reconnect_or_fail(&mut self, ctx: &mut Ctx, err: Error) -> Result<bool, Error> {
        if !self.out.can_reconnect()
            || self.opened_rate.is_none()
            || self.reconnect_attempts >= self.max_reconnects
        {
            return Err(err);
        }
        let shift = self.reconnect_attempts.min(4);
        self.reconnect_attempts += 1;
        let delay =
            self.reconnect_base_backoff.saturating_mul(1u32 << shift).min(MAX_RECONNECT_BACKOFF);
        self.reconnect_at = Some(Instant::now() + delay);
        self.stalled_paused_since = None;
        ctx.wake_within(delay.min(Duration::from_millis(50)));
        Ok(true)
    }

    #[allow(clippy::disallowed_methods)]
    fn poll_reconnect(&mut self, ctx: &mut Ctx) -> Result<bool, Error> {
        let Some(due) = self.reconnect_at else {
            return Ok(false);
        };
        let now = Instant::now();
        if now < due {
            let wait = due.saturating_duration_since(now).min(Duration::from_millis(50));
            ctx.wake_within(wait);
            return Ok(true);
        }
        self.reconnect_at = None;
        let target_rate = self.negotiated_rate(ctx);
        match self.out.begin_reconnect(target_rate) {
            Ok(OpenPoll::Ready) => {
                self.opened_rate = Some(target_rate);
                Ok(false)
            }
            Ok(OpenPoll::Pending) => {
                ctx.wake_within(Duration::from_millis(5));
                Ok(true)
            }
            Err(err) => {
                let wrapped = Error::element_failed(ctx.element(), err);
                self.schedule_reconnect_or_fail(ctx, wrapped)
            }
        }
    }

    fn apply_offset_delta(&mut self, delta_ns: i64, rate: u32) {
        if delta_ns > 0 {
            let add_frames = ns_to_frames(delta_ns.unsigned_abs(), rate);
            if self.pending_skip_frames >= add_frames {
                self.pending_skip_frames -= add_frames;
            } else {
                let net = add_frames - self.pending_skip_frames;
                self.pending_skip_frames = 0;
                self.pending_silence_frames = self.pending_silence_frames.saturating_add(net);
            }
        } else if delta_ns < 0 {
            let sub_frames = ns_to_frames(delta_ns.unsigned_abs(), rate);
            if self.pending_silence_frames >= sub_frames {
                self.pending_silence_frames -= sub_frames;
            } else {
                let net = sub_frames - self.pending_silence_frames;
                self.pending_silence_frames = 0;
                self.pending_skip_frames = self.pending_skip_frames.saturating_add(net);
            }
        }
    }

    #[allow(clippy::disallowed_methods)]
    fn eos_drain_limit(&self) -> Duration {
        let ring_ms = (self.out.config().ring_secs.max(0.05) * 1000.0) as u64;
        let delay_ms = self.out.shared().delay_ns() / 1_000_000;
        Duration::from_millis((ring_ms + delay_ms + 500).min(DEFAULT_EOS_DRAIN_CAP_MS))
    }

    #[allow(clippy::disallowed_methods)]
    fn poll_drain(&mut self, ctx: &mut Ctx) {
        // Pause freezes the EOS drain timer without waking in a tight loop (PW-N5).
        if self.is_paused() {
            self.last_drain_poll = None;
            self.ring_drain_deadline = None;
            ctx.hold_end();
            ctx.await_outside();
            return;
        }
        let now = Instant::now();
        if let Some(prev) = self.last_drain_poll.replace(now) {
            self.drain_remaining =
                self.drain_remaining.saturating_sub(now.saturating_duration_since(prev));
        }
        let timed_out = self.drain_remaining.is_zero();
        let ring_empty = self.out.ring().is_empty();
        // Latch deadline when the ring empties so decaying delay_ns does not cut off EOS audio
        // (R4-3).
        let delay_elapsed = if ring_empty {
            let rate = self.current_rate(ctx);
            let deadline = *self.ring_drain_deadline.get_or_insert_with(|| {
                let delay_ns = self.out.shared().delay_ns();
                // Add one quantum safety margin on live streams so the final buffer finishes
                // (PW-N6).
                let margin_ns =
                    if delay_ns > 0 { frames_to_ns(EOS_QUANTUM_MARGIN_FRAMES, rate) } else { 0 };
                now + Duration::from_nanos(delay_ns.saturating_add(margin_ns))
            });
            now >= deadline
        } else {
            self.ring_drain_deadline = None;
            false
        };

        if (ring_empty && delay_elapsed) || timed_out {
            self.draining = false;
            self.drain_remaining = Duration::ZERO;
            self.last_drain_poll = None;
            self.ring_drain_deadline = None;
            let anchor = self.out.clock().now();
            self.out.shared().enter_eos_free_run(anchor);
        } else {
            ctx.hold_end();
            ctx.wake_within(Duration::from_millis(5));
        }
    }

    fn apply_prop(&self, name: &str, value: Value) {
        match name {
            "volume" => {
                let vol = match value {
                    Value::Rat(num, den) if den != 0 => num as f32 / den as f32,
                    Value::Int(milli) => milli as f32 / 1000.0,
                    _ => return,
                };
                self.out.shared().set_volume(vol);
            }
            "mute" => {
                if let Value::Int(flag) = value {
                    self.out.shared().set_muted(flag != 0);
                }
            }
            _ => {}
        }
    }

    fn prepare_front(&mut self, ctx: &Ctx, pts: Timestamp, total_frames: usize, rate: u32) -> bool {
        // Only shift presentation_point back to source media time for buffers continuing after an
        // in-ring skip so negative-offset short post-seek buffers are not over-trimmed (B4-N1,
        // R5-1).
        let pres_point = ctx.presentation_point();
        let shift_for_in_ring =
            self.in_ring_skip_active && self.offset_applied && self.offset_ns != 0;
        let trim_target = pres_point.map(|point| {
            if shift_for_in_ring {
                let heard = ctx.running_time(point);
                ctx.stream_time(apply_signed_offset(heard, self.offset_ns.saturating_neg()))
            } else {
                point
            }
        });
        let trim = trim_running(ctx, pts, total_frames, rate, trim_target);
        if trim.skip >= total_frames {
            return false;
        }
        let kept_frames = total_frames - trim.skip;
        let mut start_frame = trim.skip;

        if !self.offset_applied {
            self.apply_offset_delta(self.offset_ns, rate);
            self.offset_applied = true;
        }
        if trim.pts.is_some() {
            // Behind a seek the sound is due at the presentation point, which may lie in a pause.
            let begins = pres_point
                .map(|point| ctx.running_time(point))
                .or(self.from_start.then_some(Timestamp::ZERO));
            self.follow(trim.pts, begins, kept_frames, rate);
        }

        if self.pending_skip_frames > 0 {
            let drop_now = self.pending_skip_frames.min(kept_frames);
            self.pending_skip_frames -= drop_now;
            start_frame += drop_now;
        }

        if start_frame >= total_frames {
            return false;
        }
        self.front_cursor = trim.pts.is_some().then(|| {
            let skipped_after_trim = start_frame.saturating_sub(trim.skip);
            trim.pts.saturating_add(Timestamp::from_nanos(frames_to_ns(skipped_after_trim, rate)))
        });
        if let Some(cursor) = self.front_cursor {
            self.ring_tail = Some(self.heard_at(cursor, rate));
        }
        self.pending_offset = start_frame * FRAME_BYTES;
        self.front_prepared = true;
        true
    }

    /// Counts `frames` stamped `at` in running time on, and fills or cuts what the stamps have
    /// left the count by. The first ones of a run are due where it `begins`.
    fn follow(&mut self, at: Timestamp, begins: Option<Timestamp>, frames: usize, rate: u32) {
        let counted = self.count.map(Count::at);
        let due = counted.or(begins).unwrap_or(at);
        let apart = (i128::from(at.0) - i128::from(due.0))
            .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
        let by = match counted {
            Some(_) => self.parting.settle(apart),
            None if apart.unsigned_abs() > GAP_TOLERANCE_NS => apart,
            None => 0,
        };
        if by == 0
            && let Some(count) = self.count.as_mut().filter(|count| count.rate == rate)
        {
            count.frames += frames as u64;
            return;
        }
        let wide = ns_to_frames(by.unsigned_abs(), rate);
        let moved = Timestamp::from_nanos(frames_to_ns(wide, rate));
        // Past the caps the stamps start over (D-N9, NF12).
        let from = if by > MAX_GAP_FILL_NS as i64 || by < -(MAX_OVERLAP_SKIP_NS as i64) {
            at
        } else if by > 0 {
            self.pending_silence_frames = self.pending_silence_frames.saturating_add(wide);
            self.front_gap = wide;
            due.saturating_add(moved)
        } else {
            self.pending_skip_frames = self.pending_skip_frames.saturating_add(wide);
            due.saturating_sub(moved)
        };
        self.count = Some(Count { from, frames: frames as u64, rate });
    }

    /// Takes back what is left of the silence ahead of the front of `frames` where one of the
    /// buffers behind it is stamped well before it. The front's stamp was the wrong one.
    fn doubt_front(&mut self, ctx: &Ctx, rows: &[Buffer], frames: usize) {
        let left = self.front_gap.min(self.pending_silence_frames);
        if left == 0 {
            return;
        }
        let stamps = rows.iter().map(|row| row.pts).enumerate().filter(|(_, pts)| pts.is_some());
        let Some((ahead, next)) = stamps.min_by_key(|&(_, pts)| pts) else { return };
        let front = rows[0].pts;
        if ahead == 0 || front.is_none() {
            return;
        }
        let rate = self.current_rate(ctx);
        let back = ctx.running_time(front).saturating_sub(ctx.running_time(next));
        if back.0 <= SURE_PARTING_NS {
            return;
        }
        let taken = left.min(ns_to_frames(back.0, rate).saturating_add(ahead * frames));
        self.pending_silence_frames -= taken;
        self.front_gap = 0;
        let early = Timestamp::from_nanos(frames_to_ns(taken, rate));
        if let Some(count) = &mut self.count {
            count.from = count.from.saturating_sub(early);
        }
        self.front_cursor = self.front_cursor.map(|cursor| cursor.saturating_sub(early));
    }

    /// When the next frame into the ring is heard, `cursor` is the running time of the front's.
    fn heard_at(&self, cursor: Timestamp, rate: u32) -> Timestamp {
        let late = frames_to_ns(self.pending_skip_frames, rate);
        let ahead = frames_to_ns(self.pending_silence_frames, rate);
        apply_signed_offset(cursor, self.offset_ns)
            .saturating_add(Timestamp::from_nanos(late))
            .saturating_sub(Timestamp::from_nanos(ahead))
    }

    #[allow(clippy::disallowed_methods)]
    fn check_paused_watchdog(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        if self.is_paused()
            || !self.out.is_pipewire_active()
            || self.out.shared().stream_state() != StreamState::Paused
        {
            self.stalled_paused_since = None;
            return Ok(());
        }
        let since = *self.stalled_paused_since.get_or_insert_with(Instant::now);
        if since.elapsed() >= PAUSED_WATCHDOG_TIMEOUT {
            let msg = String::from("pipewire stream stayed paused while unpaused");
            self.out.shared().set_stream_error(Some(msg.clone()));
            self.out.shared().set_stream_state(StreamState::Failed);
            return Err(Error::element_failed(ctx.element(), OutError::StreamError(msg)));
        }
        ctx.wake_within(Duration::from_millis(50));
        Ok(())
    }
}

/// Cuts `frames` stamped `pts` in stream time to `point`, the stamp that is left in running time.
fn trim_running(
    ctx: &Ctx,
    pts: Timestamp,
    frames: usize,
    rate: u32,
    point: Option<Timestamp>,
) -> Trim {
    let Some(point) = point.filter(|point| pts < *point) else {
        return trim_frames(ctx.running_time(pts), frames, rate, None);
    };
    let at = ctx.running_time(point);
    // As long as the same span behind the point, where the rate that is played now holds.
    let mirrored = ctx.running_time(point.saturating_add(point.saturating_sub(pts)));
    let lifted = at.saturating_add(CUT_LIFT);
    let start = lifted.saturating_sub(mirrored.saturating_sub(at));
    let trim = trim_frames(start, frames, rate, Some(lifted));
    Trim { pts: trim.pts.saturating_sub(CUT_LIFT), ..trim }
}

fn apply_signed_offset(pts: Timestamp, offset_ns: i64) -> Timestamp {
    if offset_ns >= 0 {
        pts.saturating_add(Timestamp::from_nanos(offset_ns as u64))
    } else {
        pts.saturating_sub(Timestamp::from_nanos(offset_ns.unsigned_abs()))
    }
}

fn ns_to_frames(ns: u64, rate: u32) -> usize {
    ((u128::from(ns) * u128::from(rate.max(1)) + NS_PER_SEC / 2) / NS_PER_SEC) as usize
}

fn frames_to_ns(frames: usize, rate: u32) -> u64 {
    u64::try_from(u128::from(frames as u64) * NS_PER_SEC / u128::from(rate.max(1)))
        .unwrap_or(u64::MAX)
}

impl Element for PipeWireSink {
    fn desc(&self) -> &'static ElementDesc {
        if self.out.config().follow_rate { &DESC } else { &DESC_FIXED_RATE }
    }

    fn provide_clock(&mut self) -> Option<Arc<dyn profluens_core::clock::Clock>> {
        self.provides_clock.then(|| self.out.clock() as Arc<dyn profluens_core::clock::Clock>)
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        if let Some(val) = ctx.prop("volume") {
            self.apply_prop("volume", val);
        }
        if let Some(val) = ctx.prop("mute") {
            self.apply_prop("mute", val);
        }
        self.offset_ns = 0;
        self.paused = false;
        self.pending_rate_change = None;
        self.rate_drain_remaining = Duration::ZERO;
        self.rate_drain_poll = None;
        self.rate_drain_deadline = None;
        self.reconnect_attempts = 0;
        self.reconnect_at = None;
        self.reset_stream_tracking(true);
        let _ = self.ensure_ready(ctx)?;
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        if self.poll_reconnect(ctx)? {
            return Ok(Flow::Ok);
        }
        if let Err(err) = self.check_stream_health(ctx) {
            self.schedule_reconnect_or_fail(ctx, err)?;
            return Ok(Flow::Ok);
        }
        let rate = match self.ensure_ready(ctx) {
            Ok(Some(rate)) => rate,
            Ok(None) => return Ok(Flow::Ok),
            Err(err) => {
                // Retry reconnect open timeouts while an opened stream is recovering (D4-N3).
                self.schedule_reconnect_or_fail(ctx, err)?;
                return Ok(Flow::Ok);
            }
        };
        if let Err(err) = self.check_stream_health(ctx) {
            self.schedule_reconnect_or_fail(ctx, err)?;
            return Ok(Flow::Ok);
        }
        if let Err(err) = self.check_paused_watchdog(ctx) {
            self.schedule_reconnect_or_fail(ctx, err)?;
            return Ok(Flow::Ok);
        }
        if self.out.is_pipewire_active()
            && self.out.shared().stream_state() == StreamState::Streaming
        {
            self.reconnect_attempts = 0;
        }

        if inputs.front().is_some() && self.draining {
            self.draining = false;
            self.drain_remaining = Duration::ZERO;
            self.last_drain_poll = None;
            self.ring_drain_deadline = None;
            self.out.shared().clear_eos_free_run();
        }

        while let Some(front) = inputs.front() {
            let data = front.memory.data();
            let total_frames = data.len() / FRAME_BYTES;
            if total_frames == 0 {
                self.pending_offset = 0;
                self.front_prepared = false;
                self.front_cursor = None;
                inputs.pop();
                continue;
            }

            if !self.front_prepared && !self.prepare_front(ctx, front.pts, total_frames, rate) {
                self.pending_offset = 0;
                self.front_prepared = false;
                self.front_cursor = None;
                inputs.pop();
                continue;
            }

            self.doubt_front(ctx, inputs.rows(), total_frames);
            if !self.drain_pending_silence(ctx, rate) {
                break;
            }

            let remaining = data.get(self.pending_offset..).unwrap_or(&[]);
            let aligned_len = remaining.len() - (remaining.len() % FRAME_BYTES);
            if aligned_len == 0 {
                self.pending_offset = 0;
                self.front_prepared = false;
                self.front_cursor = None;
                inputs.pop();
                continue;
            }
            let written_samples = self.out.producer().push_bytes(&remaining[..aligned_len]);
            let written_bytes = written_samples * SAMPLE_BYTES;
            if written_bytes == 0 {
                self.wake_for_ring(ctx, rate);
                break;
            }
            let written_frames = written_samples / CHANNELS;
            if let Some(cursor) = self.front_cursor {
                let next_cursor = cursor
                    .saturating_add(Timestamp::from_nanos(frames_to_ns(written_frames, rate)));
                self.front_cursor = Some(next_cursor);
                self.ring_tail = Some(self.heard_at(next_cursor, rate));
            }
            self.pending_offset += written_bytes;
            if self.pending_offset + FRAME_BYTES > data.len() {
                self.pending_offset = 0;
                self.front_prepared = false;
                self.front_cursor = None;
                inputs.pop();
            }
        }

        if self.draining {
            self.poll_drain(ctx);
        }
        Ok(Flow::Ok)
    }

    #[allow(clippy::disallowed_methods)]
    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        match event {
            Event::PropChanged { name, value } => self.apply_prop(name, *value),
            Event::FormatChange(_) => {
                let target_rate = self.negotiated_rate(ctx);
                if self.opened_rate.is_some_and(|rate| rate != target_rate) {
                    // Defer reopen until old-rate audio drains cleanly in process (R2-6).
                    self.begin_rate_change(target_rate);
                } else {
                    let _ = self.ensure_ready(ctx)?;
                }
            }
            Event::Offset { by } => {
                let delta = by.saturating_sub(self.offset_ns);
                self.offset_ns = *by;
                if self.offset_applied {
                    let rate = self.current_rate(ctx);
                    self.apply_offset_delta(delta, rate);
                }
            }
            Event::SkippedTo { to_time } => {
                // On a forward skip landing inside the ring, compute the kept suffix from
                // producer-owned tail_pres so concurrent RT head advances cannot over-drop (R3-2,
                // B4-N4).
                let rate = self.current_rate(ctx);
                let ring_frames = self.out.ring().len() / CHANNELS;
                let kept_in_ring = if ring_frames > 0
                    && let Some(tail_pres) = self.ring_tail
                {
                    let ring_dur_ns = frames_to_ns(ring_frames, rate);
                    let head_pres = Timestamp::from_nanos(tail_pres.0.saturating_sub(ring_dur_ns));
                    let to_run = ctx.running_time(*to_time);
                    if to_run >= head_pres && to_run < tail_pres {
                        let clock_now = self.out.clock().now().nanos().unwrap_or(0);
                        let keep_ns = tail_pres.0.saturating_sub(to_run.0);
                        let keep_frames = ns_to_frames(keep_ns, rate);
                        #[cfg(test)]
                        if let Some(hook) = self.before_in_ring_skip.as_mut() {
                            hook();
                        }
                        // Re-anchor clock and advance skip target under one flush_gen (R2-8,
                        // B4-N2, B4-N4, B5-N3).
                        let _ = self
                            .out
                            .skip_to_keep_and_reset_clock(keep_frames * CHANNELS, clock_now);
                        self.in_ring_skip_active = true;
                        self.clear_drain_and_free_run();
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if !kept_in_ring {
                    let clock_now = self.out.clock().now().nanos().unwrap_or(0);
                    let _ = self.out.flush_and_reset_clock(clock_now);
                    self.reset_stream_tracking(true);
                }
            }
            Event::FlushStart => {
                let clock_now = self.out.clock().now().nanos().unwrap_or(0);
                let _ = self.out.flush_and_reset_clock(clock_now);
                self.reset_stream_tracking(true);
            }
            Event::Paused => {
                self.paused = true;
                self.last_drain_poll = None;
                self.ring_drain_deadline = None;
                self.stalled_paused_since = None;
                self.out.shared().set_paused(true);
                // Deactivate stream only after the pause declick ramp finishes rendering (D-N7).
                self.out.request_pause_deactivate();
            }
            Event::Resumed => {
                self.paused = false;
                self.out.shared().set_paused(false);
                self.out.set_stream_active(true);
                if self.draining {
                    self.last_drain_poll = Some(Instant::now());
                    self.poll_drain(ctx);
                }
                if self.pending_rate_change.is_some() {
                    self.rate_drain_poll = Some(Instant::now());
                }
            }
            Event::Eos => {
                self.draining = true;
                self.drain_remaining = self.eos_drain_limit();
                self.last_drain_poll = (!self.is_paused()).then(Instant::now);
                self.ring_drain_deadline = None;
                self.poll_drain(ctx);
            }
            _ => {}
        }
        Ok(())
    }

    fn stop(&mut self, _ctx: &mut Ctx) {
        self.pending_offset = 0;
        self.front_prepared = false;
        self.front_cursor = None;
        self.ring_tail = None;
        self.in_ring_skip_active = false;
        self.pending_rate_change = None;
        self.rate_drain_remaining = Duration::ZERO;
        self.rate_drain_poll = None;
        self.rate_drain_deadline = None;
        self.draining = false;
        self.drain_remaining = Duration::ZERO;
        self.last_drain_poll = None;
        self.ring_drain_deadline = None;
        self.stalled_paused_since = None;
        self.reconnect_attempts = 0;
        self.reconnect_at = None;
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use profluens_core::harness::Harness;

    fn fix_stereo_f32(harness: &mut Harness, rate: i64) {
        let fields = [
            (FIELD_RATE, ValueDesc::Int(rate)),
            (FIELD_CHANNELS, ValueDesc::Int(CHANNELS as i64)),
            (FIELD_SAMPLE, ValueDesc::Id("f32")),
        ];
        harness.fix_sink_format(PipeWireSink::IN, FAMILY, &fields);
    }

    fn encode_frames(frames: &[[f32; 2]]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(frames.len() * FRAME_BYTES);
        for frame in frames {
            bytes.extend_from_slice(&frame[0].to_ne_bytes());
            bytes.extend_from_slice(&frame[1].to_ne_bytes());
        }
        bytes
    }

    #[test]
    fn sink_pushes_pcm_to_capture_renderer_and_handles_flush() {
        let (sink, mut renderer) = PipeWireSink::capture(OutConfig::default());
        let shared = Arc::clone(sink.shared());
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);

        let samples: [f32; 8] = [0.25, -0.25, 0.5, -0.5, 0.75, -0.75, 1.0, -1.0];
        let bytes: Vec<u8> = samples.iter().flat_map(|val| val.to_ne_bytes()).collect();
        let mut buf = harness.alloc(&bytes);
        buf.pts = Timestamp::ZERO;
        harness.push(buf).unwrap();

        let mut out = [0.0f32; 8];
        assert_eq!(renderer.render(&mut out), 4);
        assert_eq!(out, samples);

        assert!(harness.set_prop("volume", Value::Rat(1, 2)));
        harness.push_event(Event::PropChanged { name: "volume", value: Value::Rat(1, 2) }).unwrap();
        assert!((shared.volume() - 0.5).abs() < 1e-6);

        let mut buf2 = harness.alloc(&bytes);
        buf2.pts = Timestamp::from_millis(10);
        harness.push(buf2).unwrap();
        harness.push_event(Event::FlushStart).unwrap();
        assert_eq!(renderer.render(&mut out), 0);
    }

    #[test]
    fn full_ring_arms_wake_within_even_with_large_pts() {
        let cfg = OutConfig { ring_secs: 0.05, follow_rate: true };
        let (sink, _renderer) = PipeWireSink::capture(cfg);
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);

        let chunk = encode_frames(&[[0.5, 0.5]; 2048]);
        for idx in 0..4u64 {
            let mut buf = harness.alloc(&chunk);
            buf.pts = Timestamp::from_secs(600 + idx);
            harness.push(buf).unwrap();
        }
        let (_until, wake) = harness.take_wakes();
        assert!(
            wake < Duration::from_secs(1),
            "expected bounded wake_within when ring is full, got {wake:?}"
        );
    }

    #[test]
    fn full_ring_is_asked_again_within_a_quarter_of_it() {
        for ring_secs in [0.02, 0.05, 0.1, 0.5, 1.0] {
            let (sink, _renderer) =
                PipeWireSink::capture(OutConfig { ring_secs, follow_rate: true });
            let ring = Arc::clone(sink.out.ring());
            let mut harness = Harness::new(sink);
            fix_stereo_f32(&mut harness, 48_000);
            let chunk = encode_frames(&[[0.5, 0.5]; 2048]);
            for idx in 0..50u64 {
                let mut buf = harness.alloc(&chunk);
                buf.pts = Timestamp::from_nanos(frames_to_ns(2048 * idx as usize, 48_000));
                harness.push(buf).unwrap();
            }
            let held_ms = ring.len() as u64 / CHANNELS as u64 / 48;
            let (_until, wake) = harness.take_wakes();
            assert!(wake >= Duration::from_millis(MIN_WAKE_MS));
            let most_ms = (held_ms / 4 + 1).min(MAX_WAKE_MS);
            assert!(wake <= Duration::from_millis(most_ms), "{held_ms} ms held, {wake:?}");
        }
    }

    #[test]
    fn straddling_buffer_is_trimmed_and_gap_is_filled_with_silence() {
        let (sink, mut renderer) = PipeWireSink::capture(OutConfig::default());
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);
        // Set presentation point at 5 ms (240 frames at 48 kHz).
        harness.skip_to(Timestamp::from_millis(5)).unwrap();

        let mut frames = Vec::with_capacity(480);
        for idx in 0..480usize {
            let val = (idx + 1) as f32 / 480.0;
            frames.push([val, val]);
        }
        let bytes = encode_frames(&frames);
        let mut first = harness.alloc(&bytes);
        first.pts = Timestamp::ZERO;
        first.duration = Timestamp::from_millis(10);
        harness.push(first).unwrap();

        let mut out = vec![0.0f32; 240 * CHANNELS];
        assert_eq!(renderer.render(&mut out), 240);
        // First kept frame is frame index 240 -> value 241 / 480.
        assert!((out[0] - (241.0 / 480.0)).abs() < 1e-5);

        // Next buffer starts at 110 ms -> 100 ms gap = 4800 frames of silence.
        let tail_frames = vec![[0.75, -0.75]; 480];
        let tail_bytes = encode_frames(&tail_frames);
        let mut second = harness.alloc(&tail_bytes);
        second.pts = Timestamp::from_millis(110);
        second.duration = Timestamp::from_millis(10);
        harness.push(second).unwrap();

        let mut gap_out = vec![1.0f32; 4800 * CHANNELS];
        assert_eq!(renderer.render(&mut gap_out), 4800);
        assert!(gap_out.iter().all(|sample| *sample == 0.0));

        let mut audio_out = vec![0.0f32; 480 * CHANNELS];
        assert_eq!(renderer.render(&mut audio_out), 480);
        assert!((audio_out[0] - 0.75).abs() < 1e-5);
    }

    #[test]
    fn offset_event_inserts_silence_or_skips_frames() {
        let (sink, mut renderer) = PipeWireSink::capture(OutConfig::default());
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);

        // Positive offset (+10 ms = 480 frames of leading silence).
        harness.push_event(Event::Offset { by: 10_000_000 }).unwrap();
        let bytes = encode_frames(&[[0.5, 0.5]; 480]);
        let mut buf = harness.alloc(&bytes);
        buf.pts = Timestamp::ZERO;
        harness.push(buf).unwrap();

        let mut silence = vec![9.0f32; 480 * CHANNELS];
        assert_eq!(renderer.render(&mut silence), 480);
        assert!(silence.iter().all(|sample| *sample == 0.0));

        let mut signal = vec![0.0f32; 480 * CHANNELS];
        assert_eq!(renderer.render(&mut signal), 480);
        assert!((signal[0] - 0.5).abs() < 1e-5);

        // Flush + negative offset (-5 ms = 240 frames skipped).
        harness.push_event(Event::FlushStart).unwrap();
        harness.push_event(Event::Offset { by: -5_000_000 }).unwrap();
        let mut buf2 = harness.alloc(&bytes);
        buf2.pts = Timestamp::from_millis(20);
        harness.push(buf2).unwrap();

        let mut after_skip = vec![0.0f32; 480 * CHANNELS];
        assert_eq!(renderer.render(&mut after_skip), 240);
    }

    #[test]
    fn eos_holds_end_until_ring_drains_then_enables_free_run() {
        let (sink, mut renderer) = PipeWireSink::capture(OutConfig::default());
        let shared = Arc::clone(sink.shared());
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);

        let bytes = encode_frames(&[[0.25, 0.25]; 480]);
        let mut buf = harness.alloc(&bytes);
        buf.pts = Timestamp::ZERO;
        harness.push(buf).unwrap();

        harness.push_event(Event::Eos).unwrap();
        let (_until, wake_during) = harness.take_wakes();
        assert!(wake_during < Duration::from_secs(1));
        assert!(!shared.eos_free_run());

        let mut drained = vec![0.0f32; 480 * CHANNELS];
        assert_eq!(renderer.render(&mut drained), 480);

        harness.crank().unwrap();
        let (_until, wake_after) = harness.take_wakes();
        assert_eq!(wake_after, Duration::MAX);
        assert!(shared.eos_free_run());
    }

    #[test]
    fn non_frame_aligned_buffer_is_dropped_cleanly() {
        let (sink, mut renderer) = PipeWireSink::capture(OutConfig::default());
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);

        let mut odd = harness.alloc(&[1u8, 2, 3, 4, 5]);
        odd.pts = Timestamp::ZERO;
        harness.push(odd).unwrap();

        let mut out = [0.0f32; 4];
        assert_eq!(renderer.render(&mut out), 0);
    }

    #[test]
    fn format_change_updates_rate_mid_stream() {
        let (sink, mut renderer) = PipeWireSink::capture(OutConfig::default());
        let shared = Arc::clone(sink.shared());
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);

        let bytes = encode_frames(&[[0.5, 0.5]; 480]);
        let mut buf1 = harness.alloc(&bytes);
        buf1.pts = Timestamp::ZERO;
        harness.push(buf1).unwrap();
        assert_eq!(shared.rate(), 48_000);

        let mut out = vec![0.0f32; 480 * CHANNELS];
        assert_eq!(renderer.render(&mut out), 480);

        let fields_44 = [
            (FIELD_RATE, ValueDesc::Int(44_100)),
            (FIELD_CHANNELS, ValueDesc::Int(CHANNELS as i64)),
            (FIELD_SAMPLE, ValueDesc::Id("f32")),
        ];
        harness.change_sink_format(PipeWireSink::IN, FAMILY, &fields_44).unwrap();
        let mut buf2 = harness.alloc(&bytes);
        buf2.pts = Timestamp::from_millis(10);
        harness.push(buf2).unwrap();
        assert_eq!(shared.rate(), 44_100);
    }

    #[test]
    fn skipped_to_resets_the_count_without_gap_fill_and_reapplies_offset() {
        let (sink, mut renderer) = PipeWireSink::capture(OutConfig::default());
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);
        harness.push_event(Event::Offset { by: 10_000_000 }).unwrap();

        // First buffer at 0ms gets +10ms (480 frames) leading silence once.
        let bytes_a = encode_frames(&[[0.4, 0.4]; 480]);
        let mut buf_a = harness.alloc(&bytes_a);
        buf_a.pts = Timestamp::ZERO;
        buf_a.duration = Timestamp::from_millis(10);
        harness.push(buf_a).unwrap();

        let mut out_a = vec![0.0f32; 960 * CHANNELS];
        assert_eq!(renderer.render(&mut out_a), 960);

        // Forward skip to 2000ms without FlushStart must not gap-fill 2s silence (NF6),
        // and must re-insert the +10ms (480-frame) user audio offset (R2-7).
        harness.skip_to(Timestamp::from_millis(2000)).unwrap();
        let bytes_b = encode_frames(&[[0.8, 0.8]; 480]);
        let mut buf_b = harness.alloc(&bytes_b);
        buf_b.pts = Timestamp::from_millis(2000);
        buf_b.duration = Timestamp::from_millis(10);
        harness.push(buf_b).unwrap();

        let mut out_b = vec![0.0f32; 960 * CHANNELS];
        assert_eq!(renderer.render(&mut out_b), 960);
        // First 480 frames are offset silence (R2-7).
        assert!(
            out_b[..480 * CHANNELS].iter().all(|sample| sample.abs() < 1e-6),
            "R2-7 regression: expected +10ms offset silence after SkippedTo"
        );
        // Following 480 frames reach 0.8 immediately (no 2s silence gap).
        assert!(
            out_b[959 * CHANNELS] > 0.75,
            "NF6 regression: expected audio immediately after offset silence, got {}",
            out_b[959 * CHANNELS]
        );
    }

    #[test]
    fn device_rate_change_drains_ring_and_reopens_async_without_clock_subtraction() {
        let (sink, handle) =
            PipeWireSink::mock_device(OutConfig { ring_secs: 0.1, follow_rate: true });
        let shared = Arc::clone(sink.shared());
        let clock = sink.audio_clock();
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);

        // Push 20ms (960 frames) of 48kHz audio into the device ring and set 20ms output delay.
        let bytes_48 = encode_frames(&[[0.5, 0.5]; 960]);
        let mut buf_48 = harness.alloc(&bytes_48);
        buf_48.pts = Timestamp::ZERO;
        buf_48.duration = Timestamp::from_millis(20);
        harness.push(buf_48).unwrap();
        shared.set_delay_ns(20_000_000);

        // Switch format to 44.1kHz with async ready_gate closed.
        handle.ready_gate.store(false, std::sync::atomic::Ordering::Release);
        let fields_44 = [
            (FIELD_RATE, ValueDesc::Int(44_100)),
            (FIELD_CHANNELS, ValueDesc::Int(CHANNELS as i64)),
            (FIELD_SAMPLE, ValueDesc::Id("f32")),
        ];
        harness.change_sink_format(PipeWireSink::IN, FAMILY, &fields_44).unwrap();
        let bytes_44 = encode_frames(&[[-0.7, -0.7]; 441]);
        let mut buf_44 = harness.alloc(&bytes_44);
        buf_44.pts = Timestamp::from_millis(20);
        buf_44.duration = Timestamp::from_millis(10);
        harness.push(buf_44).unwrap();

        // While old 48kHz samples remain in the ring, reopen must not happen or drop them (R2-6).
        assert_eq!(handle.reopen_count.load(std::sync::atomic::Ordering::Acquire), 0);
        assert_eq!(shared.rate(), 48_000);

        // Drain all 960 old-rate frames through the mock device renderer.
        let mut out_48 = vec![0.0f32; 960 * CHANNELS];
        let drained = handle.renderer.lock().unwrap().render(&mut out_48);
        assert_eq!(drained, 960, "R2-6 regression: old-rate ring samples were dropped");
        assert!((out_48[959 * CHANNELS] - 0.5).abs() < 1e-4);

        // First crank observes empty ring and starts output-delay drain timer, second crank after
        // delay_ns + 1 quantum starts the async reopen.
        harness.crank().unwrap();
        std::thread::sleep(Duration::from_millis(50));
        harness.crank().unwrap();
        assert_eq!(handle.reopen_count.load(std::sync::atomic::Ordering::Acquire), 1);
        assert_eq!(shared.rate(), 44_100);
        // Clock must NOT subtract delay_ns (20ms) on reopen, all 20ms played stay counted (R2-6).
        assert!(
            clock.speaker_ns() >= 19_000_000,
            "R2-6 regression: clock subtracted delay_ns on rate reopen ({})",
            clock.speaker_ns()
        );

        // Open completes asynchronously once ready_gate flips true and 44.1kHz audio plays.
        handle.ready_gate.store(true, std::sync::atomic::Ordering::Release);
        harness.crank().unwrap();
        let mut out_44 = vec![0.0f32; 441 * CHANNELS];
        let rendered_44 = handle.renderer.lock().unwrap().render(&mut out_44);
        assert_eq!(rendered_44, 441);
        assert!((out_44[440 * CHANNELS] + 0.7).abs() < 1e-4);
    }

    #[test]
    fn disconnected_live_device_fails_sink_health_check() {
        let (mut sink, _handle) = PipeWireSink::mock_device(OutConfig::default());
        sink.set_reconnect_policy(0, Duration::ZERO);
        let shared = Arc::clone(sink.shared());
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);

        // Transitioning an active device stream to Disconnected must fail process (NF13).
        shared.set_stream_state(StreamState::Disconnected);
        let bytes = encode_frames(&[[0.2, 0.2]; 480]);
        let mut buf = harness.alloc(&bytes);
        buf.pts = Timestamp::ZERO;
        assert!(harness.push(buf).is_err());
    }

    #[test]
    fn skipped_to_does_not_flush_post_skip_audio_already_pushed() {
        let (sink, mut renderer) = PipeWireSink::capture(OutConfig::default());
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);

        let bytes = encode_frames(&[[0.6, 0.6]; 480]);
        let mut buf = harness.alloc(&bytes);
        buf.pts = Timestamp::from_millis(2000);
        buf.duration = Timestamp::from_millis(10);
        harness.push(buf).unwrap();

        // SkippedTo at or before last pushed PTS must keep post-skip audio in ring (D-N6).
        harness.skip_to(Timestamp::from_millis(2000)).unwrap();
        let mut out = vec![0.0f32; 480 * CHANNELS];
        assert_eq!(renderer.render(&mut out), 480);
        assert!((out[100 * CHANNELS] - 0.6).abs() < 1e-4);
    }

    fn tone_at(harness: &mut Harness, value: f32, pts: Timestamp) {
        let mut buf = harness.alloc(&encode_frames(&[[value, value]; 480]));
        buf.pts = pts;
        buf.duration = Timestamp::from_millis(10);
        harness.push(buf).unwrap();
    }

    /// The silent frames rendered ahead of `value`, the sink stepped as the ring drains.
    fn silence_before(harness: &mut Harness, renderer: &mut Renderer, value: f32) -> usize {
        let mut out = vec![0.0f32; 480 * CHANNELS];
        let mut silent = 0;
        for _ in 0..200_000 {
            let frames = renderer.render(&mut out);
            for frame in out[..frames * CHANNELS].chunks(CHANNELS) {
                if (frame[0] - value).abs() < 1e-4 {
                    return silent;
                }
                assert!(frame[0].abs() < 1e-6, "{} after {silent} silent frames", frame[0]);
                silent += 1;
            }
            harness.crank().unwrap();
        }
        silent
    }

    #[test]
    fn a_pause_in_the_sound_is_played_as_silence_of_its_length() {
        for (pause, frames) in [(3u64, 144_000usize), (20, 960_000)] {
            let (sink, mut renderer) = PipeWireSink::capture(OutConfig::default());
            let mut harness = Harness::new(sink);
            fix_stereo_f32(&mut harness, 48_000);
            tone_at(&mut harness, 0.3, Timestamp::ZERO);
            let mut out = vec![0.0f32; 480 * CHANNELS];
            assert_eq!(renderer.render(&mut out), 480);

            tone_at(&mut harness, 0.9, Timestamp::from_millis(10 + pause * 1_000));
            assert_eq!(silence_before(&mut harness, &mut renderer, 0.9), frames, "{pause} s");
        }
    }

    #[test]
    fn a_first_sound_stamped_late_is_led_by_silence_where_the_sink_leads_from_the_start() {
        for (leads, silent) in [(true, 96_000usize), (false, 0)] {
            let (mut sink, mut renderer) = PipeWireSink::capture(OutConfig::default());
            if leads {
                sink = sink.lead_from_start();
            }
            let mut harness = Harness::new(sink);
            fix_stereo_f32(&mut harness, 48_000);
            tone_at(&mut harness, 0.9, Timestamp::from_secs(2));
            assert_eq!(silence_before(&mut harness, &mut renderer, 0.9), silent, "leads {leads}");
        }
    }

    #[test]
    fn a_stamp_far_ahead_of_the_next_one_costs_no_more_silence_than_was_played_by_then() {
        for (leads, before, wrong) in [(true, 0u64, 1u64), (false, 30, 1), (true, 0, 3)] {
            let short = OutConfig { ring_secs: 0.08, ..OutConfig::default() };
            let (mut sink, mut renderer) = PipeWireSink::capture(short);
            if leads {
                sink = sink.lead_from_start();
            }
            let mut harness = Harness::new(sink);
            fix_stereo_f32(&mut harness, 48_000);
            for ms in (0..before).step_by(10) {
                tone_at(&mut harness, 0.3, Timestamp::from_millis(ms));
            }
            for ms in (before..before + 10 * wrong).step_by(10) {
                tone_at(&mut harness, 0.3, Timestamp::from_millis(20_000 + ms));
            }
            for ms in (before + 10 * wrong..before + 1_000).step_by(10) {
                tone_at(&mut harness, 0.9, Timestamp::from_millis(ms));
            }
            let (mut out, mut heard) = (vec![0.0f32; 480 * CHANNELS], Vec::new());
            for _ in 0..200 {
                let frames = renderer.render(&mut out);
                heard.extend(out[..frames * CHANNELS].iter().step_by(CHANNELS));
                harness.crank().unwrap();
            }
            let silent = count_of(&heard, 0.0);
            assert!(silent > 0 && silent <= 100 * 48, "{silent} frames of silence");
            let due = (1_000 + before as usize) * 48;
            assert!(heard.len().abs_diff(due) <= 480, "{} frames, not {due}", heard.len());
        }
    }

    #[test]
    fn a_seek_into_a_pause_plays_the_rest_of_it_as_silence() {
        let (sink, mut renderer) = PipeWireSink::capture(OutConfig::default());
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);
        tone_at(&mut harness, 0.3, Timestamp::ZERO);
        harness.seek(0, Timestamp::from_secs(5)).unwrap();
        tone_at(&mut harness, 0.9, Timestamp::from_secs(9));
        assert_eq!(silence_before(&mut harness, &mut renderer, 0.9), 4 * 48_000);
    }

    #[test]
    fn a_seek_during_a_pause_leaves_none_of_its_silence() {
        let (sink, mut renderer) = PipeWireSink::capture(OutConfig::default());
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);
        tone_at(&mut harness, 0.3, Timestamp::ZERO);
        tone_at(&mut harness, 0.9, Timestamp::from_secs(20));
        harness.seek(0, Timestamp::from_secs(30)).unwrap();
        tone_at(&mut harness, 0.6, Timestamp::from_secs(30));
        assert_eq!(silence_before(&mut harness, &mut renderer, 0.6), 0);
    }

    #[test]
    fn a_forward_jump_past_any_pause_reanchors_without_silence() {
        let (sink, mut renderer) = PipeWireSink::capture(OutConfig::default());
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);
        tone_at(&mut harness, 0.3, Timestamp::ZERO);
        let mut out = vec![0.0f32; 480 * CHANNELS];
        assert_eq!(renderer.render(&mut out), 480);
        tone_at(&mut harness, 0.9, Timestamp::from_secs(601));
        assert_eq!(renderer.render(&mut out), 480);
        assert!((out[0] - 0.9).abs() < 1e-4);
    }

    #[test]
    fn paused_eos_holds_drain_past_limit_until_resumed() {
        let (sink, mut renderer) =
            PipeWireSink::capture(OutConfig { ring_secs: 0.05, follow_rate: true });
        let shared = Arc::clone(sink.shared());
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);

        let bytes = encode_frames(&[[0.4, 0.4]; 480]);
        let mut buf = harness.alloc(&bytes);
        buf.pts = Timestamp::ZERO;
        harness.push(buf).unwrap();

        harness.push_event(Event::Eos).unwrap();
        harness.push_event(Event::Paused).unwrap();
        // Sleep past the 550ms drain limit twice with two paused cranks so reverting the freeze
        // in poll_drain fails even though Event::Paused clears last_drain_poll (PW-N5).
        std::thread::sleep(Duration::from_millis(650));
        harness.crank().unwrap();
        assert!(!shared.eos_free_run());
        std::thread::sleep(Duration::from_millis(650));
        harness.crank().unwrap();
        assert!(!shared.eos_free_run());

        harness.push_event(Event::Resumed).unwrap();
        let mut out = vec![0.0f32; 480 * CHANNELS];
        assert_eq!(renderer.render(&mut out), 480);
        harness.crank().unwrap();
        assert!(shared.eos_free_run());
    }

    #[test]
    fn stalled_paused_device_with_full_ring_triggers_watchdog() {
        let (mut sink, _handle) =
            PipeWireSink::mock_device(OutConfig { ring_secs: 0.05, follow_rate: true });
        sink.set_reconnect_policy(0, Duration::ZERO);
        let shared = Arc::clone(sink.shared());
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);

        // Stream stuck in Paused while sink is unpaused and ring fills must trip watchdog (PW-M2).
        shared.set_stream_state(StreamState::Paused);
        let bytes = encode_frames(&[[0.5, 0.5]; 4800]);
        let mut buf = harness.alloc(&bytes);
        buf.pts = Timestamp::ZERO;
        harness.push(buf).unwrap();
        std::thread::sleep(Duration::from_millis(1050));
        let res = harness.crank();
        assert!(res.is_err(), "PW-M2 regression: stalled paused stream never failed");
        assert_eq!(shared.stream_state(), StreamState::Failed);
    }

    #[test]
    fn large_backward_pts_jump_resets_instead_of_dropping_seconds_of_audio() {
        let (sink, mut renderer) = PipeWireSink::capture(OutConfig::default());
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);

        let bytes_a = encode_frames(&[[0.3, 0.3]; 480]);
        let mut buf_a = harness.alloc(&bytes_a);
        buf_a.pts = Timestamp::from_secs(10);
        buf_a.duration = Timestamp::from_millis(10);
        harness.push(buf_a).unwrap();
        let mut out_a = vec![0.0f32; 480 * CHANNELS];
        assert_eq!(renderer.render(&mut out_a), 480);

        // 5s backward PTS discontinuity without FlushStart must not drop 5s of audio (NF12).
        let bytes_b = encode_frames(&[[0.9, -0.9]; 480]);
        let mut buf_b = harness.alloc(&bytes_b);
        buf_b.pts = Timestamp::from_secs(5);
        buf_b.duration = Timestamp::from_millis(10);
        harness.push(buf_b).unwrap();

        let mut out_b = vec![0.0f32; 480 * CHANNELS];
        assert_eq!(renderer.render(&mut out_b), 480);
        assert!((out_b[0] - 0.9).abs() < 1e-4);
    }

    #[test]
    fn none_pts_buffers_apply_offset_only_once() {
        let (sink, mut renderer) = PipeWireSink::capture(OutConfig::default());
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);
        harness.push_event(Event::Offset { by: 10_000_000 }).unwrap();

        let bytes = encode_frames(&[[0.6, 0.6]; 480]);
        for _ in 0..2 {
            let mut buf = harness.alloc(&bytes);
            buf.pts = Timestamp::NONE;
            harness.push(buf).unwrap();
        }
        // Expect 480 leading silence + 960 audio = 1440 frames total (PW-N9).
        let mut out = vec![0.0f32; 1600 * CHANNELS];
        assert_eq!(renderer.render(&mut out), 1440);
        assert!(out[..480 * CHANNELS].iter().all(|sample| *sample == 0.0));
        assert!((out[480 * CHANNELS] - 0.6).abs() < 1e-4);
        assert!((out[960 * CHANNELS] - 0.6).abs() < 1e-4);
    }

    #[test]
    fn skipped_to_small_forward_drops_exact_ring_frames_without_stale_audio() {
        let (sink, mut renderer) = PipeWireSink::capture(OutConfig::default());
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);

        // Push 500ms (24000 frames) with distinct 100ms plateaus: 0.1, 0.3, 0.5, 0.7, 0.9.
        let mut frames = Vec::with_capacity(24_000);
        for idx in 0..24_000usize {
            let bucket = idx / 4800;
            let val = 0.1 + (bucket as f32) * 0.2;
            frames.push([val, val]);
        }
        let bytes = encode_frames(&frames);
        let mut buf = harness.alloc(&bytes);
        buf.pts = Timestamp::ZERO;
        buf.duration = Timestamp::from_millis(500);
        harness.push(buf).unwrap();

        // Forward skip +300ms inside the ring must drop [0..300ms] and play ~0.7 immediately
        // (R3-2).
        harness.skip_to(Timestamp::from_millis(300)).unwrap();
        let mut out = vec![0.0f32; 9600 * CHANNELS];
        let got = renderer.render(&mut out);
        assert_eq!(got, 9600, "R3-2 regression: expected 200ms remaining after +300ms skip");
        assert!(
            (out[500 * CHANNELS] - 0.7).abs() < 0.05,
            "R3-2 regression: stale pre-skip audio remained at ring head ({})",
            out[500 * CHANNELS]
        );
    }

    #[test]
    fn skipped_to_backward_always_flushes_and_reapplies_offset() {
        let (sink, mut renderer) = PipeWireSink::capture(OutConfig::default());
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);
        harness.push_event(Event::Offset { by: 10_000_000 }).unwrap();

        // Push [100ms .. 300ms] (9600 frames) with value 0.25.
        let bytes_old = encode_frames(&[[0.25, 0.25]; 9600]);
        let mut buf_old = harness.alloc(&bytes_old);
        buf_old.pts = Timestamp::from_millis(100);
        buf_old.duration = Timestamp::from_millis(200);
        harness.push(buf_old).unwrap();

        // Backward skip to 50ms (< head 100ms) MUST flush old audio and re-apply +10ms offset
        // (R3-2).
        harness.skip_to(Timestamp::from_millis(50)).unwrap();
        let bytes_new = encode_frames(&[[0.85, 0.85]; 480]);
        let mut buf_new = harness.alloc(&bytes_new);
        buf_new.pts = Timestamp::from_millis(50);
        buf_new.duration = Timestamp::from_millis(10);
        harness.push(buf_new).unwrap();

        let mut out = vec![0.0f32; 1200 * CHANNELS];
        let got = renderer.render(&mut out);
        assert_eq!(got, 960, "R3-2 regression: old audio was not flushed on backward skip");
        assert!(out[..480 * CHANNELS].iter().all(|sample| sample.abs() < 1e-6));
        assert!((out[959 * CHANNELS] - 0.85).abs() < 0.05);
    }

    #[test]
    fn skipped_to_forward_inside_ring_preserves_offset_and_partial_front_buffer() {
        // Use a small 50ms ring so the second 100ms buffer stays partly written in inputs.front().
        let (sink, mut renderer) =
            PipeWireSink::capture(OutConfig { ring_secs: 0.05, follow_rate: true });
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);
        harness.push_event(Event::Offset { by: 10_000_000 }).unwrap();

        // Push a short 20ms buffer first so the second buffer's PTS (20ms) is at to_time (R3-2).
        let bytes_short = encode_frames(&[[0.15, 0.15]; 960]);
        let mut buf_short = harness.alloc(&bytes_short);
        buf_short.pts = Timestamp::ZERO;
        buf_short.duration = Timestamp::from_millis(20);
        harness.push(buf_short).unwrap();

        // Push 100ms ramp (4800 frames, pts=20..120ms) into ~85ms ring so front stays partly
        // written.
        let mut frames = Vec::with_capacity(4800);
        for idx in 0..4800usize {
            let val = 0.25 + (idx as f32 / 4800.0) * 0.6;
            frames.push([val, val]);
        }
        let bytes = encode_frames(&frames);
        let mut buf = harness.alloc(&bytes);
        buf.pts = Timestamp::from_millis(20);
        buf.duration = Timestamp::from_millis(100);
        harness.push(buf).unwrap();

        // Skip forward to 20ms inside the ring: must drop [0..20ms] (10ms offset + 10ms of buf1),
        // keep buf2's partial front cursor without replaying frame 0 or doubling offset (R3-2).
        harness.skip_to(Timestamp::from_millis(20)).unwrap();
        let mut total_samples = Vec::new();
        let mut chunk = vec![0.0f32; 480 * CHANNELS];
        for _ in 0..24 {
            let got = renderer.render(&mut chunk);
            for frame_idx in 0..got {
                total_samples.push(chunk[frame_idx * CHANNELS]);
            }
            harness.crank().unwrap();
            if got == 0 && total_samples.len() >= 4800 {
                break;
            }
        }
        // Expected remaining output: 10ms offset + 120ms audio - 20ms skipped = 110ms (5280
        // frames).
        assert!(
            (5160..=5400).contains(&total_samples.len()),
            "R3-2 regression: expected ~5280 frames without doubled offset or duplicated front, got {}",
            total_samples.len()
        );
        // Remaining 10ms (480 frames) of buf1 (value 0.15) must start immediately at frame 0
        // rather than flushing buf1 and re-inserting 10ms of offset silence (R3-2).
        let head_avg: f32 = total_samples[0..400].iter().sum::<f32>() / 400.0;
        assert!(
            (0.10..=0.20).contains(&head_avg),
            "R3-2 regression: expected remaining buf1 (~0.15) at head, got avg {head_avg}"
        );
        let mid_zeros =
            total_samples[500..4700].iter().filter(|sample| sample.abs() < 0.05).count();
        assert_eq!(mid_zeros, 0, "R3-2 regression: doubled offset silence appeared mid-stream");
        // After remaining 10ms (480 frames) of buf1, buf2 must rise monotonically without dipping
        // back to 0.25.
        let near_end = total_samples[total_samples.len() - 10];
        assert!(near_end > 0.80, "R3-2 regression: ramp did not reach end ({near_end})");
    }

    #[test]
    fn flush_start_with_output_delay_lowers_played_so_speaker_waits_for_new_audio() {
        let (sink, mut renderer) = PipeWireSink::capture(OutConfig::default());
        let shared = Arc::clone(sink.shared());
        let clock = sink.audio_clock();
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);

        shared.freeze_elapsed_ns_for_test();
        shared.set_delay_ns(30_000_000);
        let bytes_a = encode_frames(&[[0.4, 0.4]; 4800]);
        let mut buf_a = harness.alloc(&bytes_a);
        buf_a.pts = Timestamp::ZERO;
        buf_a.duration = Timestamp::from_millis(100);
        harness.push(buf_a).unwrap();
        let mut out = vec![0.0f32; 4800 * CHANNELS];
        assert_eq!(renderer.render(&mut out), 4800);
        // Played 100ms minus 30ms delay => speaker_ns = 70ms.
        let floor_before = clock.now().nanos().unwrap();
        assert!(floor_before >= 70_000_000);

        // Normal FlushStart lowers played to C so speaker_ns = C - delay (R2-8).
        harness.push_event(Event::FlushStart).unwrap();
        let floor_at_flush = clock.now().nanos().unwrap();
        assert!(floor_at_flush >= floor_before);
        assert!(
            clock.speaker_ns() < floor_at_flush,
            "R2-8 regression: speaker_ns did not drop by delay after FlushStart"
        );

        let bytes_b = encode_frames(&[[0.6, 0.6]; 960]); // 20ms (< 30ms delay)
        let mut buf_b = harness.alloc(&bytes_b);
        buf_b.pts = Timestamp::from_secs(5);
        harness.push(buf_b).unwrap();
        let mut out_20 = vec![0.0f32; 960 * CHANNELS];
        assert_eq!(renderer.render(&mut out_20), 960);
        assert_eq!(
            clock.now().nanos().unwrap(),
            floor_at_flush,
            "R2-8 regression: clock advanced before new audio traversed output delay"
        );

        let bytes_c = encode_frames(&[[0.6, 0.6]; 960]); // +20ms => 40ms total (> 30ms delay)
        let mut buf_c = harness.alloc(&bytes_c);
        buf_c.pts = Timestamp::from_millis(5020);
        harness.push(buf_c).unwrap();
        assert_eq!(renderer.render(&mut out_20), 960);
        assert!(clock.now().nanos().unwrap() > floor_at_flush);
    }

    #[test]
    fn eos_drain_holds_one_quantum_margin_when_output_delay_is_nonzero() {
        let (sink, mut renderer) = PipeWireSink::capture(OutConfig::default());
        let shared = Arc::clone(sink.shared());
        let mut harness = Harness::new(sink);
        // Use 8kHz so the 1024-frame safety margin is 128ms (138ms total with 10ms delay),
        // keeping the test insensitive to OS sleep jitter under heavy CI load (R7-4).
        fix_stereo_f32(&mut harness, 8_000);

        shared.set_delay_ns(10_000_000);
        let bytes = encode_frames(&[[0.3, 0.3]; 160]);
        let mut buf = harness.alloc(&bytes);
        buf.pts = Timestamp::ZERO;
        harness.push(buf).unwrap();
        let mut out = vec![0.0f32; 160 * CHANNELS];
        assert_eq!(renderer.render(&mut out), 160);

        harness.push_event(Event::Eos).unwrap();
        // After 25ms (> 10ms delay, well under 138ms delay+margin), EOS free-run must not start.
        std::thread::sleep(Duration::from_millis(25));
        harness.crank().unwrap();
        assert!(
            !shared.eos_free_run(),
            "PW-N6 regression: EOS finished before 1024-frame safety margin elapsed"
        );

        // After another 140ms (total ~165ms > 138ms), EOS finishes and enters free-run.
        std::thread::sleep(Duration::from_millis(140));
        harness.crank().unwrap();
        assert!(shared.eos_free_run());
    }

    #[test]
    fn paused_watchdog_trips_even_when_ring_is_not_full() {
        let (mut sink, _handle) = PipeWireSink::mock_device(OutConfig::default());
        sink.set_reconnect_policy(0, Duration::ZERO);
        let shared = Arc::clone(sink.shared());
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);

        // Stream stuck in Paused with empty ring (small buffer fits easily) must still trip
        // watchdog (PW-M2).
        shared.set_stream_state(StreamState::Paused);
        let bytes = encode_frames(&[[0.2, 0.2]; 48]);
        let mut buf = harness.alloc(&bytes);
        buf.pts = Timestamp::ZERO;
        harness.push(buf).unwrap();
        std::thread::sleep(Duration::from_millis(1050));
        let res = harness.crank();
        assert!(res.is_err(), "PW-M2 regression: paused watchdog ignored non-full ring");
        assert_eq!(shared.stream_state(), StreamState::Failed);
    }

    #[test]
    fn disconnected_device_reconnects_with_backoff_and_fails_when_exhausted() {
        let (mut sink, handle) = PipeWireSink::mock_device(OutConfig::default());
        sink.set_reconnect_policy(2, Duration::from_millis(15));
        let shared = Arc::clone(sink.shared());
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);

        // Initial healthy buffer.
        let bytes = encode_frames(&[[0.4, 0.4]; 480]);
        let mut buf = harness.alloc(&bytes);
        buf.pts = Timestamp::ZERO;
        harness.push(buf).unwrap();

        // Simulate disconnect: sink schedules reconnect after backoff and recovers cleanly (PW-M2).
        shared.set_stream_state(StreamState::Disconnected);
        harness.crank().unwrap();
        assert_eq!(handle.reopen_count.load(std::sync::atomic::Ordering::Acquire), 0);
        std::thread::sleep(Duration::from_millis(25));
        harness.crank().unwrap();
        assert_eq!(handle.reopen_count.load(std::sync::atomic::Ordering::Acquire), 1);
        assert_eq!(shared.stream_state(), StreamState::Streaming);

        // Now force reconnect failures so attempts exhaust and sink returns Err.
        handle.reconnect_succeeds.store(false, std::sync::atomic::Ordering::Release);
        shared.set_stream_state(StreamState::Disconnected);
        let mut failed = false;
        for _ in 0..8 {
            match harness.crank() {
                Ok(_) => std::thread::sleep(Duration::from_millis(25)),
                Err(_) => {
                    failed = true;
                    break;
                }
            }
        }
        assert!(failed, "PW-M2 regression: sink never failed after exhausting reconnect attempts");
        assert_eq!(shared.stream_state(), StreamState::Failed);
    }

    #[test]
    fn eos_and_rate_change_drains_honor_200ms_delay_despite_silent_callback_decay() {
        // Part 1: EOS drain with 200ms delay and silent callbacks decaying delay_ns (R4-3).
        let (sink, mut renderer) = PipeWireSink::capture(OutConfig::default());
        let shared = Arc::clone(sink.shared());
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);

        shared.set_delay_ns(200_000_000);
        let bytes = encode_frames(&[[0.4, 0.4]; 480]);
        let mut buf = harness.alloc(&bytes);
        buf.pts = Timestamp::ZERO;
        harness.push(buf).unwrap();
        let mut out = vec![0.0f32; 480 * CHANNELS];
        assert_eq!(renderer.render(&mut out), 480);

        harness.push_event(Event::Eos).unwrap();
        // Fire 6 silent 1024-frame callbacks over 120ms so delay_ns decays below 80ms while EOS
        // holds.
        for _ in 0..6 {
            std::thread::sleep(Duration::from_millis(20));
            shared.note_rendered_with_delay(0, 1024, 48_000, Some(200_000_000));
            harness.crank().unwrap();
            assert!(
                !shared.eos_free_run(),
                "R4-3 regression: EOS drain ended early because delay_ns decayed ({} ns left)",
                shared.delay_ns()
            );
        }
        std::thread::sleep(Duration::from_millis(120));
        harness.crank().unwrap();
        assert!(shared.eos_free_run(), "EOS drain should finish after 200ms + margin");

        // Part 2: Rate-change drain with 200ms delay and silent callback decay (R4-3).
        let (rate_sink, handle) =
            PipeWireSink::mock_device(OutConfig { ring_secs: 0.1, follow_rate: true });
        let rate_shared = Arc::clone(rate_sink.shared());
        let mut rate_harness = Harness::new(rate_sink);
        fix_stereo_f32(&mut rate_harness, 48_000);

        let bytes_48 = encode_frames(&[[0.5, 0.5]; 480]);
        let mut buf_48 = rate_harness.alloc(&bytes_48);
        buf_48.pts = Timestamp::ZERO;
        rate_harness.push(buf_48).unwrap();
        rate_shared.set_delay_ns(200_000_000);

        let fields_44 = [
            (FIELD_RATE, ValueDesc::Int(44_100)),
            (FIELD_CHANNELS, ValueDesc::Int(CHANNELS as i64)),
            (FIELD_SAMPLE, ValueDesc::Id("f32")),
        ];
        rate_harness.change_sink_format(PipeWireSink::IN, FAMILY, &fields_44).unwrap();
        assert_eq!(handle.renderer.lock().unwrap().render(&mut out), 480);
        rate_harness.crank().unwrap();

        for _ in 0..6 {
            std::thread::sleep(Duration::from_millis(20));
            rate_shared.note_rendered_with_delay(0, 1024, 48_000, Some(200_000_000));
            rate_harness.crank().unwrap();
            assert_eq!(
                handle.reopen_count.load(std::sync::atomic::Ordering::Acquire),
                0,
                "R4-3 regression: rate-change reopened early while 200ms delay was still in flight"
            );
        }
        std::thread::sleep(Duration::from_millis(120));
        rate_harness.crank().unwrap();
        assert_eq!(handle.reopen_count.load(std::sync::atomic::Ordering::Acquire), 1);
        assert_eq!(rate_shared.rate(), 44_100);
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    #[test]
    fn resume_while_device_opening_forwards_set_active_and_activates_on_ready() {
        // Exercises REAL Backend::Opening and PwBackend channel forwarding for R4-4.
        let (sink, cmd_rx, ready_tx) = PipeWireSink::test_opening_device(OutConfig::default());
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);

        // Pause then Resume while still in Backend::Opening must forward SetActive(true) (R4-4).
        harness.push_event(Event::Paused).unwrap();
        harness.push_event(Event::Resumed).unwrap();
        // Completing poll_open also ensures stream is active when unpaused.
        ready_tx.send(Ok(())).unwrap();
        harness.crank().unwrap();

        let cmds = crate::out::tests::drain_test_pw_cmds(cmd_rx);
        assert_eq!(
            cmds,
            vec![crate::pw::PwCmd::SetActive(true), crate::pw::PwCmd::SetActive(true)],
            "R4-4 regression: expected SetActive(true) from both Opening resume and Ready poll"
        );
    }

    #[test]
    fn negative_offset_with_short_first_buffers_after_seek_continues_without_gap() {
        // Offset -50ms with 20ms buffers after a flushing seek to P=1000ms must skip exactly
        // 50ms of source audio and start cleanly at P+50ms with zero silence gap (R5-1).
        let (sink, mut renderer) = PipeWireSink::capture(OutConfig::default());
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);
        harness.push_event(Event::Offset { by: -50_000_000 }).unwrap();

        // Seek to 1000ms (flushing SkippedTo sets presentation_point = 1000ms).
        harness.skip_to(Timestamp::from_millis(1000)).unwrap();

        // Push four 20ms (960-frame) buffers at 1000, 1020, 1040, 1060ms with distinct values:
        // buf0 (1000..1020): 0.2, buf1 (1020..1040): 0.4, buf2 (1040..1060): 0.6,
        // buf3 (1060..1080): 0.8.
        let levels = [0.2f32, 0.4, 0.6, 0.8];
        for (idx, level) in levels.iter().enumerate() {
            let bytes = encode_frames(&[[*level, *level]; 960]);
            let mut buf = harness.alloc(&bytes);
            buf.pts = Timestamp::from_millis(1000 + (idx as u64) * 20);
            buf.duration = Timestamp::from_millis(20);
            harness.push(buf).unwrap();
        }

        // First 50ms (2400 frames) are skipped -> remaining 30ms (1440 frames):
        // 10ms (480 frames) of buf2 (0.6) followed by 20ms (960 frames) of buf3 (0.8).
        let mut out = vec![0.0f32; 2000 * CHANNELS];
        let got = renderer.render(&mut out);
        assert_eq!(
            got, 1440,
            "R5-1 regression: expected 30ms (1440 frames) after -50ms offset on 80ms audio, got {got}"
        );
        let silence_frames = (0..got).filter(|&frame| out[frame * CHANNELS].abs() < 0.05).count();
        assert_eq!(
            silence_frames, 0,
            "R5-1 regression: negative offset with short post-seek buffers inserted {silence_frames} silence frames"
        );
        assert!(
            (out[100 * CHANNELS] - 0.6).abs() < 0.05,
            "R5-1 regression: expected 1050ms audio (0.6) at start, got {}",
            out[100 * CHANNELS]
        );
        assert!(
            (out[960 * CHANNELS] - 0.8).abs() < 0.05,
            "R5-1 regression: expected 1060ms audio (0.8) after buf2, got {}",
            out[960 * CHANNELS]
        );
    }

    #[test]
    fn skipped_to_after_gap_silence_push_preserves_exact_remaining_silence_and_audio() {
        // Use a small 50ms ring (2400 frames -> power-of-two capacity 4096 frames = 85.3ms) so a
        // 60ms gap fills the ring with silence before buf2 is written (B5-N4).
        let (sink, mut renderer) =
            PipeWireSink::capture(OutConfig { ring_secs: 0.05, follow_rate: true });
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);

        // Push 10ms (480 frames) of 0.3 at pts 0..10ms.
        let bytes_a = encode_frames(&[[0.3, 0.3]; 480]);
        let mut buf_a = harness.alloc(&bytes_a);
        buf_a.pts = Timestamp::ZERO;
        buf_a.duration = Timestamp::from_millis(10);
        harness.push(buf_a).unwrap();

        // Push 40ms (1920 frames) of 0.9 at pts 90..130ms -> 80ms (3840 frames) gap silence fills
        // the 85.3ms (4096-frame) ring completely before buf2 writes a single sample (480 + 3840 =
        // 4320 > 4096). Only drain_pending_silence advancing ring_tail moves tail past 10ms to
        // ~85.3ms (B5-N4).
        let bytes_b = encode_frames(&[[0.9, 0.9]; 1920]);
        let mut buf_b = harness.alloc(&bytes_b);
        buf_b.pts = Timestamp::from_millis(90);
        buf_b.duration = Timestamp::from_millis(40);
        harness.push(buf_b).unwrap();

        // Skip forward to 50ms: must stay in-ring (50ms < 85.3ms) and keep 40ms silence (50..90ms,
        // split across ring + pending_silence_frames) + 40ms buf2 = 80ms (3840 frames). Without
        // advancing ring_tail in drain_pending_silence, tail stays at 10ms and SkippedTo
        // flushes the whole ring (B5-N4).
        harness.skip_to(Timestamp::from_millis(50)).unwrap();
        let mut total = Vec::new();
        let mut chunk = vec![0.0f32; 480 * CHANNELS];
        for _ in 0..16 {
            let got = renderer.render(&mut chunk);
            for frame_idx in 0..got {
                total.push(chunk[frame_idx * CHANNELS]);
            }
            harness.crank().unwrap();
            if got == 0 && total.len() >= 3760 {
                break;
            }
        }
        assert!(
            (3760..=3920).contains(&total.len()),
            "B5-N4 regression: expected ~3840 frames (40ms silence + 40ms audio), got {}",
            total.len()
        );
        // First ~40ms (1920 frames) are gap silence, then buf2 (0.9) begins.
        assert!(total[100..1700].iter().all(|sample| sample.abs() < 0.05));
        assert!(
            (total[2200] - 0.9).abs() < 0.05,
            "B5-N4 regression: expected buf2 audio (0.9) after remaining gap silence, got {}",
            total[2200]
        );
    }

    #[test]
    fn in_ring_skipped_to_does_not_overdrop_when_consumer_advances_concurrently() {
        // Deterministic sequential guard for B4-N4 in sink.rs: pulls 100ms from the consumer
        // right between reading ring_frames and calling skip_to_keep_and_reset_clock.
        let (mut sink, renderer) = PipeWireSink::capture(OutConfig::default());
        let renderer = Arc::new(std::sync::Mutex::new(renderer));
        let hook_renderer = Arc::clone(&renderer);
        sink.set_before_in_ring_skip(move || {
            let mut pulled = vec![0.0f32; 4800 * CHANNELS];
            let got = hook_renderer.lock().unwrap().render(&mut pulled);
            assert_eq!(got, 4800);
        });
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);

        // Push 500ms (24000 frames) with distinct 100ms plateaus: 0.1, 0.3, 0.5, 0.7, 0.9.
        let mut frames = Vec::with_capacity(24_000);
        for idx in 0..24_000usize {
            let val = 0.1 + ((idx / 4800) as f32) * 0.2;
            frames.push([val, val]);
        }
        let bytes = encode_frames(&frames);
        let mut buf = harness.alloc(&bytes);
        buf.pts = Timestamp::ZERO;
        buf.duration = Timestamp::from_millis(500);
        harness.push(buf).unwrap();

        // Skip to 300ms while hook simulates concurrent 100ms RT consumer advance.
        // Tail-based skip_to_keep leaves 200ms ([300..500ms], starting at 0.7);
        // head-based skip_front would over-drop to 400ms (100ms left, starting at 0.9) (B4-N4).
        harness.skip_to(Timestamp::from_millis(300)).unwrap();
        let mut collected = Vec::new();
        let mut chunk = vec![0.0f32; 480 * CHANNELS];
        loop {
            let got = renderer.lock().unwrap().render(&mut chunk);
            if got == 0 {
                break;
            }
            for frame_idx in 0..got {
                collected.push(chunk[frame_idx * CHANNELS]);
            }
        }
        assert_eq!(
            collected.len(),
            9600,
            "B4-N4 regression: concurrent consumer advance caused over-drop (got {} frames)",
            collected.len()
        );
        assert!(
            (collected[1000] - 0.7).abs() < 0.05,
            "B4-N4 regression: expected 300ms plateau (0.7), got {}",
            collected[1000]
        );
    }

    #[test]
    fn a_step_back_of_700_ms_is_cut_and_the_sound_behind_it_goes_on_in_time() {
        let (sink, mut renderer) = PipeWireSink::capture(OutConfig::default());
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);
        let mut out = vec![0.0f32; 480 * CHANNELS];
        for ms in (0..1_000).step_by(10) {
            tone_at(&mut harness, 0.3, Timestamp::from_millis(ms));
            assert_eq!(renderer.render(&mut out), 480);
        }
        let mut heard = 0;
        for ms in (300..1_200).step_by(10) {
            tone_at(&mut harness, 0.9, Timestamp::from_millis(ms));
            heard += renderer.render(&mut out);
        }
        assert_eq!(heard, 200 * 48, "all but the 700 ms that were heard before");
    }

    #[test]
    fn partings_of_5_ms_add_up_until_they_are_filled() {
        let (sink, mut renderer) = PipeWireSink::capture(OutConfig::default());
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);
        let mut out = vec![0.0f32; 48_000 * CHANNELS];
        let mut frames = 0;
        for k in 0..100 {
            tone_at(&mut harness, 0.3, Timestamp::from_millis(15 * k));
            frames += renderer.render(&mut out);
        }
        let due = (99 * 15 + 10) * 48;
        assert!(frames <= due && due - frames <= 50 * 48, "{frames} frames of {due}");
    }

    #[test]
    fn a_clock_that_drifts_away_is_followed_and_one_that_jitters_is_not() {
        let play = |stamp_us: &dyn Fn(u64) -> u64| {
            let (sink, mut renderer) = PipeWireSink::capture(OutConfig::default());
            let mut harness = Harness::new(sink);
            fix_stereo_f32(&mut harness, 48_000);
            let mut out = vec![0.0f32; 48_000 * CHANNELS];
            let mut frames = 0;
            for k in 0..3_000 {
                tone_at(&mut harness, 0.3, Timestamp::from_nanos(stamp_us(k) * 1_000));
                frames += renderer.render(&mut out);
            }
            frames
        };
        let told = 3_000 * 480;
        for (name, us, more) in [("slow", 10_010, 1_440i64), ("fast", 9_990, -1_440)] {
            let off = play(&|k| k * us) as i64 - told - more;
            assert!(off.abs() <= 11 * 48, "{name} is {off} frames off");
        }
        let rounded = play(&|k| (k * 10_000 + 20_000) / 40_000 * 40_000);
        assert_eq!(rounded as i64, told, "stamps in steps of 40 ms");
        let jitter = play(&|k| 100_000 + k * 10_000 + k * 7_919 % 24_000 - 12_000);
        assert_eq!(jitter as i64, told, "stamps 12 ms off each way");
    }

    static TIMED_OFFERS: [OfferDesc; 1] = [OfferDesc::any(FAMILY)];
    static TIMED_PADS: [PadDesc; 1] = [PadDesc { name: "src", offers: &TIMED_OFFERS }];
    static TIMED_DESC: ElementDesc = ElementDesc {
        name: "test-timed-src",
        sinks: &[],
        srcs: &TIMED_PADS,
        props: &[],
        sched: SchedHint::Active,
        inputs: InputPolicy::None,
        latency: LatencyDesc::NONE,
        make_default: None,
        io: false,
        couplings: &[],
    };

    /// Puts out 20 ms of sound for each stamp, on a timeline that runs at `rate` from the start.
    struct Timed {
        rate: profluens_core::time::Rate,
        tones: Vec<(f32, Timestamp)>,
        sent: usize,
        over: Arc<std::sync::atomic::AtomicBool>,
    }

    impl Element for Timed {
        fn desc(&self) -> &'static ElementDesc {
            &TIMED_DESC
        }

        fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
            if self.sent == 0 {
                ctx.retime(Timestamp::ZERO, self.rate);
            }
            while let Some((value, pts)) = self.tones.get(self.sent) {
                let Ok(Some(mut buf)) = ctx.try_alloc_sized(960 * FRAME_BYTES) else {
                    return Ok(Flow::Ok);
                };
                let pcm = encode_frames(&[[*value, *value]; 960]);
                buf.memory.as_mut_full()[..pcm.len()].copy_from_slice(&pcm);
                buf.memory.set_len(pcm.len());
                buf.pts = *pts;
                ctx.out(profluens_core::id::SrcPad(0)).push(buf);
                self.sent += 1;
            }
            if self.over.load(std::sync::atomic::Ordering::Acquire) {
                return Ok(Flow::Eos);
            }
            ctx.wake_within(Duration::from_millis(1));
            Ok(Flow::Ok)
        }
    }

    /// `ms` of a tone from `from_ms` in stream time, stamped as a stretcher at `rate` does.
    fn stretched(value: f32, from_ms: u64, ms: u64, rate: (u64, u64)) -> Vec<(f32, Timestamp)> {
        let step = 20_000_000 * rate.0 / rate.1;
        let count = ms * 1_000_000 / step;
        (0..count).map(|k| (value, Timestamp(from_ms * 1_000_000 + k * step))).collect()
    }

    /// All that is heard, one value a frame. Once the first sound waits `then` is called, true
    /// from it says that it moved the ring.
    fn heard_at(
        rate: (u64, u64),
        tones: Vec<(f32, Timestamp)>,
        then: impl FnOnce(&profluens_core::command::Control) -> bool,
    ) -> Vec<f32> {
        use profluens_core::pipeline::Pipeline;
        use std::sync::atomic::{AtomicBool, Ordering};
        let over = Arc::new(AtomicBool::new(false));
        let first = tones.len().min(20) * 960 * CHANNELS;
        let (sink, mut renderer) = PipeWireSink::capture(OutConfig::default());
        let ring = Arc::clone(sink.out.ring());
        let mut pipeline = Pipeline::new();
        let rate = profluens_core::time::Rate::new(rate.0 as i64, rate.1 as i64).unwrap();
        let source = pipeline.add(Timed { rate, tones, sent: 0, over: Arc::clone(&over) });
        let sink = pipeline.add(sink);
        pipeline.link(source.src(profluens_core::id::SrcPad(0)), sink.sink(SinkPad(0))).unwrap();
        let control = pipeline.control();
        let run = std::thread::spawn(move || pipeline.run());
        while ring.len() < first && !run.is_finished() {
            std::thread::sleep(Duration::from_millis(1));
        }
        let flushed = ring.flush_gen();
        let moved = then(&control);
        while moved && ring.flush_gen() == flushed && !run.is_finished() {
            std::thread::sleep(Duration::from_millis(1));
        }
        over.store(true, Ordering::Release);
        let (mut heard, mut out) = (Vec::new(), vec![0.0f32; 480 * CHANNELS]);
        loop {
            let done = run.is_finished();
            let frames = renderer.render(&mut out);
            heard.extend(out[..frames * CHANNELS].iter().step_by(CHANNELS));
            if frames == 0 {
                if done {
                    break;
                }
                std::thread::sleep(Duration::from_micros(200));
            }
        }
        run.join().unwrap().unwrap();
        heard
    }

    fn count_of(heard: &[f32], value: f32) -> usize {
        heard.iter().filter(|sample| (**sample - value).abs() < 1e-3).count()
    }

    #[test]
    fn at_another_speed_no_silence_is_put_in_and_no_sound_is_cut() {
        for rate in [(3, 2), (1, 2), (2, 1), (21, 20)] {
            let tones = stretched(0.5, 0, 6_000, rate);
            let frames = tones.len() * 960;
            let heard = heard_at(rate, tones, |_| false);
            assert_eq!((heard.len(), count_of(&heard, 0.5)), (frames, frames), "at {rate:?}");
        }
    }

    #[test]
    fn a_pause_at_another_speed_is_as_long_as_the_picture_takes_for_it() {
        for (rate, silent) in [((2, 1), 2 * 48_000), ((1, 2), 8 * 48_000)] {
            let mut tones = stretched(0.5, 0, 1_000, rate);
            tones.extend(stretched(0.9, 5_000, 1_000, rate));
            let heard = heard_at(rate, tones, |_| false);
            assert_eq!(count_of(&heard, 0.0), silent, "at {rate:?}");
        }
    }

    #[test]
    fn a_skip_into_a_pause_at_speed_2_plays_the_rest_of_it() {
        use profluens_core::command::Request;
        let mut tones = stretched(0.5, 0, 800, (2, 1));
        tones.extend(stretched(0.9, 9_000, 2_000, (2, 1)));
        let heard = heard_at((2, 1), tones, |control| {
            control.append(Request::SkipTo { to_time: Timestamp::from_secs(5) }).is_ok()
        });
        let from = heard.iter().position(|sample| *sample > 0.8).unwrap();
        assert_eq!(count_of(&heard[..from], 0.0), 2 * 48_000, "4 s of the film");
    }

    #[test]
    fn a_skip_inside_the_ring_at_speed_2_keeps_the_sound_from_its_target_on() {
        use profluens_core::command::Request;
        let mut tones = stretched(0.5, 0, 400, (2, 1));
        tones.extend(stretched(0.9, 400, 400, (2, 1)));
        let heard = heard_at((2, 1), tones, |control| {
            control.append(Request::SkipTo { to_time: Timestamp::from_millis(500) }).is_ok()
        });
        assert_eq!(heard.len(), 150 * 48, "300 ms of the film are left");
        assert_eq!(count_of(&heard, 0.5), 0);
    }

    #[test]
    fn rate_offer_prefers_default_rate_instead_of_1hz() {
        assert_eq!(FIELDS[0].field, FIELD_RATE);
        assert!(
            matches!(FIELDS[0].preferred, Some(ValueDesc::Int(rate)) if rate == DEFAULT_RATE as i64),
            "R5-2 regression: sink rate range must prefer DEFAULT_RATE"
        );
    }

    #[test]
    fn unconstrained_source_linked_to_pipewire_sink_negotiates_default_rate() {
        use profluens_core::batch::Inputs;
        use profluens_core::ctx::Ctx;
        use profluens_core::element::{
            Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
        };
        use profluens_core::error::Error;
        use profluens_core::id::{SinkPad, SrcPad};
        use profluens_core::pipeline::Pipeline;

        // Exercise the real core format solver linking an unconstrained audio/raw source to
        // PipeWireSink and assert the negotiated rate is DEFAULT_RATE (48000), not 1 Hz (R5-2).
        static ANY_AUDIO: [OfferDesc; 1] = [OfferDesc::any("audio/raw")];
        static SRC_PADS: [PadDesc; 1] = [PadDesc { name: "src", offers: &ANY_AUDIO }];
        static SRC_DESC: ElementDesc = ElementDesc {
            name: "test-unconstrained-audio-src",
            sinks: &[],
            srcs: &SRC_PADS,
            props: &[],
            sched: SchedHint::Active,
            inputs: InputPolicy::None,
            latency: LatencyDesc::NONE,
            make_default: None,
            io: false,
            couplings: &[],
        };
        struct UnconstrainedSrc {
            sent: bool,
        }
        impl Element for UnconstrainedSrc {
            fn desc(&self) -> &'static ElementDesc {
                &SRC_DESC
            }
            fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
                if self.sent {
                    return Ok(Flow::Eos);
                }
                let Some(mut buf) = ctx.try_alloc_sized(8).ok().flatten() else {
                    return Ok(Flow::Ok);
                };
                self.sent = true;
                buf.memory.as_mut_full()[..8].fill(0);
                buf.memory.set_len(8);
                buf.pts = Timestamp::ZERO;
                ctx.out(SrcPad(0)).push(buf);
                Ok(Flow::Ok)
            }
        }

        let (sink, _renderer) = PipeWireSink::capture(OutConfig::default());
        let shared = Arc::clone(sink.shared());
        let mut pipeline = Pipeline::new();
        let src_id = pipeline.add(UnconstrainedSrc { sent: false });
        let sink_id = pipeline.add(sink);
        pipeline.link(src_id.src(SrcPad(0)), sink_id.sink(SinkPad(0))).unwrap();
        pipeline.run().unwrap();
        assert_eq!(
            shared.rate(),
            DEFAULT_RATE,
            "R5-2 regression: unconstrained source linked to PipeWireSink negotiated {} Hz",
            shared.rate()
        );
    }

    #[test]
    fn in_ring_forward_skip_with_positive_offset_continues_next_buffer_without_silence() {
        let (sink, mut renderer) = PipeWireSink::capture(OutConfig::default());
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);
        // Apply +20ms (960 frames) positive audio offset (B4-N1).
        harness.push_event(Event::Offset { by: 20_000_000 }).unwrap();

        // Buffer 1 has source pts 0..100ms, playing at presentation 20..120ms.
        let bytes_a = encode_frames(&[[0.5, 0.5]; 4800]);
        let mut buf_a = harness.alloc(&bytes_a);
        buf_a.pts = Timestamp::ZERO;
        buf_a.duration = Timestamp::from_millis(100);
        harness.push(buf_a).unwrap();

        // In-ring forward skip to 110ms keeps the last 10ms (480 frames) of Buffer 1.
        harness.skip_to(Timestamp::from_millis(110)).unwrap();

        // Buffer 2 continues at source pts 100..200ms (presentation 120..220ms).
        // Must not be trimmed against raw 110ms or gap-filled with silence (B4-N1).
        let bytes_b = encode_frames(&[[0.8, 0.8]; 4800]);
        let mut buf_b = harness.alloc(&bytes_b);
        buf_b.pts = Timestamp::from_millis(100);
        buf_b.duration = Timestamp::from_millis(100);
        harness.push(buf_b).unwrap();

        let mut out = vec![0.0f32; 6000 * CHANNELS];
        let got = renderer.render(&mut out);
        assert_eq!(
            got, 5280,
            "B4-N1 regression: expected 10ms buf1 + 100ms buf2 = 5280 frames, got {got}"
        );
        let zero_frames = (10..got).filter(|&frame| out[frame * CHANNELS].abs() < 0.05).count();
        assert_eq!(
            zero_frames, 0,
            "B4-N1 regression: positive offset + in-ring skip inserted {zero_frames} silence frames"
        );
        assert!((out[100 * CHANNELS] - 0.5).abs() < 0.05);
        assert!((out[600 * CHANNELS] - 0.8).abs() < 0.05);
    }

    #[test]
    fn skipped_to_reanchors_clock_for_in_ring_zero_drop_and_flushing_skips() {
        let (sink, mut renderer) = PipeWireSink::capture(OutConfig::default());
        let shared = Arc::clone(sink.shared());
        let clock = sink.audio_clock();
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);

        // Prime 100ms of audio with 30ms output delay so clock reaches 70ms.
        shared.set_delay_ns(30_000_000);
        let bytes_prime = encode_frames(&[[0.4, 0.4]; 4800]);
        let mut buf_prime = harness.alloc(&bytes_prime);
        buf_prime.pts = Timestamp::ZERO;
        buf_prime.duration = Timestamp::from_millis(100);
        harness.push(buf_prime).unwrap();
        let mut out_100 = vec![0.0f32; 4800 * CHANNELS];
        assert_eq!(renderer.render(&mut out_100), 4800);
        let floor_1 = clock.now().nanos().unwrap();
        assert!(floor_1 >= 70_000_000);

        // Case 1 covers in-ring forward skip dropping >0 frames (R2-8).
        let bytes_ring = encode_frames(&[[0.5, 0.5]; 4800]);
        let mut buf_ring = harness.alloc(&bytes_ring);
        buf_ring.pts = Timestamp::from_millis(100);
        buf_ring.duration = Timestamp::from_millis(100);
        harness.push(buf_ring).unwrap();
        harness.skip_to(Timestamp::from_millis(150)).unwrap();
        let floor_after_skip1 = clock.now().nanos().unwrap();
        assert!(floor_after_skip1 >= floor_1);
        assert!(
            clock.speaker_ns() <= floor_after_skip1.saturating_sub(25_000_000),
            "R2-8 regression: in-ring SkippedTo did not re-anchor played base (speaker={} vs floor={})",
            clock.speaker_ns(),
            floor_after_skip1
        );
        let mut out_20 = vec![0.0f32; 960 * CHANNELS];
        assert_eq!(renderer.render(&mut out_20), 960);
        assert_eq!(clock.now().nanos().unwrap(), floor_after_skip1);
        let mut out_30 = vec![0.0f32; 1440 * CHANNELS];
        assert_eq!(renderer.render(&mut out_30), 1440);
        let floor_2 = clock.now().nanos().unwrap();
        assert!(floor_2 > floor_after_skip1);

        // Case 2 covers in-ring skip at exact ring head dropping 0 frames (B4-N2).
        let mut buf_zero = harness.alloc(&bytes_ring);
        buf_zero.pts = Timestamp::from_millis(200);
        buf_zero.duration = Timestamp::from_millis(100);
        harness.push(buf_zero).unwrap();
        harness.skip_to(Timestamp::from_millis(200)).unwrap();
        let floor_after_skip2 = clock.now().nanos().unwrap();
        assert!(floor_after_skip2 >= floor_2);
        assert!(
            clock.speaker_ns() <= floor_after_skip2.saturating_sub(25_000_000),
            "B4-N2 regression: 0-frame in-ring SkippedTo did not re-anchor played base (speaker={} vs floor={})",
            clock.speaker_ns(),
            floor_after_skip2
        );
        assert_eq!(renderer.render(&mut out_20), 960);
        assert_eq!(clock.now().nanos().unwrap(), floor_after_skip2);
        let mut out_80 = vec![0.0f32; 3840 * CHANNELS];
        assert_eq!(renderer.render(&mut out_80), 3840);
        let floor_3 = clock.now().nanos().unwrap();
        assert!(floor_3 > floor_after_skip2);

        // Case 3 covers flushing SkippedTo past the ring (R2-8).
        harness.skip_to(Timestamp::from_secs(5)).unwrap();
        let floor_after_skip3 = clock.now().nanos().unwrap();
        assert!(floor_after_skip3 >= floor_3);
        assert!(
            clock.speaker_ns() <= floor_after_skip3.saturating_sub(25_000_000),
            "R2-8 regression: flushing SkippedTo did not re-anchor played base (speaker={} vs floor={})",
            clock.speaker_ns(),
            floor_after_skip3
        );
        let bytes_post = encode_frames(&[[0.7, 0.7]; 960]);
        let mut buf_post = harness.alloc(&bytes_post);
        buf_post.pts = Timestamp::from_secs(5);
        buf_post.duration = Timestamp::from_millis(20);
        harness.push(buf_post).unwrap();
        assert_eq!(renderer.render(&mut out_20), 960);
        assert_eq!(clock.now().nanos().unwrap(), floor_after_skip3);
    }

    #[test]
    fn reconnect_open_timeout_retries_via_backoff_instead_of_failing() {
        let (mut sink, handle) = PipeWireSink::mock_device(OutConfig::default());
        sink.set_reconnect_policy(2, Duration::from_millis(10));
        let shared = Arc::clone(sink.shared());
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);

        // Open initial stream cleanly so opened_rate is Some(48_000).
        let bytes = encode_frames(&[[0.4, 0.4]; 480]);
        let mut buf = harness.alloc(&bytes);
        buf.pts = Timestamp::ZERO;
        harness.push(buf).unwrap();

        // Force disconnect and make the first reconnect attempt time out in ensure_ready (D4-N3).
        handle.ready_gate.store(false, std::sync::atomic::Ordering::Release);
        handle.open_timeout.store(true, std::sync::atomic::Ordering::Release);
        shared.set_stream_state(StreamState::Disconnected);
        harness.crank().unwrap();
        std::thread::sleep(Duration::from_millis(15));
        // Enters Opening (Pending).
        harness.crank().unwrap();
        assert_eq!(handle.reopen_count.load(std::sync::atomic::Ordering::Acquire), 1);

        // Next crank hits ConnectTimeout inside ensure_ready and schedules retry #2 instead of
        // failing.
        harness
            .crank()
            .expect("D4-N3 regression: ensure_ready timeout failed sink instead of retrying");

        // Second attempt succeeds after backoff (20ms).
        handle.open_timeout.store(false, std::sync::atomic::Ordering::Release);
        handle.ready_gate.store(true, std::sync::atomic::Ordering::Release);
        std::thread::sleep(Duration::from_millis(30));
        harness.crank().unwrap();
        assert_eq!(handle.reopen_count.load(std::sync::atomic::Ordering::Acquire), 2);
        assert_eq!(shared.stream_state(), StreamState::Streaming);
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    #[test]
    #[ignore = "needs a PipeWire daemon"]
    fn d4_n3_live_pipewire_connect_timeout_retries_via_backoff_and_recovers() {
        if let Err(reason) = crate::out::tests::probe_live_pipewire_daemon() {
            crate::out::tests::require_or_skip_live_pipewire(
                "d4_n3_live_pipewire_connect_timeout_retries_via_backoff_and_recovers",
                &reason,
            );
            return;
        }
        let mut sink = PipeWireSink::new("pf-test-d4n3-live", OutConfig::default());
        sink.set_reconnect_policy(2, Duration::from_millis(50));
        let shared = Arc::clone(sink.shared());
        shared.set_muted(true);
        shared.set_volume(0.0);
        let mut harness = Harness::new(sink);
        fix_stereo_f32(&mut harness, 48_000);

        // 1. Open against the real PipeWire daemon until Streaming (sets opened_rate = 48kHz).
        let open_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < open_deadline && shared.stream_state() != StreamState::Streaming {
            harness.crank().unwrap();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(shared.stream_state(), StreamState::Streaming);
        let silence_bytes = encode_frames(&[[0.0, 0.0]; 480]);
        let mut first_buf = harness.alloc(&silence_bytes);
        first_buf.pts = Timestamp::ZERO;
        harness.push(first_buf).unwrap();

        // 2. Force disconnect and suppress ready_tx once for this stream so the real PwBackend hits
        //    CONNECT_TIMEOUT inside AudioOut::poll_opening (D4-N3, D8-N1).
        let _suppress_guard = crate::pw::suppress_ready_once_for(&shared);
        shared.set_stream_state(StreamState::Disconnected);

        let mut saw_timeout_err = false;
        let timeout_deadline = Instant::now() + crate::pw::CONNECT_TIMEOUT + Duration::from_secs(2);
        while Instant::now() < timeout_deadline {
            harness
                .crank()
                .expect("D4-N3 regression: live CONNECT_TIMEOUT failed sink instead of retrying");
            if shared.stream_error().as_deref().is_some_and(|msg| msg.contains("timed out")) {
                saw_timeout_err = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(saw_timeout_err, "D4-N3 test setup did not reach real CONNECT_TIMEOUT");

        // 3. Second reconnect attempt recovers cleanly against the real PipeWire daemon.
        let recover_deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < recover_deadline && shared.stream_state() != StreamState::Streaming {
            harness
                .crank()
                .expect("D4-N3 regression: sink failed while recovering after CONNECT_TIMEOUT");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            shared.stream_state(),
            StreamState::Streaming,
            "D4-N3 regression: live PipeWireSink did not recover to Streaming after CONNECT_TIMEOUT"
        );
    }
}
