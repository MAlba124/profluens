//! `audioeq`, parametric biquad equalizer for stereo f32 PCM with click-free coefficient ramping.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use profluens_core::batch::Inputs;
use profluens_core::couple::Coupling;
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::format::{ConstraintDesc, FieldDesc, OfferDesc, ValueDesc};
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::time::Timestamp;

use crate::error::{AudioErrorKind, failed};
use crate::format::{
    AudioFormat, FAMILY, FIELD_CHANNELS, FIELD_RATE, FIELD_SAMPLE, SampleFormat, announce_raw,
    negotiated_audio_format,
};
use crate::layout::negotiated_layout;
use crate::trim::span_at;

pub const MAX_BANDS: usize = 16;
pub(crate) const DEFAULT_RATE: f64 = 48_000.0;
pub(crate) const RAMP_FRAMES: u32 = 1024;

pub(crate) const FREQ_MIN_HZ: f32 = 10.0;
pub(crate) const FREQ_MAX_HZ: f32 = 23_000.0;
pub(crate) const GAIN_MAX_DB: f32 = 30.0;
pub(crate) const Q_MIN: f32 = 0.05;
pub(crate) const Q_MAX: f32 = 30.0;
pub(crate) const SHELF_Q_MIN: f32 = 0.3;
pub(crate) const SHELF_Q_MAX: f32 = 1.0;

const SUBNORMAL_FLUSH: f64 = 1e-30;

const GRID_POINTS: usize = 512;
const GRID_LOW_HZ: f64 = 20.0;
const GRID_HIGH_HZ: f64 = 23_900.0;
const STEREO_CHANNELS: usize = 2;
const F32_BYTES: usize = 4;
const FRAME_BYTES: usize = STEREO_CHANNELS * F32_BYTES;

static FIELDS: [FieldDesc; 3] = [
    FieldDesc { field: FIELD_RATE, allowed: ConstraintDesc::Any, preferred: None },
    FieldDesc {
        field: FIELD_CHANNELS,
        allowed: ConstraintDesc::Eq(ValueDesc::Int(STEREO_CHANNELS as i64)),
        preferred: None,
    },
    FieldDesc {
        field: FIELD_SAMPLE,
        allowed: ConstraintDesc::Eq(ValueDesc::Id("f32")),
        preferred: None,
    },
];
static OFFERS: [OfferDesc; 1] = [OfferDesc { family: FAMILY, fields: &FIELDS }];
static SINKS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &OFFERS }];
static SRCS: [PadDesc; 1] = [PadDesc { name: "src", offers: &OFFERS }];

