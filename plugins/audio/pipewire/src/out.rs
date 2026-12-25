//! Real-time audio renderer, shared atomics, device lifecycle, and master AudioClock.

use core::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
#[cfg(all(target_os = "linux", feature = "pipewire"))]
use std::sync::mpsc;
use std::time::{Duration, Instant};

use profluens_core::clock::{Clock, Nap};
use profluens_core::time::Timestamp;

#[cfg(all(test, target_os = "linux", feature = "pipewire"))]
use crate::pw::PwCmd;
#[cfg(all(target_os = "linux", feature = "pipewire"))]
use crate::pw::{CONNECT_TIMEOUT, PwBackend, PwStage, ReadyRx, SpawnResult};
use crate::ring::{self, Consumer, Producer, Ring};

pub const DEFAULT_RATE: u32 = 48_000;
pub const MAX_RATE: u32 = 192_000;
pub const CHANNELS: usize = 2;
const RAMP_SECS: f32 = 0.005;
const DECLICK_FRAMES: usize = 64;
const SCRATCH_FRAMES: usize = 8192;
const MIN_INTERP_NS: u64 = 5_000_000;
const MAX_INTERP_NS: u64 = 100_000_000;
const NS_PER_SEC: u128 = 1_000_000_000;
// The clock jumps ahead with no signal when the device delay drops, a wait sees it this late.
const MAX_NAP_NS: u64 = 100_000_000;
const EPOCH_SHIFT: u32 = 48;
const AWAITING_POST_FLUSH_BIT: u64 = 1u64 << 47;
const FRAMES_MASK: u64 = AWAITING_POST_FLUSH_BIT - 1;

#[cfg(test)]
type RtTestHook = Box<dyn FnOnce()>;

#[cfg(test)]
static ACTIVE_OUT_RT_HOOKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
std::thread_local! {
    static BEFORE_SILENT_DECAY_STORE_HOOK: std::cell::RefCell<Option<RtTestHook>> =
        const { std::cell::RefCell::new(None) };
    static AFTER_FRAME_CAS_HOOK: std::cell::RefCell<Option<RtTestHook>> =
        const { std::cell::RefCell::new(None) };
    static AFTER_RENDER_CHUNK_HOOK: std::cell::RefCell<Option<RtTestHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn install_rt_hook(
    key: &'static std::thread::LocalKey<std::cell::RefCell<Option<RtTestHook>>>,
    hook: RtTestHook,
) {
    let had_prev = key.with(|slot| slot.borrow_mut().replace(hook).is_some());
    if !had_prev {
        ACTIVE_OUT_RT_HOOKS.fetch_add(1, Ordering::Release);
    }
}

#[cfg(test)]
fn take_and_run_rt_hook(
    key: &'static std::thread::LocalKey<std::cell::RefCell<Option<RtTestHook>>>,
) {
    if ACTIVE_OUT_RT_HOOKS.load(Ordering::Acquire) == 0 {
        return;
    }
    crate::rt_guard::without_rt_guard(|| {
        let maybe_hook = key.with(|slot| slot.borrow_mut().take());
        if let Some(hook) = maybe_hook {
            ACTIVE_OUT_RT_HOOKS.fetch_sub(1, Ordering::Release);
            hook();
        }
    });
}

#[cfg(all(test, target_os = "linux", feature = "pipewire"))]
pub(crate) fn set_after_render_chunk_hook(hook: RtTestHook) {
    install_rt_hook(&AFTER_RENDER_CHUNK_HOOK, hook);
}

#[cfg(test)]
fn run_before_silent_decay_store_hook() {
    take_and_run_rt_hook(&BEFORE_SILENT_DECAY_STORE_HOOK);
}

#[cfg(test)]
fn run_after_frame_cas_hook() {
    take_and_run_rt_hook(&AFTER_FRAME_CAS_HOOK);
}

#[cfg(test)]
fn run_after_render_chunk_hook() {
    take_and_run_rt_hook(&AFTER_RENDER_CHUNK_HOOK);
}

#[derive(Debug)]
pub enum OutError {
    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    PipeWire {
        stage: PwStage,
        source: pipewire::Error,
    },
    Params(&'static str),
    StreamError(String),
    ConnectTimeout,
    UnsupportedRate(u32),
    NoBackend,
    BackendFailed(String),
    ThreadSpawn(std::io::Error),
    DeviceThreadExited {
        rate: u32,
    },
}

impl fmt::Display for OutError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(all(target_os = "linux", feature = "pipewire"))]
            Self::PipeWire { stage, source } => {
                write!(formatter, "pipewire {stage:?} failed ({source})")
            }
            Self::Params(detail) => write!(formatter, "pipewire params failed ({detail})"),
            Self::StreamError(detail) => write!(formatter, "pipewire stream error ({detail})"),
            Self::ConnectTimeout => write!(formatter, "pipewire stream connect timed out"),
            Self::UnsupportedRate(rate) => write!(formatter, "unsupported audio rate {rate} Hz"),
            Self::NoBackend => write!(formatter, "no audio backend on this platform"),
            Self::BackendFailed(detail) => write!(formatter, "audio backend failed ({detail})"),
            Self::ThreadSpawn(err) => write!(formatter, "audio thread spawn failed ({err})"),
            Self::DeviceThreadExited { rate } => {
                write!(formatter, "audio thread exited opening {rate} Hz")
            }
        }
    }
}

impl std::error::Error for OutError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            #[cfg(all(target_os = "linux", feature = "pipewire"))]
            Self::PipeWire { source, .. } => Some(source),
            Self::ThreadSpawn(err) => Some(err),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum StreamState {
    Disconnected = 0,
    Connecting = 1,
    Streaming = 2,
    Paused = 3,
    Failed = 4,
}

