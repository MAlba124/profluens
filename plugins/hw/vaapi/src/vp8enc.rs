//! `vaapivp8enc`, VA-API VP8 encode. The driver writes the whole frame, so there are
//! no packed headers. `qp` is the quantizer index (0..127, RFC 6386 section 9.6).

use profluens_core::batch::Inputs;
use profluens_core::ctx::Ctx;
use profluens_core::element::{Element, ElementDesc, Flow, PadDesc};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::format::OfferDesc;
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::log;
use profluens_core::log::Level;

use crate::enc::{self, EncEngine, FrameBufs, InFormat, Stamp};
use crate::encshell::{
    self, BYTES, EIGHT_SINKS, Incoming, OUT_FIELDS, RATE_PROPS, Rate, SAME_SIZE, Shell,
};
use crate::error::VaapiErrorKind as K;
use crate::ffi;
use crate::va::{self, Buffer as VaBuffer, Display, SurfaceFormat};

static SRC_OFFERS: [OfferDesc; 2] =
    [OfferDesc { family: "vp8", fields: &OUT_FIELDS }, OfferDesc::any("bytes")];

static SRCS: [PadDesc; 1] = [PadDesc { name: "src", offers: &SRC_OFFERS }];

// Cold: make_default boxes one element when the registry builds the default, not per-frame.
#[allow(clippy::disallowed_methods)]
pub(crate) static DESC: ElementDesc = ElementDesc {
    props: &RATE_PROPS,
    couplings: &SAME_SIZE,
    ..encshell::desc("vaapivp8enc", &EIGHT_SINKS, &SRCS, Some(|| Box::new(VaapiVp8Enc::new())))
};

/// The largest quantizer index and the longest GOP.
const QINDEX_MAX: u8 = 127;
const GOP_MAX: u32 = 1024;

struct Session {
    engine: EncEngine,
    gop_pos: u32,
}

pub struct VaapiVp8Enc {
    // Field order is drop order, the session goes before the display it lives on.
    session: Option<Session>,
    sh: Shell,
    rate: Rate,
    bytes_out: bool,
    bufs: FrameBufs,
}

// SAFETY: `SchedHint::Active` single-thread confinement, as for the other VA
// elements, the raw `VADisplay` never leaves this element's scheduler thread.
unsafe impl Send for VaapiVp8Enc {}

/// `VAEncPictureParameterBufferVP8.pic_flags` bit positions, va_enc_vp8.h in declaration
/// order from bit 0.
const PF_FRAME_TYPE_INTER: u32 = 1;
const PF_SHOW_FRAME: u32 = 1 << 4;
const PF_REFRESH_GOLDEN: u32 = 1 << 19;
const PF_REFRESH_ALTERNATE: u32 = 1 << 20;
const PF_REFRESH_LAST: u32 = 1 << 21;
/// Two bits, 1 is LAST (RFC 6386 section 9.7.2).
const PF_COPY_LAST_TO_GOLDEN: u32 = 1 << 22;
const PF_COPY_LAST_TO_ALTERNATE: u32 = 1 << 24;
const PF_MB_NO_COEFF_SKIP: u32 = 1 << 28;

/// The picture flag word: LAST tracks the newest frame, GOLDEN and ALTREF copy it, and a
/// key frame refreshes all three (section 9.7).
fn pic_flags(is_kf: bool) -> u32 {
    let mut v = PF_SHOW_FRAME | PF_MB_NO_COEFF_SKIP;
    if is_kf {
        v |= PF_REFRESH_GOLDEN | PF_REFRESH_ALTERNATE | PF_REFRESH_LAST;
    } else {
        v |= PF_FRAME_TYPE_INTER
            | PF_REFRESH_LAST
            | PF_COPY_LAST_TO_GOLDEN
            | PF_COPY_LAST_TO_ALTERNATE;
    }
    v
}

#[cfg(test)]
impl crate::enc_eos::Stage for VaapiVp8Enc {
    fn staged(&mut self) -> &mut enc::Staged {
        &mut self.sh.staged
    }
}

impl Default for VaapiVp8Enc {
    fn default() -> Self {
        Self::new()
    }
}

impl VaapiVp8Enc {
    pub const IN: SinkPad = encshell::IN;
    pub const OUT: SrcPad = encshell::OUT;

    pub fn new() -> Self {
        VaapiVp8Enc {
            session: None,
            sh: Shell::new(DESC.name),
            rate: Rate::new(40, QINDEX_MAX, GOP_MAX),
            bytes_out: false,
            bufs: FrameBufs::new(),
        }
    }

    pub fn with_qindex(mut self, q: u8) -> Self {
        self.rate.set_qp(q);
        self
    }