// Cold registry descriptor.
#[allow(clippy::disallowed_methods)]
pub static DESC: ElementDesc = ElementDesc {
    name: "audioeq",
    sinks: &SINKS,
    srcs: &SRCS,
    props: &[],
    sched: SchedHint::Passive,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: Some(|| Box::new(AudioEq::new().0)),
    io: false,
    couplings: &[Coupling::through(0, 0)],
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum BandKind {
    #[default]
    Peak,
    LowShelf,
    HighShelf,
    LowPass,
    HighPass,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Band {
    pub kind: BandKind,
    pub freq_hz: f32,
    pub gain_db: f32,
    pub q_factor: f32,
}

impl Default for Band {
    fn default() -> Self {
        Self { kind: BandKind::Peak, freq_hz: 1000.0, gain_db: 0.0, q_factor: 1.0 }
    }
}

/// Normalized biquad coefficients with `a0` divided out.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Coeffs {
    pub b0: f64,
    pub b1: f64,
    pub b2: f64,
    pub a1: f64,
    pub a2: f64,
}

impl Coeffs {
    pub const IDENTITY: Coeffs = Coeffs { b0: 1.0, b1: 0.0, b2: 0.0, a1: 0.0, a2: 0.0 };

    pub const ZERO: Coeffs = Coeffs { b0: 0.0, b1: 0.0, b2: 0.0, a1: 0.0, a2: 0.0 };

    fn minus_over(self, other: Coeffs, steps: f64) -> Coeffs {
        Coeffs {
            b0: (self.b0 - other.b0) / steps,
            b1: (self.b1 - other.b1) / steps,
            b2: (self.b2 - other.b2) / steps,
            a1: (self.a1 - other.a1) / steps,
            a2: (self.a2 - other.a2) / steps,
        }
    }

    fn add_assign(&mut self, step: Coeffs) {
        self.b0 += step.b0;
        self.b1 += step.b1;
        self.b2 += step.b2;
        self.a1 += step.a1;
        self.a2 += step.a2;
    }
}

impl Default for Coeffs {
    fn default() -> Self {
        Self::IDENTITY
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EqParams {
    pub enabled: bool,
    pub preamp_db: f32,
    pub auto_preamp: bool,
    pub bands: [Band; MAX_BANDS],
    pub count: u8,
}

impl Default for EqParams {
    fn default() -> Self {
        Self {
            enabled: false,
            preamp_db: 0.0,
            auto_preamp: true,
            bands: [Band::default(); MAX_BANDS],
            count: 0,
        }
    }
}

impl EqParams {
    pub fn bands(&self) -> &[Band] {
        &self.bands[..usize::from(self.count).min(MAX_BANDS)]
    }

    pub fn is_flat(&self) -> bool {
        if !self.enabled {
            return true;
        }
        let no_gain_change = self.preamp_db == 0.0;
        let all_bands_flat = self.bands().iter().all(|band| {
            matches!(band.kind, BandKind::Peak | BandKind::LowShelf | BandKind::HighShelf)
                && band.gain_db == 0.0
        });
        no_gain_change && all_bands_flat
    }
}

pub(crate) fn clamped_band(band: Band) -> Band {
    let finite = |value: f32, fallback: f32| if value.is_finite() { value } else { fallback };
    let (q_min, q_max) = match band.kind {
        BandKind::LowShelf | BandKind::HighShelf => (SHELF_Q_MIN, SHELF_Q_MAX),
        BandKind::Peak | BandKind::LowPass | BandKind::HighPass => (Q_MIN, Q_MAX),
    };
    Band {
        kind: band.kind,
        freq_hz: finite(band.freq_hz, 1000.0).clamp(FREQ_MIN_HZ, FREQ_MAX_HZ),
        gain_db: finite(band.gain_db, 0.0).clamp(-GAIN_MAX_DB, GAIN_MAX_DB),
        q_factor: finite(band.q_factor, 1.0).clamp(q_min, q_max),
    }
}

/// Computes RBJ cookbook biquad coefficients for `band` at `sample_rate`.
pub(crate) fn design_band(band: Band, sample_rate: f64) -> Coeffs {
    let safe_rate = sample_rate.max(1000.0);
    let band = clamped_band(band);
    if matches!(band.kind, BandKind::Peak | BandKind::LowShelf | BandKind::HighShelf)
        && band.gain_db == 0.0
    {
        return Coeffs::IDENTITY;
    }

    let freq = f64::from(band.freq_hz).min(safe_rate * 0.49);
    let omega = std::f64::consts::TAU * freq / safe_rate;
    let (sin_val, cos_val) = omega.sin_cos();
    let alpha = sin_val / (2.0 * f64::from(band.q_factor));
    let amp = 10f64.powf(f64::from(band.gain_db) / 40.0);

    let (b0, b1, b2, a0, a1, a2) = match band.kind {
        BandKind::Peak => (
            1.0 + alpha * amp,
            -2.0 * cos_val,
            1.0 - alpha * amp,
            1.0 + alpha / amp,
            -2.0 * cos_val,
            1.0 - alpha / amp,
        ),
        BandKind::LowShelf => {
            let root = 2.0 * amp.sqrt() * alpha;
            (
                amp * ((amp + 1.0) - (amp - 1.0) * cos_val + root),
                2.0 * amp * ((amp - 1.0) - (amp + 1.0) * cos_val),
                amp * ((amp + 1.0) - (amp - 1.0) * cos_val - root),
                (amp + 1.0) + (amp - 1.0) * cos_val + root,
                -2.0 * ((amp - 1.0) + (amp + 1.0) * cos_val),
                (amp + 1.0) + (amp - 1.0) * cos_val - root,
            )
        }
        BandKind::HighShelf => {
            let root = 2.0 * amp.sqrt() * alpha;
            (
                amp * ((amp + 1.0) + (amp - 1.0) * cos_val + root),
                -2.0 * amp * ((amp - 1.0) + (amp + 1.0) * cos_val),
                amp * ((amp + 1.0) + (amp - 1.0) * cos_val - root),
                (amp + 1.0) - (amp - 1.0) * cos_val + root,
                2.0 * ((amp - 1.0) - (amp + 1.0) * cos_val),
                (amp + 1.0) - (amp - 1.0) * cos_val - root,
            )
        }
        BandKind::LowPass => (
            (1.0 - cos_val) * 0.5,
            1.0 - cos_val,
            (1.0 - cos_val) * 0.5,
            1.0 + alpha,
            -2.0 * cos_val,
            1.0 - alpha,
        ),
        BandKind::HighPass => (
            (1.0 + cos_val) * 0.5,
            -(1.0 + cos_val),
            (1.0 + cos_val) * 0.5,
            1.0 + alpha,
            -2.0 * cos_val,
            1.0 - alpha,
        ),
    };

    Coeffs { b0: b0 / a0, b1: b1 / a0, b2: b2 / a0, a1: a1 / a0, a2: a2 / a0 }
}

pub(crate) fn coeffs_response_db(coeffs: Coeffs, freq_hz: f64, sample_rate: f64) -> f64 {
    let omega = std::f64::consts::TAU * freq_hz / sample_rate.max(1000.0);
    let (sin1, cos1) = omega.sin_cos();
    let (sin2, cos2) = (2.0 * omega).sin_cos();
    let num_re = coeffs.b0 + coeffs.b1 * cos1 + coeffs.b2 * cos2;
    let num_im = -(coeffs.b1 * sin1 + coeffs.b2 * sin2);
    let den_re = 1.0 + coeffs.a1 * cos1 + coeffs.a2 * cos2;
    let den_im = -(coeffs.a1 * sin1 + coeffs.a2 * sin2);
    let power =
        (num_re * num_re + num_im * num_im) / (den_re * den_re + den_im * den_im).max(1e-300);
    10.0 * power.max(1e-300).log10()
}

pub(crate) fn response_db(bands: &[Band], freq_hz: f64, sample_rate: f64) -> f64 {
    bands
        .iter()
        .map(|band| coeffs_response_db(design_band(*band, sample_rate), freq_hz, sample_rate))
        .sum()
}

pub(crate) fn log_freq(index: usize, points: usize, low_hz: f64, high_hz: f64) -> f64 {
    let span = (points.max(2) - 1) as f64;
    low_hz * (high_hz / low_hz).powf(index as f64 / span)
}

fn coeffs_slice_response_db(coeffs: &[Coeffs], freq_hz: f64, sample_rate: f64) -> f64 {
    coeffs.iter().map(|band_coeffs| coeffs_response_db(*band_coeffs, freq_hz, sample_rate)).sum()
}

pub(crate) fn applied_preamp_db(
    preamp_db: f32,
    bands: &[Band],
    sample_rate: f64,
    auto_preamp: bool,
) -> f32 {
    let clamped_preamp = if preamp_db.is_finite() {
        f64::from(preamp_db.clamp(-GAIN_MAX_DB, GAIN_MAX_DB))
    } else {
        0.0
    };
    if !auto_preamp {
        return clamped_preamp as f32;
    }
    let count = bands.len().min(MAX_BANDS);
    let mut designed = [Coeffs::IDENTITY; MAX_BANDS];
    for (slot, band) in designed[..count].iter_mut().zip(&bands[..count]) {
        *slot = design_band(*band, sample_rate);
    }
    let active_coeffs = &designed[..count];
    let high_limit = (sample_rate * 0.495).clamp(GRID_LOW_HZ + 1.0, GRID_HIGH_HZ);
    let grid = (0..GRID_POINTS).map(|idx| log_freq(idx, GRID_POINTS, GRID_LOW_HZ, high_limit));
    let centres =
        bands[..count].iter().map(|band| f64::from(clamped_band(*band).freq_hz).min(high_limit));
    let peak = grid
        .chain(centres)
        .map(|freq| coeffs_slice_response_db(active_coeffs, freq, sample_rate))
        .fold(0.0_f64, f64::max);
    let over = clamped_preamp + peak;
    if over > 0.0 { (clamped_preamp - over) as f32 } else { clamped_preamp as f32 }
}

pub(crate) fn db_to_gain(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct EqTarget {
    coeffs: [Coeffs; MAX_BANDS],
    active_bands: usize,
    gain: f64,
}

impl EqTarget {
    const IDENTITY: Self =
        Self { coeffs: [Coeffs::IDENTITY; MAX_BANDS], active_bands: 0, gain: 1.0 };

    fn from_params(params: &EqParams, sample_rate: f64) -> Self {
        if params.is_flat() {
            return Self::IDENTITY;
        }
        let mut target = Self::IDENTITY;
        let bands = params.bands();
        for (slot, band) in target.coeffs.iter_mut().zip(bands) {
            *slot = design_band(*band, sample_rate);
        }
        target.active_bands = bands.len();
        let preamp = applied_preamp_db(params.preamp_db, bands, sample_rate, params.auto_preamp);
        target.gain = db_to_gain(f64::from(preamp));
        target
    }

    fn is_identity(&self) -> bool {
        self.active_bands == 0 && (self.gain - 1.0).abs() < 1e-12
    }
}

/// Transposed direct form II stereo biquad cascade with linear coefficient ramping.
#[derive(Clone, Debug)]
struct EqChain {
    current: EqTarget,
    target: EqTarget,
    step: [Coeffs; MAX_BANDS],
    gain_step: f64,
    ramp_left: u32,
    state: [[[f64; 2]; STEREO_CHANNELS]; MAX_BANDS],
}

impl EqChain {
    fn new() -> Self {
        Self {
            current: EqTarget::IDENTITY,
            target: EqTarget::IDENTITY,
            step: [Coeffs::ZERO; MAX_BANDS],
            gain_step: 0.0,
            ramp_left: 0,
            state: [[[0.0; 2]; STEREO_CHANNELS]; MAX_BANDS],
        }
    }

    fn reset_state(&mut self) {
        self.state = [[[0.0; 2]; STEREO_CHANNELS]; MAX_BANDS];
        self.current = self.target;
        self.ramp_left = 0;
    }

    fn is_bypass(&self) -> bool {
        self.ramp_left == 0 && self.current.is_identity() && self.target.is_identity()
    }

    fn ramp_to(&mut self, next: EqTarget) {
        if next == self.target {
            return;
        }
        let active = self.current.active_bands.max(next.active_bands);
        self.current.active_bands = active;
        self.target = EqTarget { active_bands: active, ..next };
        let steps = f64::from(RAMP_FRAMES);
        for band_idx in 0..active {
            self.step[band_idx] =
                self.target.coeffs[band_idx].minus_over(self.current.coeffs[band_idx], steps);
        }
        self.gain_step = (self.target.gain - self.current.gain) / steps;
        self.ramp_left = RAMP_FRAMES;
    }

    fn process_frame(&mut self, frame: &mut [u8; FRAME_BYTES]) {
        let gain = self.current.gain;
        let active = self.current.active_bands;
        for ch_idx in 0..STEREO_CHANNELS {
            let offset = ch_idx * F32_BYTES;
            let raw = f32::from_le_bytes([
                frame[offset],
                frame[offset + 1],
                frame[offset + 2],
                frame[offset + 3],
            ]);
            let mut sample = if raw.is_finite() { f64::from(raw) * gain } else { 0.0 };
            for band_idx in 0..active {
                let coeffs = self.current.coeffs[band_idx];
                let delay = &mut self.state[band_idx][ch_idx];
                let out = coeffs.b0 * sample + delay[0];
                delay[0] = coeffs.b1 * sample - coeffs.a1 * out + delay[1];
                delay[1] = coeffs.b2 * sample - coeffs.a2 * out;
                sample = out;
            }
            let out_f32 = if sample.is_finite() { sample as f32 } else { 0.0 };
            frame[offset..offset + F32_BYTES].copy_from_slice(&out_f32.to_le_bytes());
        }
    }

    fn sanitize_state(&mut self) {
        let active = self.current.active_bands;
        for band_state in &mut self.state[..active] {
            for ch_state in band_state.iter_mut() {
                for slot in ch_state.iter_mut() {
                    if !slot.is_finite() || slot.abs() < SUBNORMAL_FLUSH {
                        *slot = 0.0;
                    }
                }
            }
        }
    }

    fn process_steady_frames(&mut self, frames: &mut [[u8; FRAME_BYTES]]) {
        let gain = self.current.gain;
        let active = self.current.active_bands;
        if active == 0 {
            for frame in frames {
                let left_raw = f32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]);
                let right_raw = f32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]);
                let left_out =
                    if left_raw.is_finite() { (f64::from(left_raw) * gain) as f32 } else { 0.0 };
                let right_out =
                    if right_raw.is_finite() { (f64::from(right_raw) * gain) as f32 } else { 0.0 };
                frame[0..4].copy_from_slice(&left_out.to_le_bytes());
                frame[4..8].copy_from_slice(&right_out.to_le_bytes());
            }
            return;
        }
        // Process 128-frame stack tiles band-by-band so coefficients and TDF-II delay registers
        // stay in local scalar registers across the inner loop without mutating self.state (PW-L4).
        const TILE_FRAMES: usize = 128;
        let mut left_tile = [0.0f64; TILE_FRAMES];
        let mut right_tile = [0.0f64; TILE_FRAMES];
        for tile in frames.chunks_mut(TILE_FRAMES) {
            let count = tile.len();
            for (idx, frame) in tile.iter().enumerate() {
                let left_raw = f32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]);
                let right_raw = f32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]);
                left_tile[idx] =
                    if left_raw.is_finite() { f64::from(left_raw) * gain } else { 0.0 };
                right_tile[idx] =
                    if right_raw.is_finite() { f64::from(right_raw) * gain } else { 0.0 };
            }
            for band_idx in 0..active {
                let band_coeffs = self.current.coeffs[band_idx];
                let b0 = band_coeffs.b0;
                let b1 = band_coeffs.b1;
                let b2 = band_coeffs.b2;
                let a1 = band_coeffs.a1;
                let a2 = band_coeffs.a2;
                let mut left_z1 = self.state[band_idx][0][0];
                let mut left_z2 = self.state[band_idx][0][1];
                let mut right_z1 = self.state[band_idx][1][0];
                let mut right_z2 = self.state[band_idx][1][1];
                for idx in 0..count {
                    let in_l = left_tile[idx];
                    let out_l = b0 * in_l + left_z1;
                    left_z1 = b1 * in_l - a1 * out_l + left_z2;
                    left_z2 = b2 * in_l - a2 * out_l;
                    left_tile[idx] = out_l;

                    let in_r = right_tile[idx];
                    let out_r = b0 * in_r + right_z1;
                    right_z1 = b1 * in_r - a1 * out_r + right_z2;
                    right_z2 = b2 * in_r - a2 * out_r;
                    right_tile[idx] = out_r;
                }
                self.state[band_idx][0][0] = left_z1;
                self.state[band_idx][0][1] = left_z2;
                self.state[band_idx][1][0] = right_z1;
                self.state[band_idx][1][1] = right_z2;
            }
            for (idx, frame) in tile.iter_mut().enumerate() {
                let left_val = left_tile[idx];
                let right_val = right_tile[idx];
                let left_f32 = if left_val.is_finite() { left_val as f32 } else { 0.0 };
                let right_f32 = if right_val.is_finite() { right_val as f32 } else { 0.0 };
                frame[0..4].copy_from_slice(&left_f32.to_le_bytes());
                frame[4..8].copy_from_slice(&right_f32.to_le_bytes());
            }
        }
    }

    fn process_stereo_f32(&mut self, bytes: &mut [u8]) {
        if self.is_bypass() {
            return;
        }
        let frames = bytes.as_chunks_mut::<FRAME_BYTES>().0;
        if self.ramp_left == 0 {
            self.process_steady_frames(frames);
        } else {
            let ramp_count = frames.len().min(self.ramp_left as usize);
            for frame in &mut frames[..ramp_count] {
                self.advance_ramp();
                self.process_frame(frame);
            }
            if ramp_count < frames.len() && !self.is_bypass() {
                self.process_steady_frames(&mut frames[ramp_count..]);
            }
        }
        self.sanitize_state();
    }

    fn advance_ramp(&mut self) {
        self.ramp_left -= 1;
        if self.ramp_left == 0 {
            let trimmed_active = self
                .target
                .coeffs
                .iter()
                .rposition(|coeffs| *coeffs != Coeffs::IDENTITY)
                .map_or(0, |last| last + 1);
            self.current = EqTarget { active_bands: trimmed_active, ..self.target };
            self.target.active_bands = trimmed_active;
            for slot in &mut self.state[trimmed_active..MAX_BANDS] {
                *slot = [[0.0; 2]; STEREO_CHANNELS];
            }
            return;
        }
        let active = self.current.active_bands;
        for band_idx in 0..active {
            self.current.coeffs[band_idx].add_assign(self.step[band_idx]);
        }
        self.current.gain += self.gain_step;
    }
}