impl StreamState {
    fn from_u8(raw: u8) -> Self {
        match raw {
            1 => Self::Connecting,
            2 => Self::Streaming,
            3 => Self::Paused,
            4 => Self::Failed,
            _ => Self::Disconnected,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OutConfig {
    pub ring_secs: f32,
    pub follow_rate: bool,
}

impl Default for OutConfig {
    fn default() -> Self {
        Self { ring_secs: 0.5, follow_rate: true }
    }
}

pub struct OutShared {
    rate_gen: AtomicU64,
    rate: AtomicU32,
    played_ns_base: AtomicU64,
    frames_at_rate: AtomicU64,
    total_rendered_frames: AtomicU64,
    backend_gen: AtomicU64,
    volume_bits: AtomicU32,
    muted: AtomicBool,
    paused: AtomicBool,
    pause_ramp_done: AtomicBool,
    pending_deactivate: AtomicBool,
    delay_ns: AtomicU64,
    underruns: AtomicU64,
    stream_state: AtomicU8,
    epoch: Instant,
    last_tick_ns: AtomicU64,
    last_period_ns: AtomicU64,
    eos_free_run: AtomicBool,
    free_run_base_ns: AtomicU64,
    free_run_wall_ns: AtomicU64,
    #[cfg(test)]
    frozen_elapsed_ns: AtomicU64,
    #[cfg(test)]
    silent_recheck_hits: AtomicU64,
    #[cfg(test)]
    audio_recheck_hits: AtomicU64,
    #[cfg(test)]
    route: crate::rt_guard::CheckedMutex<Option<(String, String)>>,
    #[cfg(not(test))]
    route: std::sync::Mutex<Option<(String, String)>>,
    #[cfg(test)]
    stream_error: crate::rt_guard::CheckedMutex<Option<String>>,
    #[cfg(not(test))]
    stream_error: std::sync::Mutex<Option<String>>,
}

impl OutShared {
    #[allow(clippy::disallowed_methods)]
    fn new(rate: u32) -> Self {
        Self {
            rate_gen: AtomicU64::new(0),
            rate: AtomicU32::new(rate.max(1)),
            played_ns_base: AtomicU64::new(0),
            frames_at_rate: AtomicU64::new(0),
            total_rendered_frames: AtomicU64::new(0),
            backend_gen: AtomicU64::new(0),
            volume_bits: AtomicU32::new(1.0f32.to_bits()),
            muted: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            pause_ramp_done: AtomicBool::new(true),
            pending_deactivate: AtomicBool::new(false),
            delay_ns: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            stream_state: AtomicU8::new(StreamState::Disconnected as u8),
            epoch: Instant::now(),
            last_tick_ns: AtomicU64::new(0),
            last_period_ns: AtomicU64::new(20_000_000),
            eos_free_run: AtomicBool::new(false),
            free_run_base_ns: AtomicU64::new(0),
            free_run_wall_ns: AtomicU64::new(0),
            #[cfg(test)]
            frozen_elapsed_ns: AtomicU64::new(0),
            #[cfg(test)]
            silent_recheck_hits: AtomicU64::new(0),
            #[cfg(test)]
            audio_recheck_hits: AtomicU64::new(0),
            #[cfg(test)]
            route: crate::rt_guard::CheckedMutex::new(None, "OutShared::route"),
            #[cfg(not(test))]
            route: std::sync::Mutex::new(None),
            #[cfg(test)]
            stream_error: crate::rt_guard::CheckedMutex::new(None, "OutShared::stream_error"),
            #[cfg(not(test))]
            stream_error: std::sync::Mutex::new(None),
        }
    }

    #[allow(clippy::disallowed_methods)]
    fn elapsed_ns(&self) -> u64 {
        #[cfg(test)]
        {
            let frozen = self.frozen_elapsed_ns.load(Ordering::Relaxed);
            if frozen != 0 {
                return frozen;
            }
        }
        u64::try_from(self.epoch.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    #[cfg(test)]
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn freeze_elapsed_ns_for_test(&self) {
        let now_ns = u64::try_from(self.epoch.elapsed().as_nanos()).unwrap_or(u64::MAX).max(1);
        self.frozen_elapsed_ns.store(now_ns, Ordering::Relaxed);
    }

    pub fn rate(&self) -> u32 {
        self.rate.load(Ordering::Acquire)
    }

    pub fn flush_epoch(&self) -> u16 {
        (self.frames_at_rate.load(Ordering::Acquire) >> EPOCH_SHIFT) as u16
    }

    #[cfg(test)]
    pub(crate) fn awaiting_post_flush_audio(&self) -> bool {
        (self.frames_at_rate.load(Ordering::Acquire) & AWAITING_POST_FLUSH_BIT) != 0
    }

    #[cfg(test)]
    fn set_flush_epoch(&self, epoch: u16) {
        let mut current = self.frames_at_rate.load(Ordering::Acquire);
        loop {
            let low_bits = current & (AWAITING_POST_FLUSH_BIT | FRAMES_MASK);
            let next = (u64::from(epoch) << EPOCH_SHIFT) | low_bits;
            match self.frames_at_rate.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(observed) => current = observed,
            }
        }
    }

    fn swap_frames_preserving_epoch(&self) -> u64 {
        let mut current = self.frames_at_rate.load(Ordering::Acquire);
        loop {
            let next = current & !FRAMES_MASK;
            match self.frames_at_rate.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return current & FRAMES_MASK,
                Err(observed) => current = observed,
            }
        }
    }

    pub fn change_rate(&self, new_rate: u32) {
        self.rebase_played_for_rate(new_rate);
    }

    /// Re-anchors `played_ns_base` to `new_rate` without subtracting delay (R2-6, D-N5).
    fn rebase_played_for_rate(&self, new_rate: u32) {
        let clamped_rate = new_rate.max(1);
        let old_rate = self.rate.load(Ordering::Relaxed);
        if old_rate == clamped_rate {
            return;
        }
        self.rate_gen.fetch_add(1, Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::Release);
        let old_base = self.played_ns_base.load(Ordering::Relaxed);
        let old_frames = self.swap_frames_preserving_epoch();
        let segment_ns =
            u64::try_from(u128::from(old_frames) * NS_PER_SEC / u128::from(old_rate.max(1)))
                .unwrap_or(u64::MAX);
        let total_ns = old_base.saturating_add(segment_ns);
        self.played_ns_base.store(total_ns, Ordering::Relaxed);
        self.rate.store(clamped_rate, Ordering::Relaxed);
        self.last_tick_ns.store(0, Ordering::Relaxed);
        self.rate_gen.fetch_add(1, Ordering::Release);
    }

    fn advance_played_base_to(&self, min_played_ns: u64) {
        self.rate_gen.fetch_add(1, Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::Release);
        let old_rate = self.rate.load(Ordering::Relaxed).max(1);
        let old_base = self.played_ns_base.load(Ordering::Relaxed);
        let old_frames = self.swap_frames_preserving_epoch();
        let segment_ns = u64::try_from(u128::from(old_frames) * NS_PER_SEC / u128::from(old_rate))
            .unwrap_or(u64::MAX);
        let current = old_base.saturating_add(segment_ns);
        self.played_ns_base.store(current.max(min_played_ns), Ordering::Relaxed);
        self.last_tick_ns.store(0, Ordering::Relaxed);
        self.rate_gen.fetch_add(1, Ordering::Release);
    }

    /// Resets `played_ns_base` to `clock_now_ns` after a flush so `speaker_ns = C - delay`
    /// and new audio reaches the speaker at `C` without lagging video by output latency (R2-8).
    /// Packs the post-flush suppression bit into `frames_at_rate` with `target_epoch` so stale
    /// pre-flush callbacks cannot clear it or add stale frames (R4-5, B4-N4, B5-N2, B5-N3).
    pub(crate) fn reset_played_base_to_epoch(&self, clock_now_ns: u64, target_epoch: u16) {
        self.rate_gen.fetch_add(1, Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::Release);
        let next = (u64::from(target_epoch) << EPOCH_SHIFT) | AWAITING_POST_FLUSH_BIT;
        self.frames_at_rate.store(next, Ordering::Release);
        // Pair with the SeqCst fence before the RT post-store reload so x86 store buffering cannot
        // let a stale tick survive a concurrent flush reset (B7-N1).
        std::sync::atomic::fence(Ordering::SeqCst);
        self.played_ns_base.store(clock_now_ns, Ordering::Relaxed);
        self.last_tick_ns.store(0, Ordering::Release);
        self.rate_gen.fetch_add(1, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn reset_played_base_to(&self, clock_now_ns: u64) {
        let next_epoch = self.flush_epoch().wrapping_add(1);
        self.reset_played_base_to_epoch(clock_now_ns, next_epoch);
    }

    fn snapshot_played_ns(&self) -> u64 {
        loop {
            let gen_before = self.rate_gen.load(Ordering::Acquire);
            if gen_before & 1 == 1 {
                std::hint::spin_loop();
                continue;
            }
            let base = self.played_ns_base.load(Ordering::Relaxed);
            let frames = self.frames_at_rate.load(Ordering::Acquire) & FRAMES_MASK;
            let rate = self.rate.load(Ordering::Relaxed).max(1);
            std::sync::atomic::fence(Ordering::Acquire);
            let gen_after = self.rate_gen.load(Ordering::Relaxed);
            if gen_before == gen_after {
                let delta = u64::try_from(u128::from(frames) * NS_PER_SEC / u128::from(rate))
                    .unwrap_or(u64::MAX);
                return base.saturating_add(delta);
            }
            std::hint::spin_loop();
        }
    }

    #[cfg(test)]
    pub(crate) fn note_rendered_with_delay(
        &self,
        rendered_frames: usize,
        quantum_frames: usize,
        rate: u32,
        delay_ns: Option<u64>,
    ) {
        self.note_rendered_with_delay_at_epoch(
            None,
            rendered_frames,
            quantum_frames,
            rate,
            delay_ns,
        );
    }

    #[cfg_attr(not(any(test, all(target_os = "linux", feature = "pipewire"))), allow(dead_code))]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn note_rendered_for(
        &self,
        backend_gen: u64,
        epoch_before: u16,
        rendered_frames: usize,
        quantum_frames: usize,
        first_frame_offset: usize,
        rate: u32,
        delay_ns: Option<u64>,
    ) {
        if !self.is_current_backend(backend_gen) {
            return;
        }
        self.note_rendered_with_offset_at_epoch(
            Some(epoch_before),
            rendered_frames,
            quantum_frames,
            first_frame_offset,
            rate,
            delay_ns,
        );
    }

    pub(crate) fn note_rendered_with_delay_at_epoch(
        &self,
        expected_epoch: Option<u16>,
        rendered_frames: usize,
        quantum_frames: usize,
        rate: u32,
        delay_ns: Option<u64>,
    ) {
        self.note_rendered_with_offset_at_epoch(
            expected_epoch,
            rendered_frames,
            quantum_frames,
            0,
            rate,
            delay_ns,
        );
    }

    fn note_silent_quantum_at_epoch(
        &self,
        expected_epoch: Option<u16>,
        quantum_frames: usize,
        rate_u128: u128,
        delay_ns: Option<u64>,
    ) {
        let word = self.frames_at_rate.load(Ordering::Acquire);
        // Suppress delay decay and tick stamping in the post-flush gap until new audio
        // renders at the matching epoch so the clock never leads (R4-5, B5-N2).
        if (word & AWAITING_POST_FLUSH_BIT) != 0 {
            return;
        }
        let cur_epoch = (word >> EPOCH_SHIFT) as u16;
        if let Some(epoch) = expected_epoch
            && cur_epoch != epoch
        {
            return;
        }
        // During drain/silence callbacks decay queued delay so speaker_ns drains smoothly
        // instead of stalling and jumping on reopen or EOS free-run (D-N4).
        if !self.paused() && quantum_frames > 0 {
            let prev_delay = self.delay_ns.load(Ordering::Acquire);
            if prev_delay > 0 {
                let quantum_ns =
                    u64::try_from(u128::from(quantum_frames as u64) * NS_PER_SEC / rate_u128)
                        .unwrap_or(u64::MAX);
                let mut decayed = prev_delay.saturating_sub(quantum_ns);
                if let Some(reported) = delay_ns {
                    decayed = decayed.min(reported);
                }
                #[cfg(test)]
                run_before_silent_decay_store_hook();
                self.delay_ns.store(decayed, Ordering::Release);
                let period_ns = quantum_ns.clamp(MIN_INTERP_NS, MAX_INTERP_NS);
                self.last_period_ns.store(period_ns, Ordering::Relaxed);
                let elapsed = self.elapsed_ns().max(1);
                self.last_tick_ns.store(elapsed, Ordering::Release);
                // Fence store-then-load against reset_played_base_to_epoch (B6-N2, B7-N1).
                std::sync::atomic::fence(Ordering::SeqCst);
                let post_word = self.frames_at_rate.load(Ordering::Acquire);
                if (post_word & AWAITING_POST_FLUSH_BIT) != 0
                    || ((post_word >> EPOCH_SHIFT) as u16) != cur_epoch
                {
                    #[cfg(test)]
                    self.silent_recheck_hits.fetch_add(1, Ordering::Relaxed);
                    self.last_tick_ns.store(0, Ordering::Release);
                    let _ = self.delay_ns.compare_exchange(
                        decayed,
                        prev_delay,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    );
                }
            }
        } else if let Some(delay) = delay_ns {
            self.delay_ns.store(delay, Ordering::Release);
        }
    }

    pub(crate) fn note_rendered_with_offset_at_epoch(
        &self,
        expected_epoch: Option<u16>,
        rendered_frames: usize,
        quantum_frames: usize,
        first_frame_offset: usize,
        rate: u32,
        delay_ns: Option<u64>,
    ) {
        let rate_u128 = u128::from(rate.max(1));
        if rendered_frames == 0 {
            self.note_silent_quantum_at_epoch(expected_epoch, quantum_frames, rate_u128, delay_ns);
            return;
        }
        if let Some(epoch) = expected_epoch
            && ((self.frames_at_rate.load(Ordering::Acquire) >> EPOCH_SHIFT) as u16) != epoch
        {
            return;
        }
        // Publish updated delay (excluding only silence trailing AFTER the counted frames) before
        // advancing rendered frames so speaker_ns never leads after multi-chunk restarts (D-N4,
        // B7-N3).
        if let Some(delay) = delay_ns {
            let tail_silence =
                quantum_frames.saturating_sub(first_frame_offset.saturating_add(rendered_frames));
            let tail_ns = u64::try_from(u128::from(tail_silence as u64) * NS_PER_SEC / rate_u128)
                .unwrap_or(u64::MAX);
            self.delay_ns.store(delay.saturating_sub(tail_ns), Ordering::Release);
        }
        let count = rendered_frames as u64;
        let mut current = self.frames_at_rate.load(Ordering::Acquire);
        loop {
            let cur_epoch = (current >> EPOCH_SHIFT) as u16;
            if let Some(epoch) = expected_epoch
                && cur_epoch != epoch
            {
                return;
            }
            let frames = current & FRAMES_MASK;
            // Clear AWAITING_POST_FLUSH_BIT atomically in the same epoch-checked CAS (B5-N2).
            let next = (u64::from(cur_epoch) << EPOCH_SHIFT)
                | frames.saturating_add(count).min(FRAMES_MASK);
            match self.frames_at_rate.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(observed) => current = observed,
            }
        }
        #[cfg(test)]
        run_after_frame_cas_hook();
        self.total_rendered_frames.fetch_add(count, Ordering::AcqRel);
        let period_ns = u64::try_from(u128::from(count) * NS_PER_SEC / rate_u128)
            .unwrap_or(MAX_INTERP_NS)
            .clamp(MIN_INTERP_NS, MAX_INTERP_NS);
        self.last_period_ns.store(period_ns, Ordering::Relaxed);
        let elapsed = self.elapsed_ns().max(1);
        self.last_tick_ns.store(elapsed, Ordering::Release);
        // Fence store-then-load against reset_played_base_to_epoch (B6-N2, B7-N1).
        std::sync::atomic::fence(Ordering::SeqCst);
        let post_word = self.frames_at_rate.load(Ordering::Acquire);
        if (post_word & AWAITING_POST_FLUSH_BIT) != 0
            || expected_epoch.is_some_and(|epoch| ((post_word >> EPOCH_SHIFT) as u16) != epoch)
        {
            #[cfg(test)]
            self.audio_recheck_hits.fetch_add(1, Ordering::Relaxed);
            self.last_tick_ns.store(0, Ordering::Release);
        }
    }

    fn note_rendered(&self, epoch_before: u16, frames: usize, rate: u32) {
        self.note_rendered_with_delay_at_epoch(Some(epoch_before), frames, frames, rate, None);
    }

    pub fn set_volume(&self, volume: f32) {
        if volume.is_finite() {
            self.volume_bits.store(volume.clamp(0.0, 4.0).to_bits(), Ordering::Relaxed);
        }
    }

    pub fn volume(&self) -> f32 {
        f32::from_bits(self.volume_bits.load(Ordering::Relaxed))
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    pub fn muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    pub fn set_paused(&self, paused: bool) {
        // Clear pause_ramp_done before exposing paused=true so stale true cannot deactivate early
        // (D-N3).
        if paused {
            self.pause_ramp_done.store(false, Ordering::Release);
        } else {
            self.pending_deactivate.store(false, Ordering::Release);
        }
        let was_paused = self.paused.swap(paused, Ordering::AcqRel);
        if was_paused == paused {
            return;
        }
        // Reset interpolation anchor so pause duration never ratchets the clock.
        self.last_tick_ns.store(0, Ordering::Release);
        if self.eos_free_run.load(Ordering::Acquire) {
            if paused {
                let wall = self.free_run_wall_ns.swap(0, Ordering::AcqRel);
                if wall != 0 {
                    let delta = self.elapsed_ns().saturating_sub(wall);
                    let base = self.free_run_base_ns.load(Ordering::Acquire);
                    self.free_run_base_ns.store(base.saturating_add(delta), Ordering::Release);
                }
            } else {
                let elapsed = self.elapsed_ns().max(1);
                self.free_run_wall_ns.store(elapsed, Ordering::Release);
            }
        }
    }

    pub fn paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    pub(crate) fn request_pause_deactivate(&self) {
        self.pending_deactivate.store(true, Ordering::Release);
    }

    pub(crate) fn clear_pause_deactivate(&self) {
        self.pending_deactivate.store(false, Ordering::Release);
    }

    #[cfg(all(test, target_os = "linux", feature = "pipewire"))]
    pub(crate) fn pending_deactivate(&self) -> bool {
        self.pending_deactivate.load(Ordering::Acquire)
    }

    pub(crate) fn mark_pause_ramp_done(&self) {
        self.pause_ramp_done.store(true, Ordering::Release);
    }

    #[cfg_attr(not(any(test, all(target_os = "linux", feature = "pipewire"))), allow(dead_code))]
    pub(crate) fn should_signal_deactivate(&self) -> bool {
        self.paused.load(Ordering::Acquire)
            && self.pause_ramp_done.load(Ordering::Acquire)
            && self.pending_deactivate.load(Ordering::Acquire)
    }

    #[cfg_attr(not(any(test, all(target_os = "linux", feature = "pipewire"))), allow(dead_code))]
    pub(crate) fn take_pending_deactivate(&self) -> bool {
        if self.paused.load(Ordering::Acquire) && self.pause_ramp_done.load(Ordering::Acquire) {
            self.pending_deactivate.swap(false, Ordering::AcqRel)
        } else {
            false
        }
    }

    pub fn delay_ns(&self) -> u64 {
        self.delay_ns.load(Ordering::Acquire)
    }

    pub fn set_delay_ns(&self, delay_ns: u64) {
        self.delay_ns.store(delay_ns, Ordering::Release);
    }

    pub fn rendered_frames(&self) -> u64 {
        self.total_rendered_frames.load(Ordering::Acquire)
    }

    pub fn underruns(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }

    pub fn stream_state(&self) -> StreamState {
        StreamState::from_u8(self.stream_state.load(Ordering::Acquire))
    }

    pub fn set_stream_state(&self, state: StreamState) {
        // Keep Failed sticky so teardown Unconnected/Disconnected cannot hide an error (NF13).
        if state == StreamState::Disconnected && self.stream_state() == StreamState::Failed {
            return;
        }
        self.stream_state.store(state as u8, Ordering::Release);
    }

    /// Starts a new backend generation and resets stream state and error atomically (D4-N4).
    #[cfg_attr(not(any(test, all(target_os = "linux", feature = "pipewire"))), allow(dead_code))]
    pub(crate) fn begin_backend_gen(&self) -> u64 {
        #[cfg(test)]
        crate::rt_guard::assert_not_in_rt_callback("begin_backend_gen");
        let mut err_guard =
            self.stream_error.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let next = self.backend_gen.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        *err_guard = None;
        self.stream_state.store(StreamState::Connecting as u8, Ordering::Release);
        next
    }

    /// Invalidates the active backend generation so detached threads cannot mutate state (D4-N4).
    #[cfg_attr(not(all(target_os = "linux", feature = "pipewire")), allow(dead_code))]
    pub(crate) fn invalidate_backend_gen(&self) {
        #[cfg(test)]
        crate::rt_guard::assert_not_in_rt_callback("invalidate_backend_gen");
        let _err_guard = self.stream_error.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        self.backend_gen.fetch_add(1, Ordering::AcqRel);
    }

    #[cfg_attr(not(any(test, all(target_os = "linux", feature = "pipewire"))), allow(dead_code))]
    pub(crate) fn is_current_backend(&self, generation: u64) -> bool {
        self.backend_gen.load(Ordering::Acquire) == generation
    }

    #[cfg_attr(not(any(test, all(target_os = "linux", feature = "pipewire"))), allow(dead_code))]
    pub(crate) fn set_stream_state_for(&self, generation: u64, state: StreamState) {
        #[cfg(test)]
        crate::rt_guard::assert_not_in_rt_callback("set_stream_state_for");
        let _err_guard = self.stream_error.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self.is_current_backend(generation) {
            return;
        }
        self.set_stream_state(state);
    }

    #[cfg_attr(not(any(test, all(target_os = "linux", feature = "pipewire"))), allow(dead_code))]
    pub(crate) fn set_stream_error_for(&self, generation: u64, message: Option<String>) {
        #[cfg(test)]
        crate::rt_guard::assert_not_in_rt_callback("set_stream_error_for");
        let mut guard = self.stream_error.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self.is_current_backend(generation) {
            return;
        }
        *guard = message;
    }

    #[cfg_attr(not(any(test, all(target_os = "linux", feature = "pipewire"))), allow(dead_code))]
    pub(crate) fn set_route_for(&self, generation: u64, route: Option<(String, String)>) {
        #[cfg(test)]
        crate::rt_guard::assert_not_in_rt_callback("set_route_for");
        let mut guard = self.route.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self.is_current_backend(generation) {
            return;
        }
        *guard = route;
    }

    pub fn set_stream_error(&self, message: Option<String>) {
        #[cfg(test)]
        crate::rt_guard::assert_not_in_rt_callback("set_stream_error");
        *self.stream_error.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = message;
    }

    pub fn stream_error(&self) -> Option<String> {
        #[cfg(test)]
        crate::rt_guard::assert_not_in_rt_callback("stream_error");
        self.stream_error.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    pub fn enter_eos_free_run(&self, anchor: Timestamp) {
        let base_ns = anchor.nanos().unwrap_or(0);
        self.free_run_base_ns.store(base_ns, Ordering::Release);
        let wall = if self.paused() { 0 } else { self.elapsed_ns().max(1) };
        self.free_run_wall_ns.store(wall, Ordering::Release);
        self.eos_free_run.store(true, Ordering::Release);
    }

    pub fn clear_eos_free_run(&self) {
        let was_free_run = self.eos_free_run.swap(false, Ordering::AcqRel);
        let wall = self.free_run_wall_ns.swap(0, Ordering::AcqRel);
        if was_free_run {
            let base = self.free_run_base_ns.load(Ordering::Acquire);
            let free_run_now = if !self.paused() && wall != 0 {
                base.saturating_add(self.elapsed_ns().saturating_sub(wall))
            } else {
                base
            };
            // Fold free-run advance to free_run_now without adding delay_ns so audio does not lag
            // video by output latency after leaving free-run (NF5, R2-8).
            self.advance_played_base_to(free_run_now);
        } else {
            self.last_tick_ns.store(0, Ordering::Release);
        }
    }

    pub fn eos_free_run(&self) -> bool {
        self.eos_free_run.load(Ordering::Acquire)
    }

    pub fn set_route(&self, route: Option<(String, String)>) {
        #[cfg(test)]
        crate::rt_guard::assert_not_in_rt_callback("set_route");
        *self.route.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = route;
    }

    pub fn route(&self) -> Option<(String, String)> {
        #[cfg(test)]
        crate::rt_guard::assert_not_in_rt_callback("route");
        self.route.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    fn target_gain(&self) -> f32 {
        if self.muted() { 0.0 } else { self.volume() }
    }
}

pub struct AudioClock {
    shared: Arc<OutShared>,
    monotonic_floor_ns: AtomicU64,
}

impl AudioClock {
    pub fn new(shared: Arc<OutShared>) -> Self {
        Self { shared, monotonic_floor_ns: AtomicU64::new(0) }
    }

    pub fn speaker_ns(&self) -> u64 {
        self.shared.snapshot_played_ns().saturating_sub(self.shared.delay_ns())
    }
}

impl Clock for AudioClock {
    fn now(&self) -> Timestamp {
        let candidate = if self.shared.eos_free_run() {
            let base = self.shared.free_run_base_ns.load(Ordering::Acquire);
            if self.shared.paused() {
                base
            } else {
                let wall = self.shared.free_run_wall_ns.load(Ordering::Acquire);
                if wall == 0 {
                    base
                } else {
                    base.saturating_add(self.shared.elapsed_ns().saturating_sub(wall))
                }
            }
        } else {
            let base = self.speaker_ns();
            let interp = if self.shared.paused() {
                0
            } else {
                let tick = self.shared.last_tick_ns.load(Ordering::Acquire);
                if tick == 0 {
                    0
                } else {
                    let cap = self
                        .shared
                        .last_period_ns
                        .load(Ordering::Relaxed)
                        .clamp(MIN_INTERP_NS, MAX_INTERP_NS);
                    self.shared.elapsed_ns().saturating_sub(tick).min(cap)
                }
            };
            base.saturating_add(interp)
        };
        let clamped = candidate.min(Timestamp::MAX.0);
        let prev = self.monotonic_floor_ns.fetch_max(clamped, Ordering::AcqRel);
        Timestamp::from_nanos(prev.max(clamped))
    }

    fn nap(&self, deadline: Timestamp) -> Nap {
        let now_val = self.now().0;
        match deadline.0.saturating_sub(now_val) {
            0 => Nap::Due,
            left => Nap::Sleep(Duration::from_nanos(left.min(MAX_NAP_NS))),
        }
    }
}

pub struct Renderer {
    state: RenderState,
    scratch: Box<[f32]>,
}

struct RenderState {
    consumer: Consumer,
    shared: Arc<OutShared>,
    gain: f32,
    primed: bool,
    last_frame: [f32; CHANNELS],
    pause_ramp_left: usize,
    flush_fade_left: usize,
}

impl Renderer {
    #[allow(clippy::disallowed_methods)]
    pub fn new(consumer: Consumer, shared: Arc<OutShared>) -> Self {
        let gain = shared.target_gain();
        Self {
            state: RenderState {
                consumer,
                shared,
                gain,
                primed: false,
                last_frame: [0.0; CHANNELS],
                pause_ramp_left: 0,
                flush_fade_left: 0,
            },
            scratch: vec![0.0; SCRATCH_FRAMES * CHANNELS].into(),
        }
    }

    pub fn shared(&self) -> &Arc<OutShared> {
        &self.state.shared
    }

    fn attach(&mut self, consumer: Consumer) {
        self.state.consumer = consumer;
        self.state.primed = false;
    }

    pub fn render(&mut self, out: &mut [f32]) -> usize {
        self.state.render_for(None, out, true).0
    }

    #[cfg(test)]
    pub(crate) fn render_for(&mut self, backend_gen: u64, out: &mut [f32]) -> usize {
        self.state.render_for(Some(backend_gen), out, true).0
    }

    pub fn render_bytes(&mut self, out: &mut [u8]) -> usize {
        self.render_bytes_with_clock(None, out, true).byte_len
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    pub(crate) fn render_bytes_staged_for(
        &mut self,
        backend_gen: u64,
        out: &mut [u8],
    ) -> RenderedQuantum {
        self.render_bytes_with_clock(Some(backend_gen), out, false)
    }

    fn render_bytes_with_clock(
        &mut self,
        backend_gen: Option<u64>,
        out: &mut [u8],
        publish_clock: bool,
    ) -> RenderedQuantum {
        let stride = CHANNELS * 4;
        let len = out.len() - out.len() % stride;
        let mut total_frames = 0usize;
        let mut first_frame_offset = 0usize;
        let mut processed_frames = 0usize;
        let mut applied_epoch = 0u16;
        let mut has_chunk = false;
        for chunk in out[..len].chunks_mut(self.scratch.len() * 4) {
            let chunk_frames = chunk.len() / stride;
            let samples = &mut self.scratch[..chunk.len() / 4];
            let (frames, epoch) = self.state.render_for(backend_gen, samples, publish_clock);
            if has_chunk && epoch != applied_epoch {
                // Flush landed between chunks; credit only frames under the latest epoch and track
                // their offset inside the quantum for the delay model (B6-N3, B7-N3).
                total_frames = frames;
                first_frame_offset = processed_frames;
            } else {
                total_frames += frames;
            }
            applied_epoch = epoch;
            has_chunk = true;
            processed_frames += chunk_frames;
            for (bytes, sample) in chunk.as_chunks_mut::<4>().0.iter_mut().zip(samples.iter()) {
                *bytes = sample.to_ne_bytes();
            }
            #[cfg(test)]
            run_after_render_chunk_hook();
        }
        RenderedQuantum {
            byte_len: len,
            rendered_frames: total_frames,
            first_frame_offset,
            applied_epoch,
        }
    }
}

/// Summary of one rendered byte quantum including the start offset of the latest-epoch frames.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RenderedQuantum {
    pub(crate) byte_len: usize,
    pub(crate) rendered_frames: usize,
    pub(crate) first_frame_offset: usize,
    pub(crate) applied_epoch: u16,
}

impl RenderState {
    fn apply_flush_reset(&mut self, flushed: bool) {
        if flushed {
            self.primed = false;
            self.flush_fade_left = 0;
            if self.last_frame != [0.0; CHANNELS] {
                // Ramp in from zero after a flush without mixing an unheard pre-flush tail (D-N7).
                self.gain = 0.0;
                self.last_frame = [0.0; CHANNELS];
            }
        }
    }

    fn render_for(
        &mut self,
        backend_gen: Option<u64>,
        out: &mut [f32],
        publish_clock: bool,
    ) -> (usize, u16) {
        let len = out.len() - out.len() % CHANNELS;
        let out = &mut out[..len];
        if let Some(gen_id) = backend_gen
            && !self.shared.is_current_backend(gen_id)
        {
            out.fill(0.0);
            return (0, 0);
        }
        if self.shared.paused() {
            let (_, flushed, applied_gen) = self.consumer.take_flush_with_gen();
            self.apply_flush_reset(flushed);
            self.render_paused(out);
            return (0, applied_gen as u16);
        }
        let (got, flushed, applied_gen) = self.consumer.pull_with_gen(out);
        let applied_epoch = applied_gen as u16;
        self.apply_flush_reset(flushed);
        out[got..].fill(0.0);
        match (got == len, self.primed) {
            (true, _) => self.primed = true,
            (false, true) => {
                self.shared.underruns.fetch_add(1, Ordering::Relaxed);
                self.primed = false;
            }
            (false, false) => {}
        }
        let frames = got / CHANNELS;
        if frames > 0 {
            if publish_clock {
                let rate = self.shared.rate();
                self.shared.note_rendered(applied_epoch, frames, rate);
            }
            self.ramp(&mut out[..frames * CHANNELS]);
            let tail_base = (frames - 1) * CHANNELS;
            self.last_frame = [out[tail_base], out[tail_base + 1]];
            if self.last_frame != [0.0; CHANNELS] {
                self.pause_ramp_left = DECLICK_FRAMES;
            }
        } else {
            self.last_frame = [0.0; CHANNELS];
            self.pause_ramp_left = 0;
        }
        (frames, applied_epoch)
    }

    fn render_paused(&mut self, out: &mut [f32]) {
        self.gain = 0.0;
        if self.pause_ramp_left == 0 {
            out.fill(0.0);
            self.shared.mark_pause_ramp_done();
            return;
        }
        let total = out.len() / CHANNELS;
        let ramp_frames = total.min(self.pause_ramp_left);
        let denom = self.pause_ramp_left as f32;
        for (idx, frame) in
            out[..ramp_frames * CHANNELS].as_chunks_mut::<CHANNELS>().0.iter_mut().enumerate()
        {
            let scale = (self.pause_ramp_left - idx - 1) as f32 / denom;
            frame[0] = self.last_frame[0] * scale;
            frame[1] = self.last_frame[1] * scale;
        }
        out[ramp_frames * CHANNELS..].fill(0.0);
        self.pause_ramp_left -= ramp_frames;
        if self.pause_ramp_left == 0 {
            self.last_frame = [0.0; CHANNELS];
            self.shared.mark_pause_ramp_done();
        } else {
            let scale = self.pause_ramp_left as f32 / denom;
            self.last_frame[0] *= scale;
            self.last_frame[1] *= scale;
        }
    }

    fn ramp(&mut self, block: &mut [f32]) {
        let target = self.shared.target_gain();
        let frames = block.len() / CHANNELS;
        if frames == 0 || (self.gain == 1.0 && target == 1.0) {
            return;
        }
        let step = 1.0 / (RAMP_SECS * self.shared.rate().max(1) as f32);
        let most = step * frames as f32;
        let end = self.gain + (target - self.gain).clamp(-most, most);
        let delta = (end - self.gain) / frames as f32;
        let mut gain = self.gain;
        for frame in block.as_chunks_mut::<CHANNELS>().0 {
            for sample in frame.iter_mut() {
                *sample *= gain;
            }
            gain += delta;
        }
        self.gain = end;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OpenPoll {
    Ready,
    #[cfg_attr(not(any(test, all(target_os = "linux", feature = "pipewire"))), allow(dead_code))]
    Pending,
}

#[cfg(test)]
pub(crate) struct MockDeviceHandle {
    pub(crate) renderer: Arc<std::sync::Mutex<Renderer>>,
    pub(crate) reopen_count: Arc<AtomicU32>,
    pub(crate) ready_gate: Arc<AtomicBool>,
    pub(crate) reconnect_succeeds: Arc<AtomicBool>,
    pub(crate) open_timeout: Arc<AtomicBool>,
    pub(crate) active_cmds: Arc<std::sync::Mutex<Vec<bool>>>,
}

enum Backend {
    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    PipeWire(PwBackend),
    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    Opening {
        rate: u32,
        started_at: Instant,
        backend: PwBackend,
        ready_rx: ReadyRx,
    },
    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    Closing {
        target_rate: u32,
        started_at: Instant,
        backend: PwBackend,
    },
    #[cfg(test)]
    MockDevice {
        handle: MockDeviceHandle,
        opening: bool,
    },
    Pending(Renderer),
    Failed(Option<Renderer>),
    Capture,
}

pub struct AudioOut {
    stream_name: String,
    shared: Arc<OutShared>,
    clock: Arc<AudioClock>,
    producer: Producer,
    ring: Arc<Ring>,
    backend: Backend,
    config: OutConfig,
}

#[cfg(all(target_os = "linux", feature = "pipewire"))]
fn spawn_backend(stream_name: &str, renderer: Renderer, rate: u32) -> SpawnResult {
    PwBackend::spawn(stream_name, renderer, rate)
}

#[cfg(not(all(target_os = "linux", feature = "pipewire")))]
fn spawn_backend(
    _stream_name: &str,
    renderer: Renderer,
    _rate: u32,
) -> Result<Backend, (OutError, Option<Renderer>)> {
    Err((OutError::NoBackend, Some(renderer)))
}

fn ring_samples(config: &OutConfig, rate: u32) -> usize {
    (rate as f32 * config.ring_secs.max(0.05)) as usize * CHANNELS
}

impl AudioOut {
    #[allow(clippy::disallowed_methods)]
    pub fn device(stream_name: &str, config: OutConfig) -> Self {
        let (producer, consumer, ring) = ring::spsc(ring_samples(&config, DEFAULT_RATE));
        let shared = Arc::new(OutShared::new(DEFAULT_RATE));
        let clock = Arc::new(AudioClock::new(Arc::clone(&shared)));
        let renderer = Renderer::new(consumer, Arc::clone(&shared));
        Self {
            stream_name: stream_name.to_owned(),
            shared,
            clock,
            producer,
            ring,
            backend: Backend::Pending(renderer),
            config,
        }
    }

    #[allow(clippy::disallowed_methods)]
    pub fn capture(config: OutConfig) -> (Self, Renderer) {
        let (producer, consumer, ring) = ring::spsc(ring_samples(&config, DEFAULT_RATE));
        let shared = Arc::new(OutShared::new(DEFAULT_RATE));
        let clock = Arc::new(AudioClock::new(Arc::clone(&shared)));
        let renderer = Renderer::new(consumer, Arc::clone(&shared));
        let out = Self {
            stream_name: String::new(),
            shared,
            clock,
            producer,
            ring,
            backend: Backend::Capture,
            config,
        };
        (out, renderer)
    }

    #[cfg(test)]
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn mock_device(config: OutConfig) -> (Self, MockDeviceHandle) {
        let (producer, consumer, ring) = ring::spsc(ring_samples(&config, DEFAULT_RATE));
        let shared = Arc::new(OutShared::new(DEFAULT_RATE));
        shared.set_stream_state(StreamState::Streaming);
        let clock = Arc::new(AudioClock::new(Arc::clone(&shared)));
        let renderer =
            Arc::new(std::sync::Mutex::new(Renderer::new(consumer, Arc::clone(&shared))));
        let handle = MockDeviceHandle {
            renderer: Arc::clone(&renderer),
            reopen_count: Arc::new(AtomicU32::new(0)),
            ready_gate: Arc::new(AtomicBool::new(true)),
            reconnect_succeeds: Arc::new(AtomicBool::new(true)),
            open_timeout: Arc::new(AtomicBool::new(false)),
            active_cmds: Arc::new(std::sync::Mutex::new(Vec::new())),
        };
        let backend_handle = MockDeviceHandle {
            renderer,
            reopen_count: Arc::clone(&handle.reopen_count),
            ready_gate: Arc::clone(&handle.ready_gate),
            reconnect_succeeds: Arc::clone(&handle.reconnect_succeeds),
            open_timeout: Arc::clone(&handle.open_timeout),
            active_cmds: Arc::clone(&handle.active_cmds),
        };
        let out = Self {
            stream_name: String::from("mock-device"),
            shared,
            clock,
            producer,
            ring,
            backend: Backend::MockDevice { handle: backend_handle, opening: false },
            config,
        };
        (out, handle)
    }

    #[cfg(all(test, target_os = "linux", feature = "pipewire"))]
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn test_opening_device(
        config: OutConfig,
    ) -> (Self, pipewire::channel::Receiver<PwCmd>, mpsc::SyncSender<Result<(), OutError>>) {
        let (producer, _consumer, ring) = ring::spsc(ring_samples(&config, DEFAULT_RATE));
        let shared = Arc::new(OutShared::new(DEFAULT_RATE));
        let clock = Arc::new(AudioClock::new(Arc::clone(&shared)));
        let (cmd_tx, cmd_rx) = pipewire::channel::channel::<PwCmd>();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), OutError>>(1);
        let backend = Backend::Opening {
            rate: DEFAULT_RATE,
            started_at: Instant::now(),
            backend: PwBackend::from_test_channel(cmd_tx),
            ready_rx,
        };
        let out = Self {
            stream_name: String::from("test-opening"),
            shared,
            clock,
            producer,
            ring,
            backend,
            config,
        };
        (out, cmd_rx, ready_tx)
    }

    pub fn shared(&self) -> &Arc<OutShared> {
        &self.shared
    }

    pub fn clock(&self) -> Arc<AudioClock> {
        Arc::clone(&self.clock)
    }

    pub fn producer(&self) -> &Producer {
        &self.producer
    }

    pub fn ring(&self) -> &Arc<Ring> {
        &self.ring
    }

    pub fn config(&self) -> OutConfig {
        self.config
    }

    pub fn is_pipewire_active(&self) -> bool {
        #[cfg(all(target_os = "linux", feature = "pipewire"))]
        {
            if matches!(self.backend, Backend::PipeWire(_)) {
                return true;
            }
        }
        #[cfg(test)]
        {
            if matches!(self.backend, Backend::MockDevice { opening: false, .. }) {
                return true;
            }
        }
        false
    }

    pub fn is_opening(&self) -> bool {
        #[cfg(all(target_os = "linux", feature = "pipewire"))]
        {
            if matches!(self.backend, Backend::Opening { .. } | Backend::Closing { .. }) {
                return true;
            }
        }
        #[cfg(test)]
        {
            if matches!(self.backend, Backend::MockDevice { opening: true, .. }) {
                return true;
            }
        }
        false
    }

    pub fn can_reconnect(&self) -> bool {
        !matches!(self.backend, Backend::Capture)
    }

    pub fn request_pause_deactivate(&self) {
        self.shared.request_pause_deactivate();
    }

    pub fn set_stream_active(&self, active: bool) {
        if active {
            self.shared.clear_pause_deactivate();
        }
        #[cfg(all(target_os = "linux", feature = "pipewire"))]
        match &self.backend {
            Backend::PipeWire(pw_backend) | Backend::Opening { backend: pw_backend, .. } => {
                // Forward activation changes in Opening too so Resume during start_paused is not
                // dropped (R4-4).
                pw_backend.set_active(active);
            }
            _ => {}
        }
        #[cfg(test)]
        if let Backend::MockDevice { handle, .. } = &self.backend {
            handle.active_cmds.lock().unwrap_or_else(|err| err.into_inner()).push(active);
        }
        #[cfg(not(all(target_os = "linux", feature = "pipewire")))]
        let _ = active;
    }

    fn validate_rate(&self, rate: u32) -> Result<u32, OutError> {
        if self.config.follow_rate {
            if rate == 0 || rate > MAX_RATE {
                return Err(OutError::UnsupportedRate(rate));
            }
            Ok(rate)
        } else if rate == DEFAULT_RATE {
            Ok(DEFAULT_RATE)
        } else {
            Err(OutError::UnsupportedRate(rate))
        }
    }

    /// Starts opening or reopening the audio backend at `rate` without blocking the caller (R2-6).
    #[allow(clippy::disallowed_methods, clippy::too_many_lines)]
    pub(crate) fn begin_open(&mut self, rate: u32) -> Result<OpenPoll, OutError> {
        let target_rate = self.validate_rate(rate)?;
        let prev = std::mem::replace(&mut self.backend, Backend::Failed(None));
        match prev {
            Backend::Pending(mut renderer) => {
                if target_rate != self.shared.rate() {
                    self.resize_ring_for_rate(&mut renderer, target_rate);
                }
                self.start_backend_async(renderer, target_rate)
            }
            Backend::Failed(Some(mut renderer)) => {
                if target_rate != self.shared.rate() {
                    self.resize_ring_for_rate(&mut renderer, target_rate);
                }
                self.start_backend_async(renderer, target_rate)
            }
            Backend::Failed(None) => {
                // Rebuild a ring and renderer attached to this AudioOut's OutShared (PW-N7).
                let start = self.ring.tail();
                let flush_gen = self.ring.flush_gen();
                let (producer, consumer, ring) =
                    ring::spsc_at_gen(ring_samples(&self.config, target_rate), start, flush_gen);
                self.shared.change_rate(target_rate);
                self.ring = ring;
                self.producer = producer;
                let renderer = Renderer::new(consumer, Arc::clone(&self.shared));
                self.start_backend_async(renderer, target_rate)
            }
            Backend::Capture => {
                self.shared.change_rate(target_rate);
                self.backend = Backend::Capture;
                Ok(OpenPoll::Ready)
            }
            #[cfg(test)]
            Backend::MockDevice { handle, .. } => {
                if self.config.follow_rate && target_rate != self.shared.rate() {
                    self.shared.set_delay_ns(0);
                    {
                        let mut guard =
                            handle.renderer.lock().unwrap_or_else(|err| err.into_inner());
                        self.resize_ring_for_rate(&mut guard, target_rate);
                    }
                    handle.reopen_count.fetch_add(1, Ordering::AcqRel);
                    let ready = handle.ready_gate.load(Ordering::Acquire);
                    self.backend = Backend::MockDevice { handle, opening: !ready };
                    if ready { Ok(OpenPoll::Ready) } else { Ok(OpenPoll::Pending) }
                } else {
                    self.backend = Backend::MockDevice { handle, opening: false };
                    Ok(OpenPoll::Ready)
                }
            }
            #[cfg(all(target_os = "linux", feature = "pipewire"))]
            Backend::Closing { started_at, backend, .. } => {
                self.backend = Backend::Closing { target_rate, started_at, backend };
                self.poll_open()
            }
            #[cfg(all(target_os = "linux", feature = "pipewire"))]
            Backend::Opening { rate: opening_rate, started_at, mut backend, ready_rx } => {
                if opening_rate == target_rate {
                    self.backend =
                        Backend::Opening { rate: opening_rate, started_at, backend, ready_rx };
                    return self.poll_open();
                }
                backend.begin_stop();
                self.backend =
                    Backend::Closing { target_rate, started_at: Instant::now(), backend };
                self.poll_open()
            }
            #[cfg(all(target_os = "linux", feature = "pipewire"))]
            Backend::PipeWire(mut pw_backend) => {
                if self.config.follow_rate && target_rate != self.shared.rate() {
                    pw_backend.begin_stop();
                    self.backend = Backend::Closing {
                        target_rate,
                        started_at: Instant::now(),
                        backend: pw_backend,
                    };
                    self.poll_open()
                } else {
                    self.backend = Backend::PipeWire(pw_backend);
                    Ok(OpenPoll::Ready)
                }
            }
        }
    }

    /// Reconnects an active or failed device backend asynchronously with a fresh stream (PW-M2).
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn begin_reconnect(&mut self, rate: u32) -> Result<OpenPoll, OutError> {
        let target_rate = self.validate_rate(rate)?;
        let prev = std::mem::replace(&mut self.backend, Backend::Failed(None));
        match prev {
            Backend::Capture => {
                self.backend = Backend::Capture;
                Ok(OpenPoll::Ready)
            }
            #[cfg(test)]
            Backend::MockDevice { handle, .. } => {
                handle.reopen_count.fetch_add(1, Ordering::AcqRel);
                if !handle.reconnect_succeeds.load(Ordering::Acquire) {
                    let msg = String::from("mock device reconnect failed");
                    self.shared.set_stream_error(Some(msg.clone()));
                    self.shared.set_stream_state(StreamState::Failed);
                    self.backend = Backend::MockDevice { handle, opening: false };
                    return Err(OutError::StreamError(msg));
                }
                self.shared.set_stream_error(None);
                let ready = handle.ready_gate.load(Ordering::Acquire);
                self.shared.set_stream_state(if ready {
                    StreamState::Streaming
                } else {
                    StreamState::Connecting
                });
                self.backend = Backend::MockDevice { handle, opening: !ready };
                if ready { Ok(OpenPoll::Ready) } else { Ok(OpenPoll::Pending) }
            }
            #[cfg(all(target_os = "linux", feature = "pipewire"))]
            Backend::PipeWire(mut pw_backend) => {
                self.shared.set_stream_state(StreamState::Connecting);
                self.shared.set_stream_error(None);
                pw_backend.begin_stop();
                self.backend = Backend::Closing {
                    target_rate,
                    started_at: Instant::now(),
                    backend: pw_backend,
                };
                self.poll_open()
            }
            #[cfg(all(target_os = "linux", feature = "pipewire"))]
            Backend::Opening { mut backend, .. } => {
                self.shared.set_stream_state(StreamState::Connecting);
                self.shared.set_stream_error(None);
                backend.begin_stop();
                self.backend =
                    Backend::Closing { target_rate, started_at: Instant::now(), backend };
                self.poll_open()
            }
            #[cfg(all(target_os = "linux", feature = "pipewire"))]
            Backend::Closing { started_at, backend, .. } => {
                self.backend = Backend::Closing { target_rate, started_at, backend };
                self.poll_open()
            }
            other => {
                self.shared.set_stream_state(StreamState::Connecting);
                self.shared.set_stream_error(None);
                self.backend = other;
                self.begin_open(target_rate)
            }
        }
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    #[allow(clippy::disallowed_methods)]
    fn poll_closing(
        &mut self,
        target_rate: u32,
        started_at: Instant,
        mut backend: PwBackend,
    ) -> Result<OpenPoll, OutError> {
        if let Some(maybe_renderer) = backend.try_finish_stop() {
            self.shared.set_delay_ns(0);
            let mut renderer = if let Some(existing) = maybe_renderer {
                existing
            } else {
                let start = self.ring.tail();
                let flush_gen = self.ring.flush_gen();
                let (producer, consumer, ring) =
                    ring::spsc_at_gen(ring_samples(&self.config, target_rate), start, flush_gen);
                self.ring = ring;
                self.producer = producer;
                Renderer::new(consumer, Arc::clone(&self.shared))
            };
            if target_rate != self.shared.rate() {
                self.resize_ring_for_rate(&mut renderer, target_rate);
            }
            self.start_backend_async(renderer, target_rate)
        } else if started_at.elapsed() >= CONNECT_TIMEOUT {
            self.shared.invalidate_backend_gen();
            backend.detach();
            self.shared.set_stream_state(StreamState::Failed);
            self.shared.set_stream_error(Some(OutError::ConnectTimeout.to_string()));
            self.backend = Backend::Failed(None);
            Err(OutError::ConnectTimeout)
        } else {
            self.backend = Backend::Closing { target_rate, started_at, backend };
            Ok(OpenPoll::Pending)
        }
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    #[allow(clippy::disallowed_methods)]
    fn poll_opening(
        &mut self,
        rate: u32,
        started_at: Instant,
        mut backend: PwBackend,
        ready_rx: mpsc::Receiver<Result<(), OutError>>,
    ) -> Result<OpenPoll, OutError> {
        match ready_rx.try_recv() {
            Ok(Ok(())) => {
                // Ensure stream is active if app resumed while opening (R4-4).
                if !self.shared.paused() {
                    backend.set_active(true);
                }
                self.backend = Backend::PipeWire(backend);
                Ok(OpenPoll::Ready)
            }
            Ok(Err(err)) => {
                backend.begin_stop();
                let recovered = backend.try_finish_stop().flatten();
                if recovered.is_none() {
                    self.shared.invalidate_backend_gen();
                    backend.detach();
                }
                self.backend = Backend::Failed(recovered);
                Err(err)
            }
            Err(mpsc::TryRecvError::Empty) => {
                if started_at.elapsed() >= CONNECT_TIMEOUT {
                    self.shared.invalidate_backend_gen();
                    self.shared.set_stream_state(StreamState::Failed);
                    self.shared.set_stream_error(Some(OutError::ConnectTimeout.to_string()));
                    backend.begin_stop();
                    let recovered = backend.try_finish_stop().flatten();
                    if recovered.is_none() {
                        backend.detach();
                    }
                    self.backend = Backend::Failed(recovered);
                    Err(OutError::ConnectTimeout)
                } else {
                    self.backend = Backend::Opening { rate, started_at, backend, ready_rx };
                    Ok(OpenPoll::Pending)
                }
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                let recovered = backend.stop();
                self.backend = Backend::Failed(recovered);
                Err(OutError::DeviceThreadExited { rate })
            }
        }
    }

    /// Polls an in-flight asynchronous open or close without blocking the scheduler thread (R2-6).
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn poll_open(&mut self) -> Result<OpenPoll, OutError> {
        let prev = std::mem::replace(&mut self.backend, Backend::Failed(None));
        match prev {
            #[cfg(all(target_os = "linux", feature = "pipewire"))]
            Backend::Closing { target_rate, started_at, backend } => {
                self.poll_closing(target_rate, started_at, backend)
            }
            #[cfg(all(target_os = "linux", feature = "pipewire"))]
            Backend::Opening { rate, started_at, backend, ready_rx } => {
                self.poll_opening(rate, started_at, backend, ready_rx)
            }
            #[cfg(test)]
            Backend::MockDevice { handle, opening } => {
                if opening && handle.open_timeout.load(Ordering::Acquire) {
                    self.shared.set_stream_state(StreamState::Failed);
                    self.shared.set_stream_error(Some(OutError::ConnectTimeout.to_string()));
                    self.backend = Backend::MockDevice { handle, opening: false };
                    return Err(OutError::ConnectTimeout);
                }
                if !opening || handle.ready_gate.load(Ordering::Acquire) {
                    if opening {
                        self.shared.set_stream_state(StreamState::Streaming);
                        if !self.shared.paused() {
                            handle
                                .active_cmds
                                .lock()
                                .unwrap_or_else(|err| err.into_inner())
                                .push(true);
                        }
                    }
                    self.backend = Backend::MockDevice { handle, opening: false };
                    Ok(OpenPoll::Ready)
                } else {
                    self.backend = Backend::MockDevice { handle, opening: true };
                    Ok(OpenPoll::Pending)
                }
            }
            other => {
                self.backend = other;
                Ok(OpenPoll::Ready)
            }
        }
    }

    #[allow(clippy::disallowed_methods)]
    pub fn open(&mut self, rate: u32) -> Result<(), OutError> {
        match self.begin_open(rate)? {
            OpenPoll::Ready => Ok(()),
            OpenPoll::Pending => {
                #[cfg(all(target_os = "linux", feature = "pipewire"))]
                {
                    let deadline = Instant::now() + CONNECT_TIMEOUT;
                    loop {
                        match self.poll_open()? {
                            OpenPoll::Ready => return Ok(()),
                            OpenPoll::Pending => {
                                if Instant::now() >= deadline {
                                    return Err(OutError::ConnectTimeout);
                                }
                                std::thread::sleep(Duration::from_millis(2));
                            }
                        }
                    }
                }
                #[cfg(not(all(target_os = "linux", feature = "pipewire")))]
                Ok(())
            }
        }
    }

    #[allow(clippy::disallowed_methods)]
    fn start_backend_async(&mut self, renderer: Renderer, rate: u32) -> Result<OpenPoll, OutError> {
        #[cfg(all(target_os = "linux", feature = "pipewire"))]
        {
            match spawn_backend(&self.stream_name, renderer, rate) {
                Ok((backend, ready_rx)) => {
                    self.backend =
                        Backend::Opening { rate, started_at: Instant::now(), backend, ready_rx };
                    self.poll_open()
                }
                Err((err, recovered)) => {
                    self.backend = Backend::Failed(recovered);
                    Err(err)
                }
            }
        }
        #[cfg(not(all(target_os = "linux", feature = "pipewire")))]
        {
            match spawn_backend(&self.stream_name, renderer, rate) {
                Ok(backend) => {
                    self.backend = backend;
                    Ok(OpenPoll::Ready)
                }
                Err((err, recovered)) => {
                    self.backend = Backend::Failed(recovered);
                    Err(err)
                }
            }
        }
    }

    fn resize_ring_for_rate(&mut self, renderer: &mut Renderer, rate: u32) {
        let start = self.ring.tail();
        let flush_gen = self.ring.flush_gen();
        let (producer, consumer, ring) =
            ring::spsc_at_gen(ring_samples(&self.config, rate), start, flush_gen);
        self.shared.rebase_played_for_rate(rate);
        self.ring = ring;
        self.producer = producer;
        renderer.attach(consumer);
    }

    #[cfg(test)]
    pub(crate) fn flush(&self) -> u64 {
        let next_gen = self.producer.next_flush_gen();
        self.shared.set_flush_epoch(next_gen as u16);
        let dropped = self.producer.flush_to_gen(next_gen);
        #[cfg(all(target_os = "linux", feature = "pipewire"))]
        if let Backend::PipeWire(pw_backend) = &self.backend {
            pw_backend.flush_stream();
        }
        dropped
    }

    /// Re-anchors the clock and flushes the ring under a single synchronized generation so
    /// post-flush pulls carry the matching epoch and pre-flush pulls are rejected (B5-N3).
    pub(crate) fn flush_and_reset_clock(&self, clock_now_ns: u64) -> u64 {
        let next_gen = self.producer.next_flush_gen();
        self.shared.reset_played_base_to_epoch(clock_now_ns, next_gen as u16);
        let dropped = self.producer.flush_to_gen(next_gen);
        #[cfg(all(target_os = "linux", feature = "pipewire"))]
        if let Backend::PipeWire(pw_backend) = &self.backend {
            pw_backend.flush_stream();
        }
        dropped
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn skip_front(&self, drop_samples: usize) -> usize {
        let next_gen = self.producer.next_flush_gen();
        self.shared.set_flush_epoch(next_gen as u16);
        let dropped = self.producer.skip_front_to_gen(drop_samples, next_gen, true);
        if dropped > 0 {
            #[cfg(all(target_os = "linux", feature = "pipewire"))]
            if let Backend::PipeWire(pw_backend) = &self.backend {
                pw_backend.flush_stream();
            }
        }
        dropped
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn skip_to_keep(&self, keep_samples: usize) -> usize {
        let next_gen = self.producer.next_flush_gen();
        self.shared.set_flush_epoch(next_gen as u16);
        let dropped = self.producer.skip_to_keep_to_gen(keep_samples, next_gen, true);
        if dropped > 0 {
            #[cfg(all(target_os = "linux", feature = "pipewire"))]
            if let Backend::PipeWire(pw_backend) = &self.backend {
                pw_backend.flush_stream();
            }
        }
        dropped
    }

    /// Re-anchors the clock and advances the ring skip target under one synchronized flush
    /// generation so kept post-skip frames are counted immediately without lag (B5-N3).
    pub(crate) fn skip_to_keep_and_reset_clock(
        &self,
        keep_samples: usize,
        clock_now_ns: u64,
    ) -> usize {
        let next_gen = self.producer.next_flush_gen();
        self.shared.reset_played_base_to_epoch(clock_now_ns, next_gen as u16);
        let dropped = self.producer.skip_to_keep_to_gen(keep_samples, next_gen, true);
        if dropped > 0 {
            #[cfg(all(target_os = "linux", feature = "pipewire"))]
            if let Backend::PipeWire(pw_backend) = &self.backend {
                pw_backend.flush_stream();
            }
        }
        dropped
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::unwrap_used)]
pub(crate) mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn capture_renderer_ramps_volume_and_advances_clock() {
        let (mut out, mut renderer) = AudioOut::capture(OutConfig::default());
        out.open(48_000).unwrap();
        out.shared().set_volume(0.5);
        out.shared().set_delay_ns(10_000_000);

        let frames = 4800usize;
        let samples = vec![1.0f32; frames * CHANNELS];
        assert_eq!(out.producer().push(&samples), samples.len());

        let mut rendered = vec![0.0f32; frames * CHANNELS];
        assert_eq!(renderer.render(&mut rendered), frames);
        assert!((rendered[rendered.len() - 1] - 0.5).abs() < 0.01);

        let clock = out.clock();
        assert_eq!(clock.speaker_ns(), 90_000_000);
        assert!(clock.now() >= Timestamp::from_millis(90));
    }

    #[test]
    fn paused_renderer_outputs_silence_without_draining_ring() {
        let (out, mut renderer) = AudioOut::capture(OutConfig::default());
        out.producer().push(&[1.0, 1.0, 1.0, 1.0]);
        out.shared().set_paused(true);
        let mut rendered = [9.0f32; 4];
        assert_eq!(renderer.render(&mut rendered), 0);
        assert_eq!(rendered, [0.0; 4]);
        assert_eq!(out.ring().len(), 4);
    }

    #[test]
    fn pause_and_resume_do_not_ratchet_clock() {
        let (mut out, mut renderer) = AudioOut::capture(OutConfig::default());
        out.open(48_000).unwrap();
        let clock = out.clock();

        let frames = 960usize;
        let samples = vec![0.5f32; frames * CHANNELS];
        assert_eq!(out.producer().push(&samples), samples.len());
        let mut rendered = vec![0.0f32; frames * CHANNELS];
        assert_eq!(renderer.render(&mut rendered), frames);

        let before_pause = clock.now();
        out.shared().set_paused(true);
        thread::sleep(Duration::from_millis(60));
        out.shared().set_paused(false);
        let after_resume = clock.now();

        let drift_ns = after_resume.0.saturating_sub(before_pause.0);
        assert!(drift_ns < 5_000_000, "pause/resume ratcheted clock by {drift_ns} ns");
    }

    #[test]
    fn nap_is_the_time_left_up_to_its_cap() {
        let (out, _renderer) = AudioOut::capture(OutConfig::default());
        let clock = out.clock();
        assert_eq!(clock.nap(Timestamp::ZERO), Nap::Due);
        let nap = |ms| clock.nap(Timestamp::from_millis(ms));
        assert_eq!(nap(42), Nap::Sleep(Duration::from_millis(42)), "a picture gap is one wait");
        assert_eq!(nap(5_000), Nap::Sleep(Duration::from_nanos(MAX_NAP_NS)));
    }

    #[test]
    fn eos_free_run_keeps_clock_advancing_past_interp_cap() {
        let (mut out, mut renderer) = AudioOut::capture(OutConfig::default());
        out.open(48_000).unwrap();
        let clock = out.clock();

        let frames = 480usize;
        let samples = vec![0.25f32; frames * CHANNELS];
        assert_eq!(out.producer().push(&samples), samples.len());
        let mut rendered = vec![0.0f32; frames * CHANNELS];
        assert_eq!(renderer.render(&mut rendered), frames);

        let at_eos = clock.now();
        out.shared().enter_eos_free_run(at_eos);
        thread::sleep(Duration::from_millis(140));
        let later = clock.now();
        let advanced = later.0.saturating_sub(at_eos.0);
        assert!(
            advanced >= 120_000_000,
            "expected free-run clock to advance past 100ms cap, advanced {advanced} ns"
        );
    }

    #[test]
    fn underrun_holds_clock_within_period_cap() {
        let (mut out, mut renderer) = AudioOut::capture(OutConfig::default());
        out.open(48_000).unwrap();
        let clock = out.clock();

        let frames = 480usize;
        let samples = vec![0.25f32; frames * CHANNELS];
        assert_eq!(out.producer().push(&samples), samples.len());
        let mut rendered = vec![0.0f32; frames * CHANNELS];
        assert_eq!(renderer.render(&mut rendered), frames);
        assert_eq!(renderer.render(&mut rendered), 0);
        assert_eq!(out.shared().underruns(), 1);

        thread::sleep(Duration::from_millis(50));
        let after = clock.now();
        // 480 frames at 48 kHz is 10 ms plus period cap of 10 ms = 20 ms max.
        assert!(after <= Timestamp::from_millis(25), "underrun clock ran too far ahead: {after:?}");
    }

    #[test]
    fn rate_change_keeps_speaker_ns_continuous() {
        let (mut out, mut renderer) = AudioOut::capture(OutConfig::default());
        out.open(48_000).unwrap();
        let clock = out.clock();

        let first_frames = 4800usize;
        let samples = vec![0.5f32; first_frames * CHANNELS];
        assert_eq!(out.producer().push(&samples), samples.len());
        let mut rendered = vec![0.0f32; first_frames * CHANNELS];
        assert_eq!(renderer.render(&mut rendered), first_frames);
        assert_eq!(clock.speaker_ns(), 100_000_000);

        out.open(44_100).unwrap();
        assert_eq!(clock.speaker_ns(), 100_000_000);

        let second_frames = 4410usize;
        let samples2 = vec![0.5f32; second_frames * CHANNELS];
        assert_eq!(out.producer().push(&samples2), samples2.len());
        let mut rendered2 = vec![0.0f32; second_frames * CHANNELS];
        assert_eq!(renderer.render(&mut rendered2), second_frames);
        assert_eq!(clock.speaker_ns(), 200_000_000);
    }

    #[test]
    fn unsupported_rate_returns_error() {
        let (mut out, _renderer) = AudioOut::capture(OutConfig::default());
        assert!(matches!(out.open(0), Err(OutError::UnsupportedRate(0))));
        assert!(matches!(out.open(384_000), Err(OutError::UnsupportedRate(384_000))));

        let fixed = OutConfig { follow_rate: false, ..OutConfig::default() };
        let (mut fixed_out, _fixed_renderer) = AudioOut::capture(fixed);
        assert!(matches!(fixed_out.open(44_100), Err(OutError::UnsupportedRate(44_100))));
        assert!(fixed_out.open(48_000).is_ok());
    }

    #[test]
    fn failed_open_preserves_renderer_for_retry() {
        let mut out = AudioOut::device("retry-test", OutConfig::default());
        // Force a failed state with a bad rate first, then check device open error preserves
        // renderer.
        assert!(matches!(out.open(384_000), Err(OutError::UnsupportedRate(384_000))));
        #[cfg(not(all(target_os = "linux", feature = "pipewire")))]
        {
            assert!(matches!(out.open(48_000), Err(OutError::NoBackend)));
            assert!(matches!(out.open(48_000), Err(OutError::NoBackend)));
        }
    }

    #[test]
    fn leaving_eos_free_run_folds_advance_so_clock_continues_immediately() {
        let (mut out, mut renderer) = AudioOut::capture(OutConfig::default());
        out.open(48_000).unwrap();
        let clock = out.clock();

        let frames = 4800usize;
        let samples = vec![0.25f32; frames * CHANNELS];
        assert_eq!(out.producer().push(&samples), samples.len());
        let mut rendered = vec![0.0f32; frames * CHANNELS];
        assert_eq!(renderer.render(&mut rendered), frames);
        assert_eq!(clock.speaker_ns(), 100_000_000);

        let at_eos = clock.now();
        out.shared().enter_eos_free_run(at_eos);
        thread::sleep(Duration::from_millis(80));
        let during_free_run = clock.now();
        assert!(during_free_run.0 >= at_eos.0 + 60_000_000);

        // Clearing free-run (as on FlushStart after seek) must fold free-run advance into base
        // (NF5).
        out.shared().clear_eos_free_run();
        assert!(
            clock.speaker_ns() >= during_free_run.0,
            "speaker_ns {} fell behind free-run {}",
            clock.speaker_ns(),
            during_free_run.0
        );

        let more = vec![0.25f32; 480 * CHANNELS];
        assert_eq!(out.producer().push(&more), more.len());
        let mut more_out = vec![0.0f32; 480 * CHANNELS];
        assert_eq!(renderer.render(&mut more_out), 480);
        assert!(
            clock.now().0 >= during_free_run.0 + 9_000_000,
            "clock stayed frozen after leaving EOS free-run"
        );
    }

    #[test]
    fn failed_stream_state_stays_sticky_against_disconnected() {
        let shared = OutShared::new(48_000);
        shared.set_stream_state(StreamState::Failed);
        shared.set_stream_state(StreamState::Disconnected);
        assert_eq!(shared.stream_state(), StreamState::Failed);

        // Fresh reconnect attempt clears sticky Failed.
        shared.set_stream_state(StreamState::Connecting);
        assert_eq!(shared.stream_state(), StreamState::Connecting);
    }

    #[test]
    fn leaving_eos_free_run_with_output_delay_folds_without_delay_lead() {
        let (mut out, mut renderer) = AudioOut::capture(OutConfig::default());
        out.open(48_000).unwrap();
        let clock = out.clock();

        // Simulate 30ms PipeWire graph latency.
        out.shared().set_delay_ns(30_000_000);
        let frames = 4800usize; // 100ms
        let samples = vec![0.25f32; frames * CHANNELS];
        assert_eq!(out.producer().push(&samples), samples.len());
        let mut rendered = vec![0.0f32; frames * CHANNELS];
        assert_eq!(renderer.render(&mut rendered), frames);
        assert_eq!(clock.speaker_ns(), 70_000_000);

        let at_eos = clock.now();
        out.shared().enter_eos_free_run(at_eos);
        thread::sleep(Duration::from_millis(80));
        let free_run_at = clock.now();
        assert!(free_run_at.0 >= at_eos.0 + 60_000_000);

        // Folding to free_run_now without adding delay_ns keeps speaker_ns below floor
        // until 30ms of new audio passes through the graph (R2-8).
        out.shared().clear_eos_free_run();
        assert!(
            clock.speaker_ns() < free_run_at.0,
            "R2-8 regression: clear_eos_free_run added delay_ns onto played base"
        );
        // After rendering 40ms (> 30ms delay), clock advances past free_run_at.
        let post_frames = 1920usize;
        let post_samples = vec![0.25f32; post_frames * CHANNELS];
        assert_eq!(out.producer().push(&post_samples), post_samples.len());
        let mut post_out = vec![0.0f32; post_frames * CHANNELS];
        assert_eq!(renderer.render(&mut post_out), post_frames);
        assert!(clock.now().0 > free_run_at.0);
    }

    #[test]
    fn note_rendered_with_delay_avoids_initial_quantum_jump() {
        let shared = Arc::new(OutShared::new(48_000));
        let clock = AudioClock::new(Arc::clone(&shared));
        // Publishing 1024-frame delay alongside 1024 rendered frames must leave speaker_ns at 0
        // (D-N4).
        let quantum_ns = (1024u128 * 1_000_000_000 / 48_000) as u64;
        shared.note_rendered_with_delay(1024, 1024, 48_000, Some(quantum_ns));
        assert_eq!(clock.speaker_ns(), 0);
    }

    #[test]
    fn drain_silence_decays_delay_smoothly_without_reopen_jump() {
        let shared = Arc::new(OutShared::new(48_000));
        let clock = AudioClock::new(Arc::clone(&shared));
        let quantum_ns = (1024u128 * 1_000_000_000 / 48_000) as u64;
        // Render 4 quanta with 2-quantum output delay.
        for _ in 0..4 {
            shared.note_rendered_with_delay(1024, 1024, 48_000, Some(quantum_ns * 2));
        }
        let before_drain = clock.speaker_ns();
        assert!(before_drain.abs_diff(quantum_ns * 2) <= 2);

        // Two 0-frame silence drain callbacks decay delay from 2 quanta -> 1 -> 0 (D-N4).
        shared.note_rendered_with_delay(0, 1024, 48_000, Some(quantum_ns * 2));
        assert_eq!(shared.delay_ns(), quantum_ns);
        assert!(clock.speaker_ns().abs_diff(quantum_ns * 3) <= 2);

        shared.note_rendered_with_delay(0, 1024, 48_000, Some(quantum_ns * 2));
        assert_eq!(shared.delay_ns(), 0);
        let at_drain_end = clock.speaker_ns();
        assert!(at_drain_end.abs_diff(quantum_ns * 4) <= 2);

        // Rate reopen set_delay_ns(0) now produces zero jump.
        shared.set_delay_ns(0);
        assert_eq!(clock.speaker_ns(), at_drain_end);
    }

    #[test]
    fn concurrent_note_rendered_with_delay_never_jumps_ahead() {
        let shared = Arc::new(OutShared::new(48_000));
        let clock = AudioClock::new(Arc::clone(&shared));
        let quantum_ns = (1024u128 * 1_000_000_000 / 48_000) as u64;

        // Partial quantum must subtract trailing silence from delay_ns so speaker_ns stays 0
        // (D-N4).
        let quarter_ns = (256u128 * 1_000_000_000 / 48_000) as u64;
        shared.note_rendered_with_delay(256, 1024, 48_000, Some(quantum_ns));
        assert!(
            shared.delay_ns().abs_diff(quarter_ns) <= 2,
            "D-N4 regression: partial quantum did not subtract trailing silence ({} vs {quarter_ns})",
            shared.delay_ns()
        );
        assert!(clock.speaker_ns() <= 2);

        // Concurrent ordering check: step both played and delay monotonically by +quantum_ns each
        // call. If delay_ns publishes BEFORE frames_at_rate, played <= delay holds at every instant
        // so speaker_ns stays 0. If reverted, speaker_ns jumps to quantum_ns (21.3ms) (D-N4).
        let fresh_shared = Arc::new(OutShared::new(48_000));
        let fresh_clock = AudioClock::new(Arc::clone(&fresh_shared));
        let stop = Arc::new(AtomicBool::new(false));
        let writer_shared = Arc::clone(&fresh_shared);
        let writer_stop = Arc::clone(&stop);
        let writer = thread::spawn(move || {
            for step in 1..=20_000u64 {
                let exact_delay =
                    u64::try_from(u128::from(step * 1024) * 1_000_000_000 / 48_000).unwrap();
                writer_shared.note_rendered_with_delay(1024, 1024, 48_000, Some(exact_delay));
            }
            writer_stop.store(true, Ordering::Release);
        });
        while !stop.load(Ordering::Acquire) {
            let speaker = fresh_clock.speaker_ns();
            assert_eq!(
                speaker, 0,
                "D-N4 ordering regression: speaker_ns jumped ahead to {speaker} ns before delay published"
            );
        }
        writer.join().unwrap();
    }

    #[test]
    fn concurrent_set_paused_never_exposes_stale_pause_ramp_done() {
        // Spin-synchronize trials so reader and writer enter the atomic window within nanoseconds.
        // With store(false) before swap(true), a concurrent reader can never observe
        // paused == true && pause_ramp_done == true (D-N3).
        let trials = 50_000usize;
        let items: Arc<Vec<Arc<OutShared>>> = Arc::new(
            (0..trials)
                .map(|_| {
                    let fresh = Arc::new(OutShared::new(48_000));
                    fresh.mark_pause_ramp_done();
                    fresh.request_pause_deactivate();
                    fresh
                })
                .collect(),
        );
        let turn = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let done = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let reader_items = Arc::clone(&items);
        let reader_turn = Arc::clone(&turn);
        let reader_done = Arc::clone(&done);
        let reader = thread::spawn(move || {
            struct ReleaseOnExit(Arc<std::sync::atomic::AtomicUsize>);
            impl Drop for ReleaseOnExit {
                fn drop(&mut self) {
                    self.0.store(usize::MAX, Ordering::Release);
                }
            }
            let _release = ReleaseOnExit(Arc::clone(&reader_done));
            for (idx, shared) in reader_items.iter().enumerate() {
                let target = idx + 1;
                while reader_turn.load(Ordering::Acquire) < target {
                    std::hint::spin_loop();
                }
                while !shared.paused() {
                    std::hint::spin_loop();
                }
                assert!(
                    !shared.should_signal_deactivate(),
                    "D-N3 ordering regression: paused became true before pause_ramp_done was cleared"
                );
                reader_done.store(target, Ordering::Release);
            }
        });
        for (idx, shared) in items.iter().enumerate() {
            let target = idx + 1;
            turn.store(target, Ordering::Release);
            shared.set_paused(true);
            while done.load(Ordering::Acquire) < target {
                std::hint::spin_loop();
            }
        }
        reader.join().unwrap();
    }

    #[test]
    fn post_flush_silence_suppresses_delay_decay_so_clock_does_not_lead() {
        let (mut out, mut renderer) = AudioOut::capture(OutConfig::default());
        out.open(48_000).unwrap();
        let shared = Arc::clone(out.shared());
        let clock = out.clock();

        // Play 100ms with 40ms output delay -> clock at 60ms.
        shared.set_delay_ns(40_000_000);
        let pre = vec![0.4f32; 4800 * CHANNELS];
        assert_eq!(out.producer().push(&pre), pre.len());
        let mut rendered = vec![0.0f32; 4800 * CHANNELS];
        assert_eq!(renderer.render(&mut rendered), 4800);
        let clock_at_flush = clock.now().nanos().unwrap();
        assert!(clock_at_flush >= 60_000_000);

        // Flush re-anchors played base to clock_at_flush and suppresses delay decay (R4-5).
        let _ = out.flush_and_reset_clock(clock_at_flush);
        for _ in 0..3 {
            shared.note_rendered_with_delay(0, 1024, 48_000, Some(40_000_000));
        }
        thread::sleep(Duration::from_millis(25));
        assert_eq!(
            shared.delay_ns(),
            40_000_000,
            "R4-5 regression: delay_ns decayed during post-flush silent gap"
        );
        assert_eq!(
            clock.now().nanos().unwrap(),
            clock_at_flush,
            "R4-5 regression: clock led first post-seek sample during post-flush gap"
        );

        // First new quantum (21.3ms < 40ms delay) clears suppression without advancing clock past
        // floor.
        shared.note_rendered_with_delay(1024, 1024, 48_000, Some(40_000_000));
        assert_eq!(clock.now().nanos().unwrap(), clock_at_flush);
        // Once >40ms of new audio renders, clock advances past clock_at_flush.
        shared.note_rendered_with_delay(2048, 2048, 48_000, Some(40_000_000));
        assert!(clock.now().nanos().unwrap() > clock_at_flush);
    }

    #[test]
    fn stale_pre_flush_render_callback_is_ignored_after_flush_reset() {
        let shared = Arc::new(OutShared::new(48_000));
        let epoch_before = shared.flush_epoch();
        shared.reset_played_base_to(50_000_000);
        // In-flight RT callback that pulled pre-flush frames must not advance post-flush base
        // (B4-N4).
        shared.note_rendered_with_delay_at_epoch(Some(epoch_before), 1024, 1024, 48_000, None);
        assert_eq!(shared.snapshot_played_ns(), 50_000_000);

        // Post-flush callback with current epoch advances normally.
        let epoch_after = shared.flush_epoch();
        shared.note_rendered_with_delay_at_epoch(Some(epoch_after), 480, 480, 48_000, None);
        assert_eq!(shared.snapshot_played_ns(), 60_000_000);
    }

    #[test]
    fn detached_old_backend_generation_cannot_mutate_new_shared_state() {
        let shared = Arc::new(OutShared::new(48_000));
        let old_gen = shared.begin_backend_gen();
        let new_gen = shared.begin_backend_gen();
        shared.set_stream_state_for(new_gen, StreamState::Streaming);
        let epoch = shared.flush_epoch();

        // Detached old backend writes must be ignored once backend_gen advanced (D4-N4).
        shared.set_stream_state_for(old_gen, StreamState::Failed);
        shared.set_stream_error_for(old_gen, Some(String::from("stale detached failure")));
        shared.set_stream_state_for(old_gen, StreamState::Disconnected);
        shared.set_route_for(old_gen, Some((String::from("old"), String::from("old"))));
        shared.note_rendered_for(old_gen, epoch, 1024, 1024, 0, 48_000, Some(50_000_000));

        assert_eq!(shared.stream_state(), StreamState::Streaming);
        assert_eq!(shared.stream_error(), None);
        assert_eq!(shared.route(), None);
        assert_eq!(shared.rendered_frames(), 0);
        assert_eq!(shared.delay_ns(), 0);
    }

    #[test]
    fn stale_pre_flush_callback_cannot_clear_post_flush_suppression_bit() {
        // Packing awaiting_post_flush_audio into frames_at_rate ensures a racing pre-flush RT
        // callback cannot clear suppression after reset_played_base_to sets it (B5-N2, D5-N1).
        let shared = Arc::new(OutShared::new(48_000));
        shared.set_delay_ns(40_000_000);
        let stale_epoch = shared.flush_epoch();

        shared.reset_played_base_to(100_000_000);
        assert!(shared.awaiting_post_flush_audio());

        // 1. Stale pre-flush callback with old epoch must be rejected AND preserve suppression bit.
        shared.note_rendered_with_delay_at_epoch(
            Some(stale_epoch),
            1024,
            1024,
            48_000,
            Some(40_000_000),
        );
        assert!(
            shared.awaiting_post_flush_audio(),
            "B5-N2/D5-N1 regression: stale callback cleared post-flush suppression"
        );

        // 2. Interleaving test (B5-N2): force reset_played_base_to_epoch RIGHT AFTER the frame CAS
        //    succeeds at live_epoch. Against a two-step flag clear (CAS then separate store/and),
        //    the second step would wipe out the newly set suppression bit for next_epoch.
        let live_epoch = shared.flush_epoch();
        let next_epoch = live_epoch.wrapping_add(1);
        let shared_for_hook = Arc::clone(&shared);
        install_rt_hook(
            &AFTER_FRAME_CAS_HOOK,
            Box::new(move || {
                shared_for_hook.reset_played_base_to_epoch(200_000_000, next_epoch);
            }),
        );
        shared.note_rendered_with_delay_at_epoch(
            Some(live_epoch),
            1024,
            1024,
            48_000,
            Some(40_000_000),
        );
        assert!(
            shared.awaiting_post_flush_audio(),
            "B5-N2 regression: reset right after frame CAS had its post-flush bit cleared"
        );
        assert_eq!(shared.last_tick_ns.load(Ordering::Acquire), 0);

        // Subsequent silent callback at next_epoch must still NOT decay delay_ns.
        shared.note_rendered_with_delay_at_epoch(
            Some(next_epoch),
            0,
            1024,
            48_000,
            Some(40_000_000),
        );
        assert_eq!(shared.delay_ns(), 40_000_000);

        // Matching-epoch audio callback at next_epoch clears suppression atomically with frames.
        shared.note_rendered_with_delay_at_epoch(
            Some(next_epoch),
            1024,
            1024,
            48_000,
            Some(40_000_000),
        );
        assert!(!shared.awaiting_post_flush_audio());
        assert_eq!(shared.rendered_frames(), 2048);
    }

    #[test]
    fn in_ring_skip_pull_carries_applied_flush_gen_so_kept_frames_count_immediately() {
        // Ties RT epoch to the flush_gen applied by take_flush so:
        // (1) a pull between reset_played_base_to_epoch and skip_to_keep_to_gen carries the old
        //     ring generation and its stale quantum is NOT counted, and
        // (2) once skip_to_keep_to_gen publishes next_gen, kept post-skip frames carry next_gen
        //     and count immediately (B5-N3).
        let (mut out, mut renderer) = AudioOut::capture(OutConfig::default());
        out.open(48_000).unwrap();
        let shared = Arc::clone(out.shared());
        let clock = out.clock();

        let frames_200ms = vec![0.4f32; 9600 * CHANNELS];
        assert_eq!(out.producer().push(&frames_200ms), frames_200ms.len());
        let mut rendered = vec![0.0f32; 1024 * CHANNELS];
        assert_eq!(renderer.render(&mut rendered), 1024);
        let anchor_ns = clock.now().nanos().unwrap();

        // Interleave a pull between setting the clock epoch and publishing the ring generation:
        // capturing epoch from OutShared before the pull would wrongly count this stale quantum.
        let next_gen = out.producer().next_flush_gen();
        shared.reset_played_base_to_epoch(anchor_ns, next_gen as u16);
        assert_eq!(renderer.render(&mut rendered), 1024);
        assert_eq!(
            shared.snapshot_played_ns(),
            anchor_ns,
            "B5-N3 regression: stale pre-skip quantum pulled before ring gen store was counted"
        );

        // Now publish the ring generation keeping the last 1024 frames; the kept quantum must
        // carry next_gen and advance played_ns immediately.
        let dropped = out.producer().skip_to_keep_to_gen(1024 * CHANNELS, next_gen, true);
        assert!(dropped > 0);
        assert_eq!(renderer.render(&mut rendered), 1024);
        assert!(
            shared.snapshot_played_ns() >= anchor_ns + 21_000_000,
            "B5-N3 regression: kept post-skip frames were rejected ({} vs {})",
            shared.snapshot_played_ns(),
            anchor_ns
        );
    }

    #[test]
    fn declick_ramp_survives_zero_drop_in_ring_skip_before_pull() {
        // B6-N1 / D6-N2: a zero-drop skip after a real dropping skip before the RT consumer pulls
        // must preserve flush_declick so the first post-skip sample ramps in from 0.0, not 0.9.
        let (mut out, mut renderer) = AudioOut::capture(OutConfig::default());
        out.open(48_000).unwrap();

        let loud = vec![0.9f32; 4800 * CHANNELS];
        assert_eq!(out.producer().push(&loud), loud.len());
        let mut rendered = vec![0.0f32; 1024 * CHANNELS];
        assert_eq!(renderer.render(&mut rendered), 1024);
        // After priming, last_frame is ~0.9. Now push fresh loud samples and perform a real
        // dropping skip immediately followed by a zero-drop skip before any consumer pull.
        assert_eq!(out.producer().push(&loud), loud.len());
        let clock_now = out.clock().now().nanos().unwrap();
        let dropped = out.skip_to_keep_and_reset_clock(2048 * CHANNELS, clock_now);
        assert!(dropped > 0);
        let zero_dropped = out.skip_to_keep_and_reset_clock(4096 * CHANNELS, clock_now);
        assert_eq!(zero_dropped, 0);

        assert_eq!(renderer.render(&mut rendered), 1024);
        assert!(
            rendered[0].abs() < 0.05,
            "B6-N1/D6-N2 regression: zero-drop skip erased declick ramp (first sample={})",
            rendered[0]
        );
    }

    #[test]
    fn r7_2_drop_landing_before_flush_to_load_with_false_flag_ramps_once() {
        let (mut out, mut renderer) = AudioOut::capture(OutConfig::default());
        out.open(48_000).unwrap();
        let out = std::rc::Rc::new(out);

        let loud = vec![0.9f32; 4800 * CHANNELS];
        assert_eq!(out.producer().push(&loud), loud.len());
        let mut rendered = vec![0.0f32; 1024 * CHANNELS];
        assert_eq!(renderer.render(&mut rendered), 1024);
        assert_eq!(out.producer().push(&loud), loud.len());

        let clock_now = out.clock().now().nanos().unwrap();
        let zero_dropped = out.skip_to_keep_and_reset_clock(16_384 * CHANNELS, clock_now);
        assert_eq!(zero_dropped, 0);

        let out_for_hook = std::rc::Rc::clone(&out);
        ring::set_before_flush_to_load_hook(Box::new(move || {
            let dropped =
                out_for_hook.skip_to_keep_and_reset_clock(2048 * CHANNELS, clock_now + 1_000_000);
            assert!(dropped > 0);
        }));

        assert_eq!(renderer.render(&mut rendered), 1024);
        assert!(
            rendered[0].abs() < 0.05,
            "R7-2 regression: real drop lost declick ramp (first sample={})",
            rendered[0]
        );
        assert!(
            rendered[rendered.len() - 1] > 0.8,
            "expected full level after declick ramp, got {}",
            rendered[rendered.len() - 1]
        );

        let mut next_rendered = vec![0.0f32; 1024 * CHANNELS];
        assert_eq!(renderer.render(&mut next_rendered), 1024);
        assert!(
            next_rendered[0] > 0.8,
            "R7-2 regression: late declick dip on next quantum (first sample={})",
            next_rendered[0]
        );
    }

    #[test]
    fn r7_2_second_drop_landing_before_flush_to_load_with_true_flag_does_not_double_ramp() {
        let (mut out, mut renderer) = AudioOut::capture(OutConfig::default());
        out.open(48_000).unwrap();
        let out = std::rc::Rc::new(out);

        let loud = vec![0.9f32; 4800 * CHANNELS];
        assert_eq!(out.producer().push(&loud), loud.len());
        let mut rendered = vec![0.0f32; 1024 * CHANNELS];
        assert_eq!(renderer.render(&mut rendered), 1024);
        assert_eq!(out.producer().push(&loud), loud.len());

        let clock_now = out.clock().now().nanos().unwrap();
        let dropped_first = out.skip_to_keep_and_reset_clock(4096 * CHANNELS, clock_now);
        assert!(dropped_first > 0);

        let out_for_hook = std::rc::Rc::clone(&out);
        ring::set_before_flush_to_load_hook(Box::new(move || {
            let dropped_second =
                out_for_hook.skip_to_keep_and_reset_clock(2048 * CHANNELS, clock_now + 1_000_000);
            assert!(dropped_second > 0);
        }));

        assert_eq!(renderer.render(&mut rendered), 1024);
        assert!(
            rendered[0].abs() < 0.05,
            "expected initial declick ramp on first quantum, got {}",
            rendered[0]
        );
        assert!(
            rendered[rendered.len() - 1] > 0.8,
            "expected full level at end of first quantum, got {}",
            rendered[rendered.len() - 1]
        );

        let mut next_rendered = vec![0.0f32; 1024 * CHANNELS];
        assert_eq!(renderer.render(&mut next_rendered), 1024);
        assert!(
            next_rendered[0] > 0.8,
            "R7-2 regression: spurious second declick ramp on next quantum (first sample={})",
            next_rendered[0]
        );
    }

    #[test]
    fn silent_callback_decay_racing_flush_reset_does_not_lead_clock() {
        // B6-N2: a silent RT callback that loaded frames_at_rate before reset_played_base_to_epoch
        // must re-check after storing decayed delay/tick and undo them so the clock never leads.
        let shared = Arc::new(OutShared::new(48_000));
        let clock = AudioClock::new(Arc::clone(&shared));
        shared.set_delay_ns(30_000_000);
        // Prime played_ns = 100ms with post-flush bit clear.
        shared.reset_played_base_to(100_000_000);
        let epoch_0 = shared.flush_epoch();
        shared.note_rendered_with_delay_at_epoch(Some(epoch_0), 480, 480, 48_000, Some(30_000_000));
        let floor_ns = clock.now().nanos().unwrap();
        assert!(floor_ns >= 80_000_000);

        let shared_for_hook = Arc::clone(&shared);
        let epoch_1 = epoch_0.wrapping_add(1);
        install_rt_hook(
            &BEFORE_SILENT_DECAY_STORE_HOOK,
            Box::new(move || {
                shared_for_hook.reset_played_base_to_epoch(floor_ns, epoch_1);
            }),
        );
        shared.note_rendered_with_delay_at_epoch(Some(epoch_0), 0, 1024, 48_000, None);

        assert_eq!(
            shared.delay_ns(),
            30_000_000,
            "B6-N2 regression: racing silent callback decayed post-reset delay_ns"
        );
        assert_eq!(
            shared.last_tick_ns.load(Ordering::Acquire),
            0,
            "B6-N2 regression: racing silent callback left stale last_tick_ns after reset"
        );
        assert_eq!(
            clock.now().nanos().unwrap(),
            floor_ns,
            "B6-N2 regression: clock led past floor after racing silent callback"
        );
    }

    #[test]
    fn multi_chunk_render_bytes_restarts_frame_count_on_mid_buffer_flush() {
        // B6-N3 / D6-N3: when a byte buffer spans multiple SCRATCH_FRAMES chunks and a flush
        // bumps the ring epoch between chunks, total_frames must count only frames under the
        // latest epoch so pre-flush frames are never billed to the post-flush epoch.
        let cfg = OutConfig { ring_secs: 0.4, ..OutConfig::default() };
        let (mut out, mut renderer) = AudioOut::capture(cfg);
        out.open(48_000).unwrap();
        let shared = Arc::clone(out.shared());
        let active_gen = shared.begin_backend_gen();

        // Fill > SCRATCH_FRAMES (8192) frames so chunk 1 renders 8192 frames at epoch 0.
        let pre_flush = vec![0.3f32; 9000 * CHANNELS];
        assert_eq!(out.producer().push(&pre_flush), pre_flush.len());

        // Between chunk 1 and chunk 2, flush to epoch 1 and push 512 post-flush frames.
        install_rt_hook(
            &AFTER_RENDER_CHUNK_HOOK,
            Box::new(move || {
                let _ = out.flush_and_reset_clock(500_000_000);
                let post_flush = vec![0.7f32; 512 * CHANNELS];
                assert_eq!(out.producer().push(&post_flush), post_flush.len());
                // Keep `out` alive until render_bytes_with_clock finishes by leaking nothing;
                // flush_and_reset_clock + push already wrote into the Arc<Ring>.
            }),
        );

        let mut big_bytes = vec![0u8; (SCRATCH_FRAMES + 1024) * CHANNELS * 4];
        let quantum = renderer.render_bytes_with_clock(Some(active_gen), &mut big_bytes, false);
        assert_eq!(quantum.byte_len, big_bytes.len());
        assert_eq!(quantum.applied_epoch, 1);
        assert_eq!(
            quantum.rendered_frames, 512,
            "B6-N3/D6-N3 regression: pre-flush chunk 1 frames were credited to post-flush epoch"
        );
        assert_eq!(
            quantum.first_frame_offset, SCRATCH_FRAMES,
            "B7-N3 regression: multi-chunk restart lost first_frame_offset"
        );
    }

    #[test]
    fn b7_n1_silent_decay_recheck_stress_leaves_zero_stale_ticks() {
        const TARGET_HITS: u64 = 150_000;
        const MIN_HITS: u64 = 200;
        const TIME_BUDGET: Duration = Duration::from_secs(20);

        let shared = Arc::new(OutShared::new(48_000));
        shared.set_delay_ns(30_000_000);
        shared.reset_played_base_to_epoch(100_000_000, 0);
        shared.note_rendered_with_delay_at_epoch(Some(0), 480, 480, 48_000, Some(30_000_000));

        let stop = Arc::new(AtomicBool::new(false));
        let rt_calls = Arc::new(AtomicU64::new(0));
        let shared_rt = Arc::clone(&shared);
        let stop_rt = Arc::clone(&stop);
        let calls_rt = Arc::clone(&rt_calls);

        let rt_thread = std::thread::spawn(move || {
            while !stop_rt.load(Ordering::Relaxed) {
                let epoch = shared_rt.flush_epoch();
                shared_rt.note_rendered_with_delay_at_epoch(Some(epoch), 0, 1024, 48_000, None);
                calls_rt.fetch_add(1, Ordering::Release);
            }
        });

        let started_at = Instant::now();
        let mut stale_ticks = 0usize;
        let mut iterations = 0u64;
        loop {
            iterations += 1;
            let epoch = (iterations & 0xffff) as u16;
            shared.set_delay_ns(30_000_000);
            shared.reset_played_base_to_epoch(100_000_000, epoch);
            shared.note_rendered_with_delay_at_epoch(Some(epoch), 1, 1, 48_000, Some(30_000_000));
            for _ in 0..(iterations & 31) {
                std::hint::spin_loop();
            }
            let next_epoch = epoch.wrapping_add(1);
            shared.reset_played_base_to_epoch(200_000_000, next_epoch);
            let before = rt_calls.load(Ordering::Acquire);
            let mut wait_spins = 0u32;
            while rt_calls.load(Ordering::Acquire) < before + 2 {
                wait_spins = wait_spins.wrapping_add(1);
                if wait_spins & 63 == 0 {
                    std::thread::yield_now();
                } else {
                    std::hint::spin_loop();
                }
            }
            if shared.awaiting_post_flush_audio()
                && shared.last_tick_ns.load(Ordering::Acquire) != 0
            {
                stale_ticks += 1;
                break;
            }
            if shared.silent_recheck_hits.load(Ordering::Relaxed) >= TARGET_HITS {
                break;
            }
            if iterations & 255 == 0 && started_at.elapsed() >= TIME_BUDGET {
                break;
            }
        }

        let elapsed = started_at.elapsed();
        stop.store(true, Ordering::Release);
        rt_thread.join().unwrap();
        let recheck_hits = shared.silent_recheck_hits.load(Ordering::Relaxed);
        assert_eq!(
            stale_ticks, 0,
            "silent decay left {stale_ticks} stale nonzero ticks after flush reset (iterations={iterations}, hits={recheck_hits}, elapsed={elapsed:?})"
        );
        assert!(
            recheck_hits >= MIN_HITS,
            "insufficient recheck coverage in silent decay stress (iterations={iterations}, hits={recheck_hits}, min={MIN_HITS}, elapsed={elapsed:?})"
        );
    }

    #[test]
    fn b8_n1_audio_path_recheck_stress_leaves_zero_stale_ticks() {
        const TARGET_HITS: u64 = 100_000;
        const MIN_HITS: u64 = 200;
        const TIME_BUDGET: Duration = Duration::from_secs(20);

        let shared = Arc::new(OutShared::new(48_000));
        shared.reset_played_base_to_epoch(100_000_000, 0);
        shared.note_rendered_with_delay_at_epoch(Some(0), 1, 1, 48_000, None);
        let target_epoch = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let rt_calls = Arc::new(AtomicU64::new(0));
        let shared_rt = Arc::clone(&shared);
        let target_rt = Arc::clone(&target_epoch);
        let stop_rt = Arc::clone(&stop);
        let calls_rt = Arc::clone(&rt_calls);

        let rt_thread = std::thread::spawn(move || {
            while !stop_rt.load(Ordering::Relaxed) {
                let epoch = target_rt.load(Ordering::Acquire) as u16;
                shared_rt.note_rendered_with_delay_at_epoch(Some(epoch), 480, 480, 48_000, None);
                calls_rt.fetch_add(1, Ordering::Release);
            }
        });

        let started_at = Instant::now();
        let mut stale_ticks = 0u64;
        let mut epoch = 0u16;
        let mut iterations = 0u64;
        loop {
            shared.note_rendered_with_delay_at_epoch(Some(epoch), 1, 1, 48_000, None);
            for _ in 0..(iterations & 31) {
                std::hint::spin_loop();
            }
            let next_epoch = epoch.wrapping_add(1);
            shared.reset_played_base_to_epoch(200_000_000, next_epoch);
            let before = rt_calls.load(Ordering::Acquire);
            let mut wait_spins = 0u32;
            while rt_calls.load(Ordering::Acquire) < before + 2 {
                wait_spins = wait_spins.wrapping_add(1);
                if wait_spins & 63 == 0 {
                    std::thread::yield_now();
                } else {
                    std::hint::spin_loop();
                }
            }
            if shared.awaiting_post_flush_audio()
                && shared.last_tick_ns.load(Ordering::Acquire) != 0
            {
                stale_ticks += 1;
                break;
            }
            epoch = next_epoch;
            target_epoch.store(u64::from(epoch), Ordering::Release);
            iterations += 1;
            if shared.audio_recheck_hits.load(Ordering::Relaxed) >= TARGET_HITS {
                break;
            }
            if iterations & 255 == 0 && started_at.elapsed() >= TIME_BUDGET {
                break;
            }
        }

        let elapsed = started_at.elapsed();
        stop.store(true, Ordering::Release);
        rt_thread.join().unwrap();
        let recheck_hits = shared.audio_recheck_hits.load(Ordering::Relaxed);
        assert_eq!(
            stale_ticks, 0,
            "audio path left {stale_ticks} stale nonzero ticks after flush reset (iterations={iterations}, hits={recheck_hits}, elapsed={elapsed:?})"
        );
        assert!(
            recheck_hits >= MIN_HITS,
            "insufficient recheck coverage in audio path stress (iterations={iterations}, hits={recheck_hits}, min={MIN_HITS}, elapsed={elapsed:?})"
        );
    }

    #[test]
    fn r8_4_window_drop_frames_are_credited_to_clock() {
        let (mut out, mut renderer) = AudioOut::capture(OutConfig::default());
        out.open(48_000).unwrap();
        let out = std::rc::Rc::new(out);
        let loud = vec![0.9f32; 4800 * CHANNELS];
        assert_eq!(out.producer().push(&loud), loud.len());
        let mut rendered = vec![0.0f32; 1024 * CHANNELS];
        assert_eq!(renderer.render(&mut rendered), 1024);
        assert_eq!(out.producer().push(&loud), loud.len());
        let clock_now = out.clock().now().nanos().unwrap();
        assert_eq!(out.skip_to_keep_and_reset_clock(16_384 * CHANNELS, clock_now), 0);
        let out_for_hook = std::rc::Rc::clone(&out);
        let anchor = clock_now + 1_000_000;
        crate::ring::set_before_flush_to_load_hook(Box::new(move || {
            assert!(out_for_hook.skip_to_keep_and_reset_clock(2048 * CHANNELS, anchor) > 0);
        }));
        assert_eq!(renderer.render(&mut rendered), 1024);
        let shared = out.shared();
        let played = shared.snapshot_played_ns();
        assert!(!shared.awaiting_post_flush_audio(), "post-drop quantum was not credited");
        assert!(
            played >= anchor + 21_000_000,
            "clock lagged one quantum (played={played}, anchor={anchor})"
        );
    }

    #[test]
    fn b7_n3_multi_chunk_restart_delay_model_accounts_for_first_frame_offset() {
        // B7-N3: when a >SCRATCH_FRAMES quantum has a mid-buffer flush, the delay model must
        // subtract only silence trailing AFTER the post-flush frames, not chunk 1 before them.
        let cfg = OutConfig { ring_secs: 0.4, ..OutConfig::default() };
        let (mut out, mut renderer) = AudioOut::capture(cfg);
        out.open(48_000).unwrap();
        let shared = Arc::clone(out.shared());
        let active_gen = shared.begin_backend_gen();

        let pre_flush = vec![0.3f32; 9000 * CHANNELS];
        assert_eq!(out.producer().push(&pre_flush), pre_flush.len());

        let anchor_ns = 500_000_000u64;
        install_rt_hook(
            &AFTER_RENDER_CHUNK_HOOK,
            Box::new(move || {
                let _ = out.flush_and_reset_clock(anchor_ns);
                let post_flush = vec![0.7f32; 512 * CHANNELS];
                assert_eq!(out.producer().push(&post_flush), post_flush.len());
            }),
        );

        let quantum_frames = SCRATCH_FRAMES + 1024;
        let mut big_bytes = vec![0u8; quantum_frames * CHANNELS * 4];
        let quantum = renderer.render_bytes_with_clock(Some(active_gen), &mut big_bytes, false);
        assert_eq!(quantum.rendered_frames, 512);
        assert_eq!(quantum.first_frame_offset, SCRATCH_FRAMES);
        assert_eq!(quantum.applied_epoch, 1);

        // Realistic pw.rs delay: 30ms hardware + full queued quantum (9216 frames = 192ms) = 222ms.
        // First post-flush frame starts at frame 8192 (170.667ms), so audible time is
        // 500ms - (30ms + 170.667ms) = 299.333ms (NOT 470ms).
        let realistic_delay_ns = 30_000_000 + 192_000_000;
        shared.note_rendered_for(
            active_gen,
            quantum.applied_epoch,
            quantum.rendered_frames,
            quantum_frames,
            quantum.first_frame_offset,
            48_000,
            Some(realistic_delay_ns),
        );
        let speaker_realistic = shared.snapshot_played_ns().saturating_sub(shared.delay_ns());
        assert!(
            speaker_realistic <= 305_000_000,
            "B7-N3 regression: realistic delay led clock ({speaker_realistic} ns vs ~299.3ms)"
        );

        // Also check hardware-only delay (30ms) does not lead past the 500ms anchor.
        let shared_hw = Arc::new(OutShared::new(48_000));
        shared_hw.reset_played_base_to_epoch(anchor_ns, 1);
        shared_hw.note_rendered_with_offset_at_epoch(
            Some(1),
            512,
            quantum_frames,
            SCRATCH_FRAMES,
            48_000,
            Some(30_000_000),
        );
        let speaker_hw = shared_hw.snapshot_played_ns().saturating_sub(shared_hw.delay_ns());
        assert!(
            speaker_hw <= anchor_ns,
            "B7-N3 regression: hw-only delay led past anchor ({speaker_hw} ns > {anchor_ns} ns)"
        );
    }

    #[test]
    fn audio_out_skip_variants_publish_epoch_before_ring_gen_and_keep_clock_alive() {
        // B6-N4 / D6-N1: AudioOut::skip_front and skip_to_keep keep shared flush_epoch synced
        // with ring flush_gen so subsequent renders advance rendered_frames and played_ns.
        let (mut out, mut renderer) = AudioOut::capture(OutConfig::default());
        out.open(48_000).unwrap();
        let shared = Arc::clone(out.shared());

        let tone = vec![0.5f32; 4800 * CHANNELS];
        assert_eq!(out.producer().push(&tone), tone.len());
        assert_eq!(out.skip_front(1024 * CHANNELS), 1024 * CHANNELS);
        assert_eq!(shared.flush_epoch(), out.ring.flush_gen() as u16);

        let mut scratch = vec![0.0f32; 1024 * CHANNELS];
        assert_eq!(renderer.render(&mut scratch), 1024);
        assert_eq!(shared.rendered_frames(), 1024);
        assert!(shared.snapshot_played_ns() >= 21_000_000);

        let dropped = out.skip_to_keep(1024 * CHANNELS);
        assert!(dropped > 0);
        assert_eq!(shared.flush_epoch(), out.ring.flush_gen() as u16);
        assert_eq!(renderer.render(&mut scratch), 1024);
        assert_eq!(shared.rendered_frames(), 2048);
        assert!(shared.snapshot_played_ns() >= 42_000_000);
    }

    #[test]
    fn detached_old_renderer_outputs_silence_without_mutating_underruns_or_pause_ramp() {
        // Stale backend_gen renderer must output silence and never touch underruns or
        // mark_pause_ramp_done (D5-N2).
        let (out, mut renderer) = AudioOut::capture(OutConfig::default());
        let shared = Arc::clone(out.shared());
        let old_gen = shared.begin_backend_gen();

        // Prime renderer on old_gen so an empty pull would increment underruns if ungated.
        let samples = vec![0.8f32; 256 * CHANNELS];
        assert_eq!(out.producer().push(&samples), samples.len());
        let mut buf = vec![0.0f32; 256 * CHANNELS];
        assert_eq!(renderer.render_for(old_gen, &mut buf), 256);

        // Advance backend_gen (detaching old_gen).
        let _new_gen = shared.begin_backend_gen();
        let underruns_before = shared.underruns();

        // Active pull on empty ring with stale old_gen must output silence and NOT increment
        // underruns.
        let mut stale_buf = vec![1.0f32; 256 * CHANNELS];
        assert_eq!(renderer.render_for(old_gen, &mut stale_buf), 0);
        assert!(stale_buf.iter().all(|sample| *sample == 0.0));
        assert_eq!(
            shared.underruns(),
            underruns_before,
            "D5-N2 regression: detached old renderer incremented underruns"
        );

        // Paused pull on stale old_gen must NOT mark_pause_ramp_done for the new stream.
        shared.set_paused(true);
        shared.request_pause_deactivate();
        assert!(!shared.should_signal_deactivate());
        let mut paused_buf = vec![1.0f32; 256 * CHANNELS];
        assert_eq!(renderer.render_for(old_gen, &mut paused_buf), 0);
        assert!(paused_buf.iter().all(|sample| *sample == 0.0));
        assert!(
            !shared.should_signal_deactivate(),
            "D5-N2 regression: detached old renderer marked pause_ramp_done for new stream"
        );
    }

    #[test]
    fn pause_deactivate_ordering_prevents_early_or_post_resume_deactivate() {
        let (out, mut renderer) = AudioOut::capture(OutConfig::default());
        let shared = Arc::clone(out.shared());
        // Play non-zero audio so pause requires a 64-frame declick ramp.
        let samples = vec![0.8f32; 512 * CHANNELS];
        assert_eq!(out.producer().push(&samples), samples.len());
        let mut rendered = vec![0.0f32; 512 * CHANNELS];
        assert_eq!(renderer.render(&mut rendered), 512);

        // First pause: set_paused(true) must clear pause_ramp_done BEFORE paused becomes true
        // (D-N3).
        shared.set_paused(true);
        shared.request_pause_deactivate();
        assert!(!shared.should_signal_deactivate());
        assert!(!shared.take_pending_deactivate());

        // Render partial 32-frame pause ramp -> still not done.
        let mut half_ramp = vec![0.0f32; 32 * CHANNELS];
        assert_eq!(renderer.render(&mut half_ramp), 0);
        assert!(!shared.should_signal_deactivate());

        // Finish remaining 32 frames -> RT signals eventfd, main loop checks
        // take_pending_deactivate (R3-1).
        assert_eq!(renderer.render(&mut half_ramp), 0);
        assert!(shared.should_signal_deactivate());

        // If Resumed arrives before main loop handles eventfd, take_pending_deactivate must be
        // false (R3-1).
        shared.set_paused(false);
        assert!(!shared.should_signal_deactivate());
        assert!(!shared.take_pending_deactivate());

        // Second pause after previous ramp completed must still reset pause_ramp_done (D-N3).
        assert_eq!(out.producer().push(&samples), samples.len());
        assert_eq!(renderer.render(&mut rendered), 512);
        shared.set_paused(true);
        shared.request_pause_deactivate();
        assert!(!shared.should_signal_deactivate());
        let mut full_ramp = vec![0.0f32; 128 * CHANNELS];
        assert_eq!(renderer.render(&mut full_ramp), 0);
        assert!(shared.should_signal_deactivate());
        assert!(shared.take_pending_deactivate());
        assert!(!shared.take_pending_deactivate());
    }

    #[test]
    fn flush_ramps_from_zero_without_mixing_pre_flush_tail() {
        let (out, mut renderer) = AudioOut::capture(OutConfig::default());
        let pre = vec![1.0f32; 256 * CHANNELS];
        assert_eq!(out.producer().push(&pre), pre.len());
        let mut buf = vec![0.0f32; 256 * CHANNELS];
        assert_eq!(renderer.render(&mut buf), 256);
        assert!((buf[buf.len() - 1] - 1.0).abs() < 1e-4);

        // Flush and push negative audio: first output sample must ramp from 0.0, never > 0 (D-N7).
        let _ = out.flush();
        let post = vec![-0.5f32; 256 * CHANNELS];
        assert_eq!(out.producer().push(&post), post.len());
        assert_eq!(renderer.render(&mut buf), 256);
        assert!(
            buf[0].abs() < 1e-5,
            "D-N7 regression: pre-flush tail leaked into first post-flush sample ({})",
            buf[0]
        );
        assert!(
            buf[buf.len() - 1] < -0.45,
            "expected post-flush audio to ramp up to -0.5, got {}",
            buf[buf.len() - 1]
        );
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    pub(crate) fn drain_test_pw_cmds(rx: pipewire::channel::Receiver<PwCmd>) -> Vec<PwCmd> {
        use std::cell::RefCell;
        use std::rc::Rc;
        pipewire::init();
        let mainloop = pipewire::main_loop::MainLoop::new(None).unwrap();
        let received = Rc::new(RefCell::new(Vec::new()));
        let recv_cb = Rc::clone(&received);
        let _attach = rx.attach(mainloop.loop_(), move |cmd| {
            recv_cb.borrow_mut().push(cmd);
        });
        let weak_loop = mainloop.downgrade();
        let timer = mainloop.loop_().add_timer(move |_expirations| {
            if let Some(active) = weak_loop.upgrade() {
                active.quit();
            }
        });
        let _ = timer.update_timer(Some(Duration::from_millis(15)), None);
        mainloop.run();
        received.borrow().clone()
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    #[test]
    fn opening_backend_set_stream_active_forwards_cmd_directly() {
        // Tests half 1 of R4-4 alone: set_stream_active forwards SetActive in Backend::Opening.
        let (out, cmd_rx, _ready_tx) = AudioOut::test_opening_device(OutConfig::default());
        assert!(out.is_opening());
        out.shared().set_paused(false);
        out.set_stream_active(true);
        let cmds = drain_test_pw_cmds(cmd_rx);
        assert_eq!(
            cmds,
            vec![PwCmd::SetActive(true)],
            "R4-4 half-1 regression: set_stream_active dropped SetActive(true) in Backend::Opening"
        );
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    #[test]
    fn opening_backend_poll_open_ready_activates_when_unpaused() {
        // Tests half 2 of R4-4 alone: poll_opening sends SetActive(true) on Ready when unpaused.
        let (mut out, cmd_rx, ready_tx) = AudioOut::test_opening_device(OutConfig::default());
        out.shared().set_paused(false);
        ready_tx.send(Ok(())).unwrap();
        assert_eq!(out.poll_open().unwrap(), OpenPoll::Ready);
        let cmds = drain_test_pw_cmds(cmd_rx);
        assert_eq!(
            cmds,
            vec![PwCmd::SetActive(true)],
            "R4-4 half-2 regression: poll_opening did not send SetActive(true) when ready unpaused"
        );
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    pub(crate) fn probe_live_pipewire_daemon() -> Result<(), String> {
        pipewire::init();
        let mainloop = pipewire::main_loop::MainLoop::new(None)
            .map_err(|err| format!("mainloop failed: {err}"))?;
        let context = pipewire::context::Context::new(&mainloop)
            .map_err(|err| format!("context failed: {err}"))?;
        context.connect(None).map_err(|err| format!("daemon connect failed: {err}"))?;
        Ok(())
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    pub(crate) fn require_or_skip_live_pipewire(test_name: &str, reason: &str) {
        assert_ne!(
            std::env::var_os("PF_REQUIRE_PIPEWIRE").as_deref(),
            Some(std::ffi::OsStr::new("1")),
            "PF_REQUIRE_PIPEWIRE=1: {test_name} failed without PipeWire ({reason})"
        );
        eprintln!("SKIP: {test_name} ({reason})");
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    #[test]
    #[ignore = "needs a PipeWire daemon"]
    fn pipewire_device_begin_open_and_reopen_are_nonblocking() {
        if let Err(reason) = probe_live_pipewire_daemon() {
            require_or_skip_live_pipewire(
                "pipewire_device_begin_open_and_reopen_are_nonblocking",
                &reason,
            );
            return;
        }
        let mut out = AudioOut::device("pf-test-reopen", OutConfig::default());
        let started = Instant::now();
        let first = out.begin_open(48_000);
        // begin_open must return immediately without blocking for CONNECT_TIMEOUT (R2-6).
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "R2-6 regression: begin_open blocked for {:?}",
            started.elapsed()
        );
        if matches!(first, Ok(OpenPoll::Pending)) {
            assert!(out.is_opening());
            // Exercise Backend::Opening rate switch -> Backend::Closing -> non-blocking poll_open.
            let switch_started = Instant::now();
            let switched = out.begin_open(44_100);
            assert!(switch_started.elapsed() < Duration::from_millis(500));
            if matches!(switched, Ok(OpenPoll::Pending)) {
                let _ = out.poll_open();
            }
        }
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    #[test]
    #[ignore = "needs a PipeWire daemon"]
    #[allow(clippy::too_many_lines)]
    fn live_pipewire_pause_flush_stress_reopen_and_flush_clock() {
        if let Err(reason) = probe_live_pipewire_daemon() {
            require_or_skip_live_pipewire(
                "live_pipewire_pause_flush_stress_reopen_and_flush_clock",
                &reason,
            );
            return;
        }
        let mut out = AudioOut::device("pf-test-live", OutConfig::default());
        out.shared().set_muted(true);
        out.shared().set_volume(0.0);
        if let Err(err) = out.begin_open(48_000) {
            require_or_skip_live_pipewire(
                "live_pipewire_pause_flush_stress_reopen_and_flush_clock",
                &err.to_string(),
            );
            return;
        }
        let open_deadline = Instant::now() + Duration::from_secs(2);
        let mut ready = false;
        while Instant::now() < open_deadline {
            match out.poll_open() {
                Ok(OpenPoll::Ready) => {
                    ready = true;
                    break;
                }
                Ok(OpenPoll::Pending) => std::thread::sleep(Duration::from_millis(5)),
                Err(err) => {
                    require_or_skip_live_pipewire(
                        "live_pipewire_pause_flush_stress_reopen_and_flush_clock",
                        &err.to_string(),
                    );
                    return;
                }
            }
        }
        if !ready {
            require_or_skip_live_pipewire(
                "live_pipewire_pause_flush_stress_reopen_and_flush_clock",
                "open timeout",
            );
            return;
        }

        // Feed muted silence until the real RT process callback renders frames.
        let silence = vec![0.0f32; 4096 * CHANNELS];
        let render_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < render_deadline && out.shared().rendered_frames() < 2048 {
            let _ = out.producer().push(&silence);
            std::thread::sleep(Duration::from_millis(5));
        }
        if out.shared().rendered_frames() == 0 {
            require_or_skip_live_pipewire(
                "live_pipewire_pause_flush_stress_reopen_and_flush_clock",
                "no audio sink",
            );
            return;
        }

        // Measure R2-8 flush clock behavior on the live PipeWire device.
        let clock_before = out.clock().now().nanos().unwrap_or(0);
        let _ = out.flush_and_reset_clock(clock_before);
        let clock_right_after = out.clock().now().nanos().unwrap_or(0);
        assert!(
            clock_right_after >= clock_before,
            "monotonic floor dropped after live flush ({clock_right_after} < {clock_before})"
        );
        let _ = out.producer().push(&silence);
        std::thread::sleep(Duration::from_millis(60));
        let clock_after_latency = out.clock().now().nanos().unwrap_or(0);
        assert!(
            clock_after_latency >= clock_before,
            "clock failed to stay monotonic after live flush"
        );

        // Stress R3-1 pause/deactivate/flush/resume timing around the 21 ms quantum.
        for cycle in 0..12u64 {
            let _ = out.producer().push(&silence);
            out.shared().set_paused(true);
            out.request_pause_deactivate();
            std::thread::sleep(Duration::from_millis(12 + (cycle % 4) * 5));
            let _ = out.flush();
            out.shared().set_paused(false);
            out.set_stream_active(true);
            std::thread::sleep(Duration::from_millis(5));
        }

        // Exercise R2-6 live Backend::PipeWire -> Backend::Closing -> Backend::Opening -> Ready.
        let reopen_start = Instant::now();
        let reopen = out.begin_open(44_100).unwrap();
        assert!(
            reopen_start.elapsed() < Duration::from_millis(200),
            "reopen begin_open blocked for {:?}",
            reopen_start.elapsed()
        );
        if matches!(reopen, OpenPoll::Pending) {
            let reopen_deadline = Instant::now() + Duration::from_secs(2);
            let mut reopened = false;
            while Instant::now() < reopen_deadline {
                match out.poll_open().unwrap() {
                    OpenPoll::Ready => {
                        reopened = true;
                        break;
                    }
                    OpenPoll::Pending => std::thread::sleep(Duration::from_millis(5)),
                }
            }
            assert!(reopened, "live PipeWire reopen to 44.1 kHz did not finish");
        }
        assert_eq!(out.shared().rate(), 44_100);
        drop(out);
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    #[test]
    #[ignore = "needs a PipeWire daemon"]
    fn live_pipewire_resume_while_opening_reactivates_stream() {
        if let Err(reason) = probe_live_pipewire_daemon() {
            require_or_skip_live_pipewire(
                "live_pipewire_resume_while_opening_reactivates_stream",
                &reason,
            );
            return;
        }
        let mut out = AudioOut::device("pf-test-r44-opening", OutConfig::default());
        out.shared().set_muted(true);
        out.shared().set_volume(0.0);
        out.shared().set_paused(true);
        out.request_pause_deactivate();
        if let Err(err) = out.begin_open(48_000) {
            require_or_skip_live_pipewire(
                "live_pipewire_resume_while_opening_reactivates_stream",
                &err.to_string(),
            );
            return;
        }
        // Wait while still in Opening until PipeWire connects paused AND RT deactivation completes
        // (pending_deactivate turns false) so Resume is guaranteed to race after deactivation
        // (R4-4).
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < wait_deadline
            && (out.shared().stream_state() != StreamState::Paused
                || out.shared().pending_deactivate())
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        if out.shared().stream_state() != StreamState::Paused {
            require_or_skip_live_pipewire(
                "live_pipewire_resume_while_opening_reactivates_stream",
                "did not reach Paused",
            );
            return;
        }
        assert!(
            !out.shared().pending_deactivate(),
            "R4-4 test setup: RT pause deactivation did not complete before resume"
        );

        // Resume while AudioOut is still in Backend::Opening, then poll_open to Ready.
        out.shared().set_paused(false);
        out.set_stream_active(true);
        let open_deadline = Instant::now() + Duration::from_secs(2);
        let mut ready = false;
        while Instant::now() < open_deadline {
            match out.poll_open() {
                Ok(OpenPoll::Ready) => {
                    ready = true;
                    break;
                }
                Ok(OpenPoll::Pending) => std::thread::sleep(Duration::from_millis(5)),
                Err(err) => {
                    require_or_skip_live_pipewire(
                        "live_pipewire_resume_while_opening_reactivates_stream",
                        &err.to_string(),
                    );
                    return;
                }
            }
        }
        assert!(ready, "R4-4 regression: stream failed to become ready after resume in Opening");

        let silence = vec![0.0f32; 4096 * CHANNELS];
        let render_deadline = Instant::now() + Duration::from_millis(600);
        while Instant::now() < render_deadline && out.shared().rendered_frames() == 0 {
            let _ = out.producer().push(&silence);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            out.shared().rendered_frames() > 0,
            "R4-4 regression: resumed stream rendered 0 frames after Resume during Opening"
        );
        drop(out);
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    #[test]
    fn d4_n3_poll_opening_connect_timeout_detaches_and_returns_connect_timeout() {
        let (mut out, cmd_rx, _ready_tx) = AudioOut::test_opening_device(OutConfig::default());
        let initial_gen = out.shared().begin_backend_gen();
        assert!(matches!(out.backend, Backend::Opening { .. }));
        if let Backend::Opening { started_at, .. } = &mut out.backend {
            *started_at = Instant::now() - CONNECT_TIMEOUT - Duration::from_millis(50);
        }
        let poll_res = out.poll_open();
        assert!(
            matches!(poll_res, Err(OutError::ConnectTimeout)),
            "D4-N3 regression: expired Opening did not return ConnectTimeout, got {poll_res:?}"
        );
        assert!(!out.shared().is_current_backend(initial_gen));
        assert_eq!(out.shared().stream_state(), StreamState::Failed);
        assert!(matches!(out.backend, Backend::Failed(_)));
        let cmds = drain_test_pw_cmds(cmd_rx);
        assert_eq!(cmds, vec![PwCmd::Quit]);
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    #[test]
    #[ignore = "needs a PipeWire daemon"]
    #[allow(clippy::too_many_lines)]
    fn d5_n4_live_pipewire_rt_process_runs_alloc_and_lock_free() {
        use crate::rt_guard::LiveRtGuardSession;

        if let Err(reason) = probe_live_pipewire_daemon() {
            require_or_skip_live_pipewire(
                "d5_n4_live_pipewire_rt_process_runs_alloc_and_lock_free",
                &reason,
            );
            return;
        }
        // Declare guard before out so out always drops and joins the RT thread before the live
        // guard slot is released, including on early returns or panics (D9-N4).
        let guard;
        let mut out = AudioOut::device("pf-test-rt-guard", OutConfig::default());
        guard = LiveRtGuardSession::start(out.shared());
        // Use -80 dBFS non-zero audio so declick and pause deactivation both run live silently.
        out.shared().set_muted(false);
        out.shared().set_volume(0.0001);
        if let Err(err) = out.begin_open(48_000) {
            require_or_skip_live_pipewire(
                "d5_n4_live_pipewire_rt_process_runs_alloc_and_lock_free",
                &err.to_string(),
            );
            return;
        }
        let open_deadline = Instant::now() + Duration::from_secs(2);
        let mut ready = false;
        while Instant::now() < open_deadline {
            match out.poll_open() {
                Ok(OpenPoll::Ready) => {
                    ready = true;
                    break;
                }
                Ok(OpenPoll::Pending) => std::thread::sleep(Duration::from_millis(5)),
                Err(err) => {
                    require_or_skip_live_pipewire(
                        "d5_n4_live_pipewire_rt_process_runs_alloc_and_lock_free",
                        &err.to_string(),
                    );
                    return;
                }
            }
        }
        assert!(ready, "live PipeWire stream did not become ready within 2s");

        // Exercise active render, volume ramp, flush declick, pause deactivation, and stale
        // silence gate live on the real PipeWire RT thread.
        let quiet_tone = vec![0.5f32; 4096 * CHANNELS];
        out.shared().set_volume(0.0002);
        let cb_deadline = Instant::now() + Duration::from_secs(3);
        let mut flushed = false;
        let mut paused_at = None;
        let mut resumed_at = None;
        let mut staled_at = None;
        while Instant::now() < cb_deadline {
            let _ = out.producer().push(&quiet_tone);
            let current_cbs = guard.callbacks();
            if !flushed && current_cbs >= 2 {
                let _ = out.flush_and_reset_clock(100_000_000);
                flushed = true;
            } else if flushed && paused_at.is_none() && current_cbs >= 5 {
                out.shared().set_paused(true);
                out.request_pause_deactivate();
                paused_at = Some((current_cbs, Instant::now()));
            } else if let Some((cbs_before_pause, pause_time)) = paused_at
                && resumed_at.is_none()
                && (out.shared().stream_state() == StreamState::Paused
                    || (current_cbs > cbs_before_pause
                        && pause_time.elapsed() >= Duration::from_millis(40))
                    || pause_time.elapsed() >= Duration::from_millis(120))
            {
                out.shared().set_paused(false);
                out.set_stream_active(true);
                resumed_at = Some(current_cbs);
            } else if let Some(cbs_before_resume) = resumed_at
                && staled_at.is_none()
                && current_cbs >= cbs_before_resume + 2
            {
                let _ = out.shared().begin_backend_gen();
                staled_at = Some(current_cbs);
            } else if let Some(cbs_before_stale) = staled_at
                && current_cbs >= cbs_before_stale + 2
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(out);
        let callbacks = guard.callbacks();
        let alloc_hits = guard.alloc_hits();
        let lock_hits = guard.lock_hits();
        let signal_calls = guard.signal_calls();
        let silence_calls = guard.silence_calls();
        assert!(flushed, "live test never reached flush declick phase");
        assert!(paused_at.is_some(), "live test never reached pause deactivate phase");
        assert!(resumed_at.is_some(), "live test never reached resume phase");
        assert!(staled_at.is_some(), "live test never reached stale-gen silence phase (D9-N3)");
        let cbs_before_stale = staled_at.unwrap();
        assert!(
            callbacks > cbs_before_stale,
            "expected at least one callback after stale_gen ({cbs_before_stale}), got {callbacks}"
        );
        assert!(signal_calls > 0, "live test never executed EventSignal::signal on RT thread");
        assert!(silence_calls > 0, "live test never executed fill_stream_silence on RT thread");
        assert!(callbacks >= 4, "expected live PipeWire RT callbacks to execute, got {callbacks}");
        assert_eq!(
            alloc_hits, 0,
            "live PipeWire .process allocated or freed {alloc_hits} times across {callbacks} callbacks"
        );
        assert_eq!(
            lock_hits, 0,
            "live PipeWire .process acquired a guarded mutex {lock_hits} times across {callbacks} callbacks"
        );
    }
}