    pub fn with_gop(mut self, gop: u32) -> Self {
        self.rate.set_gop(gop);
        self
    }

    pub fn with_bitrate(mut self, kbps: u32) -> Self {
        self.rate.kbps = kbps;
        self
    }

    pub fn with_hrd_ms(mut self, ms: u32) -> Self {
        self.rate.set_hrd_ms(ms);
        self
    }

    fn ensure_session(&mut self, ctx: &mut Ctx, fmt: InFormat) -> bool {
        if let Some(s) = &self.session {
            if s.engine.codes(fmt) {
                return true;
            }
            log!(&*ctx, Level::Debug, "reinit", width = fmt.width, height = fmt.height);
            self.session = None;
        }
        let Some(display) = &self.sh.display else {
            return false;
        };
        let engine = EncEngine::new(
            display,
            ffi::VAProfileVP8Version0_3,
            ffi::VAEntrypointEncSlice,
            self.rate.mode(),
            SurfaceFormat::NV12,
            fmt.width,
            fmt.height,
            16, // VP8 codes whole macroblocks (RFC 6386 section 2)
        );
        match engine {
            Ok(engine) => self.session = Some(Session { engine, gop_pos: 0 }),
            Err(e) => {
                self.sh.warn(ctx, K::SessionSetup(e));
                return false;
            }
        }
        log!(&*ctx, Level::Info, "session", width = fmt.width, height = fmt.height);
        self.rate.log(ctx);
        self.sh.announce(ctx, if self.bytes_out { BYTES } else { "vp8" }, fmt);
        true
    }

    fn encode(&mut self, ctx: &mut Ctx, data: &[u8], due: Incoming<'_>) -> Result<(), Error> {
        let (Some(fmt), Some(display), Some(s)) =
            (self.sh.in_fmt, &self.sh.display, &mut self.session)
        else {
            return Ok(());
        };
        let key = s.gop_pos == 0;
        let coded = match encode_one(display, s, fmt, key, &self.rate, data, &mut self.bufs) {
            Ok(coded) => coded,
            Err(e) => {
                self.sh.warn(ctx, K::Encode(e));
                return Ok(());
            }
        };
        self.rate.dirty = false; // the RC/HRD update rode this frame's submission
        let stamp = Stamp { pts: due.pts, duration: due.duration, key, preview: false };
        if self.sh.send(ctx, &mut s.engine, coded, stamp)? {
            s.engine.advance_recon();
            s.gop_pos = (s.gop_pos + 1) % self.rate.gop;
        }
        Ok(())
    }
}

/// Codes one picture and waits for it, its coded buffer to read. The driver writes all VP8
/// headers, the coded buffer is the whole frame.
fn encode_one(
    display: &Display,
    s: &mut Session,
    fmt: InFormat,
    is_kf: bool,
    rate: &Rate,
    data: &[u8],
    bufs: &mut FrameBufs,
) -> va::VaResult<VaBuffer> {
    let input = s.engine.upload(display, data, fmt.pixfmt)?;

    let coded = s.engine.take_coded(display)?;
    let engine = &s.engine;
    let built = params(display, engine, fmt, is_kf, rate, &coded, bufs);
    let submitted = built.and_then(|()| bufs.submit(display, engine, input));
    bufs.hold.clear();
    if let Err(e) = submitted {
        // read out and kept, not destroyed unread, the next picture writes it over
        enc::discard_coded(Some(&mut s.engine), coded);
        return Err(e);
    }
    Ok(coded)
}