struct EqShared {
    params: Mutex<EqParams>,
    generation: AtomicU64,
}

/// Thread-safe live handle for updating `AudioEq` parameters without pausing playback.
#[derive(Clone)]
pub struct EqHandle {
    shared: Arc<EqShared>,
}

impl EqHandle {
    // Cold constructor.
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn new(initial: EqParams) -> Self {
        Self {
            shared: Arc::new(EqShared {
                params: Mutex::new(initial),
                generation: AtomicU64::new(1),
            }),
        }
    }

    pub fn set_params(&self, params: EqParams) {
        {
            let mut guard = self.shared.params.lock().unwrap_or_else(|err| err.into_inner());
            *guard = params;
        }
        self.shared.generation.fetch_add(1, Ordering::AcqRel);
    }

    pub fn params(&self) -> EqParams {
        *self.shared.params.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn generation(&self) -> u64 {
        self.shared.generation.load(Ordering::Acquire)
    }
}

pub struct AudioEq {
    handle: EqHandle,
    seen_gen: u64,
    input: Option<AudioFormat>,
    layout: Option<u64>,
    chain: EqChain,
    carry: Vec<u8>,
}

impl AudioEq {
    pub const IN: SinkPad = SinkPad(0);
    pub const OUT: SrcPad = SrcPad(0);

    // Cold constructor.
    #[allow(clippy::disallowed_methods)]
    pub fn new() -> (Self, EqHandle) {
        Self::with_params(EqParams::default())
    }

    // Cold constructor.
    #[allow(clippy::disallowed_methods)]
    pub fn with_params(initial: EqParams) -> (Self, EqHandle) {
        let handle = EqHandle::new(initial);
        let elem = Self {
            handle: handle.clone(),
            seen_gen: 0,
            input: None,
            layout: None,
            chain: EqChain::new(),
            carry: Vec::with_capacity(FRAME_BYTES),
        };
        (elem, handle)
    }

    fn sync_params(&mut self, snap_if_first: bool) {
        let current_gen = self.handle.generation();
        if current_gen == self.seen_gen {
            return;
        }
        let sample_rate = self.input.map_or(DEFAULT_RATE, |fmt| f64::from(fmt.sample_rate));
        let params = self.handle.params();
        let target = EqTarget::from_params(&params, sample_rate);
        if snap_if_first && self.seen_gen == 0 {
            self.chain.current = target;
            self.chain.target = target;
            self.chain.ramp_left = 0;
        } else {
            self.chain.ramp_to(target);
        }
        self.seen_gen = current_gen;
    }

    fn learn_format(&mut self, ctx: &mut Ctx) {
        let Some(fmt) = negotiated_audio_format(ctx, Self::IN) else {
            return;
        };
        let layout = negotiated_layout(ctx, Self::IN);
        if self.input == Some(fmt) && self.layout == layout {
            return;
        }
        self.input = Some(fmt);
        self.layout = layout;
        self.carry.clear();
        self.chain.reset_state();
        self.seen_gen = 0;
        self.sync_params(true);
        announce_raw(ctx, Self::OUT, fmt, layout);
    }