fn params(
    display: &Display,
    engine: &EncEngine,
    fmt: InFormat,
    is_kf: bool,
    rate: &Rate,
    coded: &VaBuffer,
    bufs: &mut FrameBufs,
) -> va::VaResult<()> {
    if is_kf {
        let seq = ffi::VAEncSequenceParameterBufferVP8 {
            frame_width: engine.width,
            frame_height: engine.height,
            frame_width_scale: 0,
            frame_height_scale: 0,
            error_resilient: 0,
            kf_auto: 0, // we force keyframes ourselves
            kf_min_dist: 0,
            kf_max_dist: rate.gop,
            bits_per_second: rate.bits_per_second(),
            intra_period: rate.gop,
            reference_frames: [ffi::VA_INVALID_SURFACE; 4],
            va_reserved: [0; ffi::VA_PADDING_LOW],
        };
        bufs.param(display, engine, ffi::VAEncSequenceParameterBufferType, &seq)?;
    }

    let qps = (4, QINDEX_MAX.into());
    rate.buffers(display, engine, is_kf, qps, fmt.fps, &mut bufs.hold)?;

    // ref_flags bit order per va_enc_vp8.h: force_kf, no_ref_last, no_ref_gf,
    // no_ref_arf, temporal_id:8, first_ref:2, second_ref:2.
    let ref_flags: u32 = if is_kf {
        1 | (1 << 1) | (1 << 2) | (1 << 3) // force_kf + no references
    } else {
        0
    };
    let pic_flags = pic_flags(is_kf);

    let lf = ((rate.qp as i32) / 2).clamp(1, 63) as i8;

    let pic = ffi::VAEncPictureParameterBufferVP8 {
        reconstructed_frame: engine.recon_cur(),
        ref_last_frame: if is_kf { ffi::VA_INVALID_SURFACE } else { engine.recon_ref() },
        ref_gf_frame: if is_kf { ffi::VA_INVALID_SURFACE } else { engine.recon_ref() },
        ref_arf_frame: if is_kf { ffi::VA_INVALID_SURFACE } else { engine.recon_ref() },
        coded_buf: coded.id(),
        ref_flags,
        pic_flags,
        loop_filter_level: [lf; 4],
        ref_lf_delta: [0; 4],
        mode_lf_delta: [0; 4],
        sharpness_level: 0,
        clamp_qindex_high: QINDEX_MAX,
        clamp_qindex_low: 0,
        va_reserved: [0; ffi::VA_PADDING_LOW],
    };
    bufs.param(display, engine, ffi::VAEncPictureParameterBufferType, &pic)?;

    let q = ffi::VAQMatrixBufferVP8 {
        quantization_index: [rate.qp as u16; 4],
        quantization_index_delta: [0; 5],
        va_reserved: [0; ffi::VA_PADDING_LOW],
    };
    bufs.param(display, engine, ffi::VAQMatrixBufferType, &q)
}

impl Element for VaapiVp8Enc {
    fn desc(&self) -> &'static ElementDesc {
        &DESC
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        self.rate.start(ctx);
        let family = ctx.negotiated_src(Self::OUT).and_then(|f| ctx.family_name(f.family));
        self.bytes_out = family == Some(BYTES);
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        if !self.sh.resume(ctx)? {
            return Ok(Flow::Ok);
        }
        if !self.sh.ensure_display(ctx) {
            while inputs.pop().is_some() {}
            return Ok(Flow::Ok);
        }
        self.sh.read_in_format(ctx);
        loop {
            self.sh.drain(ctx)?;
            if self.sh.staged.full() {
                return Ok(Flow::Ok);
            }
            let Some(inbuf) = inputs.pop() else { break };
            let Some(fmt) = self.sh.raw(ctx, &inbuf) else { continue };
            if self.ensure_session(ctx, fmt) {
                self.encode(ctx, inbuf.memory.data(), Incoming::of(&inbuf))?;
            }
        }
        self.sh.drain(ctx)?;
        Ok(Flow::Ok)
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        let open = self.session.is_some();
        let restarts = matches!(event, Event::FlushStart) || encshell::forces_key(ctx, event, open);
        if let (true, Some(s)) = (restarts, &mut self.session) {
            s.gop_pos = 0; // a keyframe refreshes every reference
        }
        if !restarts {
            self.rate.event(&mut self.sh, ctx, event, open);
        }
        self.sh.event(ctx, event)
    }

    fn stop(&mut self, _ctx: &mut Ctx) {
        self.sh.stop();
        self.session = None;
        self.sh.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The word read back through the header's bitfield layout.
    fn field(v: u32, bit: u32, width: u32) -> u32 {
        (v >> bit) & ((1 << width) - 1)
    }

    #[test]
    fn pic_flags_land_in_the_header_fields() {
        let key = pic_flags(true);
        let inter = pic_flags(false);
        for v in [key, inter] {
            assert_eq!(field(v, 4, 1), 1, "show_frame");
            assert_eq!(field(v, 28, 1), 1, "mb_no_coeff_skip");
            assert_eq!(field(v, 26, 2), 0, "sign_bias golden and alternate");
            assert_eq!(field(v, 18, 1), 0, "refresh_entropy_probs");
            assert_eq!(field(v, 21, 1), 1, "refresh_last");
        }
        assert_eq!(field(key, 0, 1), 0, "key frame_type");
        assert_eq!((field(key, 19, 1), field(key, 20, 1)), (1, 1), "key refreshes golden, alt");
        assert_eq!((field(key, 22, 2), field(key, 24, 2)), (0, 0), "key copies nothing");
        assert_eq!(field(inter, 0, 1), 1, "inter frame_type");
        assert_eq!((field(inter, 19, 1), field(inter, 20, 1)), (0, 0));
        assert_eq!(field(inter, 22, 2), 1, "copy_buffer_to_golden = LAST");
        assert_eq!(field(inter, 24, 2), 1, "copy_buffer_to_alternate = LAST");
    }
}