    fn emit_filtered(
        &mut self,
        ctx: &mut Ctx,
        data: &[u8],
        base_pts: Timestamp,
    ) -> Result<(), Error> {
        let rate = self.input.map_or(DEFAULT_RATE as u32, |fmt| fmt.sample_rate);
        let combined_len = self.carry.len() + data.len();
        let aligned_len = combined_len - (combined_len % FRAME_BYTES);
        if aligned_len == 0 {
            self.carry.extend_from_slice(data);
            return Ok(());
        }

        let head_len = self.carry.len();
        let mut offset = 0usize;
        while offset < aligned_len {
            let mut out_buf = ctx.alloc();
            let cap = out_buf.memory.capacity();
            let max_bytes = (cap / FRAME_BYTES) * FRAME_BYTES;
            if max_bytes == 0 {
                return Err(failed(
                    ctx,
                    DESC.name,
                    AudioErrorKind::SlotTooSmall { capacity: cap, stride: FRAME_BYTES },
                ));
            }
            let chunk_len = max_bytes.min(aligned_len - offset);
            let dst = &mut out_buf.memory.as_mut_full()[..chunk_len];
            copy_concat(&self.carry, data, offset, dst);
            self.chain.process_stereo_f32(dst);
            out_buf.memory.set_len(chunk_len);
            (out_buf.pts, out_buf.duration) =
                span_at(base_pts, offset / FRAME_BYTES, chunk_len / FRAME_BYTES, rate);
            ctx.out(Self::OUT).push(out_buf);
            offset += chunk_len;
        }

        let tail_start = aligned_len.saturating_sub(head_len);
        self.carry.clear();
        if tail_start < data.len() {
            self.carry.extend_from_slice(&data[tail_start..]);
        }
        Ok(())
    }
}

impl Element for AudioEq {
    fn desc(&self) -> &'static ElementDesc {
        &DESC
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        self.carry.clear();
        self.chain.reset_state();
        self.learn_format(ctx);
        self.sync_params(true);
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        self.learn_format(ctx);
        self.sync_params(false);
        while let Some(mut buf) = inputs.pop() {
            if self.chain.is_bypass() && self.carry.is_empty() {
                ctx.out(Self::OUT).push(buf);
                continue;
            }
            if let Some(fmt) = self.input
                && (fmt.channels as usize != STEREO_CHANNELS || fmt.format != SampleFormat::F32)
            {
                ctx.out(Self::OUT).push(buf);
                continue;
            }
            let data_len = buf.memory.len();
            if self.carry.is_empty() && data_len.is_multiple_of(FRAME_BYTES) {
                if data_len == 0 {
                    ctx.out(Self::OUT).push(buf);
                    continue;
                }
                // Only mutate in-place when buffer memory is uniquely owned, sending shared
                // buffers to emit_filtered without triggering copy-on-write (D-N5, D-N8).
                if buf.memory.is_unique() {
                    let dst = buf.memory.as_mut_full();
                    if dst.len() >= data_len {
                        self.chain.process_stereo_f32(&mut dst[..data_len]);
                        ctx.out(Self::OUT).push(buf);
                        continue;
                    }
                }
            }
            self.emit_filtered(ctx, buf.memory.data(), buf.pts)?;
        }
        Ok(Flow::Ok)
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        match event {
            Event::FormatChange(_) => self.learn_format(ctx),
            Event::FlushStart => {
                self.carry.clear();
                self.chain.reset_state();
            }
            _ => {}
        }
        Ok(())
    }
}

fn copy_concat(head: &[u8], body: &[u8], offset: usize, dst: &mut [u8]) {
    let mut written = 0;
    if offset < head.len() {
        written = (head.len() - offset).min(dst.len());
        dst[..written].copy_from_slice(&head[offset..offset + written]);
    }
    if written < dst.len() {
        let body_off = offset.saturating_sub(head.len());
        let need = dst.len() - written;
        dst[written..].copy_from_slice(&body[body_off..body_off + need]);
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::unwrap_used)]
mod tests {
    use super::*;
    use profluens_core::harness::Harness;

    #[test]
    fn cookbook_peaking_and_response_match_reference() {
        let peak = Band { kind: BandKind::Peak, freq_hz: 1000.0, gain_db: 6.0, q_factor: 1.0 };
        let coeffs = design_band(peak, DEFAULT_RATE);
        assert!((coeffs.b0 - 1.043_953_087_0).abs() < 1e-7);
        assert!((coeffs.a1 - (-1.895_320_723_9)).abs() < 1e-7);
        assert!((response_db(&[peak], 1000.0, DEFAULT_RATE) - 6.0).abs() < 1e-4);
        assert!(response_db(&[peak], 20.0, DEFAULT_RATE).abs() < 0.05);

        let preamp = applied_preamp_db(0.0, &[peak], DEFAULT_RATE, true);
        assert!((preamp - (-6.0)).abs() < 0.05);
    }

    #[test]
    fn flat_eq_bypasses_and_active_eq_attenuates_sine() {
        let (eq_elem, handle) = AudioEq::new();
        let mut harness = Harness::new(eq_elem);
        let fields = [
            (FIELD_RATE, ValueDesc::Int(48_000)),
            (FIELD_CHANNELS, ValueDesc::Int(2)),
            (FIELD_SAMPLE, ValueDesc::Id("f32")),
        ];
        harness.fix_sink_format(AudioEq::IN, FAMILY, &fields);

        // 1920 frames = 40 exact cycles of 1 kHz at 48 kHz (phase-continuous across blocks).
        let frames = 1920usize;
        let mut sine_bytes = Vec::with_capacity(frames * FRAME_BYTES);
        for frame_idx in 0..frames {
            let phase = std::f64::consts::TAU * 1000.0 * frame_idx as f64 / DEFAULT_RATE;
            let sample = (phase.sin() * 0.5) as f32;
            sine_bytes.extend_from_slice(&sample.to_le_bytes());
            sine_bytes.extend_from_slice(&sample.to_le_bytes());
        }

        // Disabled EQ passes samples bit-identical.
        let mut flat_buf = harness.alloc(&sine_bytes);
        flat_buf.pts = Timestamp::ZERO;
        harness.push(flat_buf).unwrap();
        let flat_out = harness.pull(AudioEq::OUT).unwrap();
        assert_eq!(flat_out.memory.data(), sine_bytes.as_slice());

        // Cut 1 kHz by -12 dB (no auto-preamp change needed for cuts).
        let mut params =
            EqParams { enabled: true, auto_preamp: true, count: 1, ..EqParams::default() };
        params.bands[0] =
            Band { kind: BandKind::Peak, freq_hz: 1000.0, gain_db: -12.0, q_factor: 1.0 };
        handle.set_params(params);

        // Push two blocks so the 1024-frame ramp completes and steady-state is reached.
        let mut active_buf_one = harness.alloc(&sine_bytes);
        active_buf_one.pts = Timestamp::from_millis(50);
        harness.push(active_buf_one).unwrap();
        while harness.pull(AudioEq::OUT).is_some() {}

        let mut active_buf_two = harness.alloc(&sine_bytes);
        active_buf_two.pts = Timestamp::from_millis(100);
        harness.push(active_buf_two).unwrap();
        let mut last_out = None;
        while let Some(chunk_out) = harness.pull(AudioEq::OUT) {
            last_out = Some(chunk_out);
        }
        let filtered_out = last_out.unwrap();

        let mut peak_amp = 0.0f32;
        for chunk in filtered_out.memory.data().as_chunks::<FRAME_BYTES>().0 {
            let left = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]).abs();
            if left > peak_amp {
                peak_amp = left;
            }
        }
        // Input amplitude was 0.5 and -12 dB is ~0.251x (~0.125).
        assert!(
            (peak_amp - 0.125).abs() < 0.02,
            "expected ~0.125 after -12 dB cut, got {peak_amp}"
        );
    }

    #[test]
    fn shelf_and_pass_filters_match_expected_responses_and_nyquist_clamp() {
        let low_shelf =
            Band { kind: BandKind::LowShelf, freq_hz: 200.0, gain_db: 6.0, q_factor: 0.707 };
        assert!((response_db(&[low_shelf], 25.0, DEFAULT_RATE) - 6.0).abs() < 0.2);
        assert!(response_db(&[low_shelf], 10_000.0, DEFAULT_RATE).abs() < 0.1);

        let high_shelf =
            Band { kind: BandKind::HighShelf, freq_hz: 4000.0, gain_db: -6.0, q_factor: 0.707 };
        assert!(response_db(&[high_shelf], 100.0, DEFAULT_RATE).abs() < 0.1);
        assert!((response_db(&[high_shelf], 16_000.0, DEFAULT_RATE) - (-6.0)).abs() < 0.5);

        let low_pass = Band {
            kind: BandKind::LowPass,
            freq_hz: 1000.0,
            gain_db: 0.0,
            q_factor: std::f32::consts::FRAC_1_SQRT_2,
        };
        assert!((response_db(&[low_pass], 1000.0, DEFAULT_RATE) - (-3.01)).abs() < 0.05);
        let lp_oct = response_db(&[low_pass], 2000.0, DEFAULT_RATE)
            - response_db(&[low_pass], 4000.0, DEFAULT_RATE);
        assert!((lp_oct - 12.0).abs() < 1.5, "low-pass slope {lp_oct} dB/oct");

        let high_pass = Band {
            kind: BandKind::HighPass,
            freq_hz: 1000.0,
            gain_db: 0.0,
            q_factor: std::f32::consts::FRAC_1_SQRT_2,
        };
        assert!((response_db(&[high_pass], 1000.0, DEFAULT_RATE) - (-3.01)).abs() < 0.05);
        let hp_oct = response_db(&[high_pass], 500.0, DEFAULT_RATE)
            - response_db(&[high_pass], 250.0, DEFAULT_RATE);
        assert!((hp_oct - 12.0).abs() < 1.5, "high-pass slope {hp_oct} dB/oct");

        // Shelf Q is clamped so extreme values do not produce huge overshoot.
        let clamped_shelf = clamped_band(Band {
            kind: BandKind::LowShelf,
            freq_hz: 200.0,
            gain_db: 6.0,
            q_factor: 30.0,
        });
        assert!((clamped_shelf.q_factor - SHELF_Q_MAX).abs() < 1e-6);

        // Band above Nyquist at 44.1 kHz stays finite and stable.
        let high_band =
            Band { kind: BandKind::Peak, freq_hz: 23_000.0, gain_db: 6.0, q_factor: 1.0 };
        let nyq_coeffs = design_band(high_band, 44_100.0);
        assert!(
            nyq_coeffs.b0.is_finite() && nyq_coeffs.a1.is_finite() && nyq_coeffs.a2.is_finite()
        );
    }

    #[test]
    fn ramp_is_continuous_supports_retarget_and_returns_to_bypass() {
        let mut chain = EqChain::new();
        let mut boost =
            EqParams { enabled: true, auto_preamp: false, count: 1, ..EqParams::default() };
        boost.bands[0] =
            Band { kind: BandKind::Peak, freq_hz: 1000.0, gain_db: -6.0, q_factor: 1.0 };
        chain.ramp_to(EqTarget::from_params(&boost, DEFAULT_RATE));

        // Process half the ramp with a DC signal and verify smooth transitions.
        let mut block = Vec::with_capacity(512 * FRAME_BYTES);
        for _ in 0..512 {
            block.extend_from_slice(&0.5f32.to_le_bytes());
            block.extend_from_slice(&0.5f32.to_le_bytes());
        }
        chain.process_stereo_f32(&mut block);
        let mut prev = 0.5f32;
        let mut max_delta = 0.0f32;
        for chunk in block.as_chunks::<FRAME_BYTES>().0 {
            let sample = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            max_delta = max_delta.max((sample - prev).abs());
            prev = sample;
        }
        assert!(max_delta < 0.05, "ramp discontinuity {max_delta}");

        // Retarget mid-ramp back to disabled and finish ramping.
        chain.ramp_to(EqTarget::IDENTITY);
        let mut tail = vec![0u8; (RAMP_FRAMES as usize + 64) * FRAME_BYTES];
        chain.process_stereo_f32(&mut tail);
        assert!(chain.is_bypass());
        assert_eq!(chain.current.active_bands, 0);
        assert_eq!(chain.state[0], [[0.0; 2]; STEREO_CHANNELS]);
    }

    #[test]
    fn ragged_carry_buffers_preserve_alignment_and_pts() {
        let mut params =
            EqParams { enabled: true, auto_preamp: false, preamp_db: -6.0, ..EqParams::default() };
        params.count = 0;
        let (eq_elem, _handle) = AudioEq::with_params(params);
        let mut harness = Harness::new(eq_elem);
        let fields = [
            (FIELD_RATE, ValueDesc::Int(48_000)),
            (FIELD_CHANNELS, ValueDesc::Int(2)),
            (FIELD_SAMPLE, ValueDesc::Id("f32")),
        ];
        harness.fix_sink_format(AudioEq::IN, FAMILY, &fields);

        let mut source = Vec::with_capacity(4 * FRAME_BYTES);
        for idx in 0..4usize {
            let sample = (idx + 1) as f32 * 0.2;
            source.extend_from_slice(&sample.to_le_bytes());
            source.extend_from_slice(&sample.to_le_bytes());
        }
        // Split 32 bytes into 3, 5, 13, 11 byte ragged chunks.
        let slices = [&source[0..3], &source[3..8], &source[8..21], &source[21..32]];
        let mut collected = Vec::new();
        for (idx, chunk) in slices.iter().enumerate() {
            let mut buf = harness.alloc(chunk);
            buf.pts = Timestamp::from_micros(idx as u64 * 100);
            harness.push(buf).unwrap();
            while let Some(out) = harness.pull(AudioEq::OUT) {
                collected.extend_from_slice(out.memory.data());
            }
        }
        assert_eq!(collected.len(), source.len());
        let expected_gain = db_to_gain(-6.0) as f32;
        for (idx, frame) in collected.as_chunks::<FRAME_BYTES>().0.iter().enumerate() {
            let got = f32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]);
            let want = (idx + 1) as f32 * 0.2 * expected_gain;
            assert!((got - want).abs() < 1e-4, "frame {idx}: got {got}, want {want}");
        }
    }

    #[test]
    fn sample_rate_change_resnaps_and_resets_state() {
        let mut params =
            EqParams { enabled: true, auto_preamp: false, count: 1, ..EqParams::default() };
        params.bands[0] =
            Band { kind: BandKind::Peak, freq_hz: 1000.0, gain_db: 6.0, q_factor: 1.0 };
        let (eq_elem, _handle) = AudioEq::with_params(params);
        let mut harness = Harness::new(eq_elem);
        let fields_48 = [
            (FIELD_RATE, ValueDesc::Int(48_000)),
            (FIELD_CHANNELS, ValueDesc::Int(2)),
            (FIELD_SAMPLE, ValueDesc::Id("f32")),
        ];
        harness.fix_sink_format(AudioEq::IN, FAMILY, &fields_48);
        let mut buf = harness.alloc(&[0u8; 16 * FRAME_BYTES]);
        buf.pts = Timestamp::ZERO;
        harness.push(buf).unwrap();
        let _ = harness.pull(AudioEq::OUT);

        let fields_44 = [
            (FIELD_RATE, ValueDesc::Int(44_100)),
            (FIELD_CHANNELS, ValueDesc::Int(2)),
            (FIELD_SAMPLE, ValueDesc::Id("f32")),
        ];
        harness.fix_sink_format(AudioEq::IN, FAMILY, &fields_44);
        let mut buf2 = harness.alloc(&[0u8; 16 * FRAME_BYTES]);
        buf2.pts = Timestamp::from_millis(10);
        harness.push(buf2).unwrap();
        let out = harness.pull(AudioEq::OUT).unwrap();
        assert_eq!(out.memory.len(), 16 * FRAME_BYTES);
    }

    #[test]
    fn non_finite_input_recovers_immediately() {
        let mut chain = EqChain::new();
        let mut params =
            EqParams { enabled: true, auto_preamp: false, count: 1, ..EqParams::default() };
        params.bands[0] =
            Band { kind: BandKind::Peak, freq_hz: 1000.0, gain_db: 6.0, q_factor: 2.0 };
        let target = EqTarget::from_params(&params, DEFAULT_RATE);
        chain.current = target;
        chain.target = target;

        let mut bytes = Vec::with_capacity(64 * FRAME_BYTES);
        bytes.extend_from_slice(&f32::INFINITY.to_le_bytes());
        bytes.extend_from_slice(&f32::NAN.to_le_bytes());
        for idx in 1..64usize {
            let phase = std::f64::consts::TAU * 1000.0 * idx as f64 / DEFAULT_RATE;
            let val = (phase.sin() * 0.25) as f32;
            bytes.extend_from_slice(&val.to_le_bytes());
            bytes.extend_from_slice(&val.to_le_bytes());
        }
        chain.process_stereo_f32(&mut bytes);
        for (idx, frame) in bytes.as_chunks::<FRAME_BYTES>().0.iter().enumerate() {
            let left = f32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]);
            let right = f32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]);
            assert!(left.is_finite() && right.is_finite(), "frame {idx} non-finite");
        }
    }

    #[test]
    fn auto_preamp_handles_overlapping_boosts_and_manual_positive_preamp() {
        let bands = [
            Band { kind: BandKind::Peak, freq_hz: 1000.0, gain_db: 6.0, q_factor: 0.7 },
            Band { kind: BandKind::Peak, freq_hz: 1200.0, gain_db: 6.0, q_factor: 0.7 },
        ];
        let auto_only = applied_preamp_db(0.0, &bands, DEFAULT_RATE, true);
        assert!(
            auto_only < -9.0,
            "expected strong attenuation for overlapping boosts, got {auto_only}"
        );

        let manual_plus_auto = applied_preamp_db(4.0, &bands, DEFAULT_RATE, true);
        assert!(
            (manual_plus_auto - auto_only).abs() < 0.05,
            "manual positive preamp should be offset so peak stays <= 0 dB"
        );
    }

    #[test]
    fn shared_input_buffer_filters_without_panicking_when_cow_refused() {
        use profluens_core::buffer::{Buffer, BufferFlags};
        use profluens_core::id::FormatId;
        use profluens_core::memory::{Pool, with_heap_refused};

        let mut params =
            EqParams { enabled: true, auto_preamp: false, preamp_db: -6.0, ..EqParams::default() };
        params.bands[0] =
            Band { kind: BandKind::Peak, freq_hz: 1000.0, gain_db: 3.0, q_factor: 1.0 };
        params.count = 1;
        let (eq, _handle) = AudioEq::with_params(params);
        let mut harness = Harness::new(eq);
        let fields = [
            (FIELD_RATE, ValueDesc::Int(48_000)),
            (FIELD_CHANNELS, ValueDesc::Int(2)),
            (FIELD_SAMPLE, ValueDesc::Id("f32")),
        ];
        harness.fix_sink_format(AudioEq::IN, FAMILY, &fields);

        // Warm up AudioEq's output pool so its slab is mapped before refusing new heap maps.
        let warmup_a = harness.alloc(&[0u8; 4]);
        harness.push(warmup_a).unwrap();
        let warmup_b = harness.alloc(&[0u8; 4]);
        harness.push(warmup_b).unwrap();
        drop(harness.pull(AudioEq::OUT));

        let mut pcm = Vec::with_capacity(256 * FRAME_BYTES);
        for idx in 0..256usize {
            let sample = ((idx as f32) * 0.05).sin() * 0.5;
            pcm.extend_from_slice(&sample.to_le_bytes());
            pcm.extend_from_slice(&sample.to_le_bytes());
        }
        // Build a shared buffer from a 1-slot pool (0 free slots) and force heap refusal so any
        // attempt to call as_mut_full() fails CoW (D-N5, D-N8).
        let input_pool = Pool::bounded(pcm.len(), 1);
        let mut input_mem = input_pool.acquire();
        input_mem.as_mut_full()[..pcm.len()].copy_from_slice(&pcm);
        input_mem.set_len(pcm.len());
        let shared_clone = input_mem.clone();
        assert!(!input_mem.is_unique());
        let shared_buf = Buffer {
            memory: input_mem,
            pts: Timestamp::ZERO,
            dts: Timestamp::NONE,
            duration: Timestamp::NONE,
            flags: BufferFlags::empty(),
            format: FormatId(0),
            sync: None,
        };

        let push_res = with_heap_refused(|| harness.push(shared_buf));
        assert!(push_res.is_ok(), "shared buffer triggered CoW refusal ({push_res:?})");
        let out = harness.pull(AudioEq::OUT).expect("filtered output");
        assert_eq!(out.memory.len(), pcm.len());
        assert_eq!(shared_clone.data(), pcm.as_slice(), "shared input was mutated");
        assert_ne!(out.memory.data(), pcm.as_slice(), "output was not filtered");
    }
}
