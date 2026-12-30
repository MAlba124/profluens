//! What every encoder shares, the pads, the display, the input and output ends in a [`Shell`], the
//! rate control in a [`Rate`]. And the element of VP9 and AV1, a `Codec` gives the profile and the
//! parameter buffers.

// the elements are public over a codec trait and an engine that stay this crate's
#![allow(private_bounds, private_interfaces)]

use std::marker::PhantomData;
use std::sync::Arc;

use profluens_core::batch::Inputs;
use profluens_core::buffer::{Buffer, BufferFlags};
use profluens_core::bus::BusMessage;
use profluens_core::couple::Coupling;
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, PropDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::format::{
    Constraint, ConstraintDesc, FieldDesc, FixedFormat, OfferDesc, Value, ValueDesc,
};
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::log;
use profluens_core::log::Level;
use profluens_core::time::Timestamp;

use crate::enc::{self, EncEngine, FrameBufs, InFormat, PadOut, RawPixFmt, Staged, Stamp};
use crate::error::{VaapiErrorKind as K, Warned, failed};
use crate::ffi;
use crate::gpuframe::{self, GpuFrame, GpuFrameChannel, GpuFrameHeader};
use crate::gpuin::{self, GpuIn, Input};
use crate::probe;
use crate::va::{Buffer as VaBuffer, Display, SurfaceFormat, VaResult};
use crate::vpp::format::P010;

pub(crate) const IN: SinkPad = SinkPad(0);
pub(crate) const OUT: SrcPad = SrcPad(0);

const MISC_MAX: usize = 64;

static EIGHT: [ValueDesc; 2] = [ValueDesc::Id("nv12"), ValueDesc::Id("i420")];
static EIGHT_TEN: [ValueDesc; 3] =
    [ValueDesc::Id("nv12"), ValueDesc::Id("i420"), ValueDesc::Id("p010")];

const fn any(field: &'static str) -> FieldDesc {
    FieldDesc { field, allowed: ConstraintDesc::Any, preferred: None }
}

const fn raw_fields(pixfmts: &'static [ValueDesc]) -> [FieldDesc; 4] {
    let allowed = ConstraintDesc::Set(pixfmts);
    let pixfmt = FieldDesc { field: enc::F_PIXFMT, allowed, preferred: None };
    [any(enc::F_WIDTH), any(enc::F_HEIGHT), pixfmt, any(enc::F_FPS)]
}

static EIGHT_FIELDS: [FieldDesc; 4] = raw_fields(&EIGHT);
static RAW_FIELDS: [FieldDesc; 4] = raw_fields(&EIGHT_TEN);
static EIGHT_OFFERS: [OfferDesc; 1] =
    [OfferDesc { family: enc::RAW_FAMILY, fields: &EIGHT_FIELDS }];
static RAW_OFFERS: [OfferDesc; 1] = [OfferDesc { family: enc::RAW_FAMILY, fields: &RAW_FIELDS }];
/// Raw pictures of 8 bits alone.
pub(crate) static EIGHT_SINKS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &EIGHT_OFFERS }];
pub(crate) static RAW_SINKS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &RAW_OFFERS }];
pub(crate) static GPU_SINKS: [PadDesc; 1] = [PadDesc { name: "sink", offers: OfferDesc::PROBED }];
pub(crate) static OUT_FIELDS: [FieldDesc; 2] = [any(enc::F_WIDTH), any(enc::F_HEIGHT)];
/// The picture size goes through.
pub(crate) static SAME_SIZE: [Coupling; 2] =
    [Coupling::same(0, 0, enc::F_WIDTH), Coupling::same(0, 0, enc::F_HEIGHT)];

pub(crate) const fn prop(name: &'static str, live: bool) -> PropDesc {
    PropDesc { name, allowed: Constraint::Any, live }
}

/// What [`Rate`] reads. The rate control mode is fixed at session build, a live bitrate cannot
/// flip constant quantizer and VBR. A nonzero `force-keyframe` makes the next picture a key,
/// `hrd` is the buffer in ms at the bitrate, 0 the driver's default.
pub(crate) const RATE_PROPS: [PropDesc; 5] = [
    prop("qp", false),
    prop("bitrate", true),
    prop("gop", false),
    prop("force-keyframe", true),
    prop("hrd", true),
];

pub(crate) type MakeFn = fn() -> Box<dyn Element>;

pub(crate) const fn desc(
    name: &'static str,
    sinks: &'static [PadDesc],
    srcs: &'static [PadDesc],
    make_default: Option<MakeFn>,
) -> ElementDesc {
    ElementDesc {
        name,
        sinks,
        srcs,
        props: &[],
        sched: SchedHint::Active,
        inputs: InputPolicy::Any,
        latency: LatencyDesc::NONE,
        make_default,
        // not required, the fences (`enc::Fences`) use a reactor when the pipeline has one and the
        // pictures poll on a timer when it has none
        io: false,
        couplings: &[],
    }
}

/// One input picture's stamps, flags and side records.
#[derive(Clone, Copy)]
pub(crate) struct Incoming<'a> {
    pub side: &'a [u8],
    pub pts: Timestamp,
    pub duration: Timestamp,
    pub preview: bool,
    pub intra: bool,
}

impl<'a> Incoming<'a> {
    pub fn of(buf: &'a Buffer) -> Self {
        Incoming {
            side: buf.memory.side(),
            pts: buf.pts,
            duration: buf.duration,
            preview: buf.flags.contains(BufferFlags::PREVIEW),
            intra: buf.flags.contains(BufferFlags::INTRA),
        }
    }
}

/// The state every encoder shares, both ends of the element and the display between them. What
/// lives on the display goes ahead of it, a session is a field before this one.
pub(crate) struct Shell {
    pub name: &'static str,
    // field order is drop order, what holds the display's handle goes first
    pub gpu: Option<GpuIn>,
    pub display: Option<Display>,
    pub in_fmt: Option<InFormat>,
    pub staged: Staged,
    /// Said once that the encoder has no display or no session.
    pub disabled: bool,
    warned: Warned,
    pub frames: u64,
}

impl Shell {
    pub fn new(name: &'static str) -> Shell {
        Shell {
            name,
            gpu: None,
            display: None,
            in_fmt: None,
            staged: Staged::new(),
            disabled: false,
            warned: Warned::default(),
            frames: 0,
        }
    }

    /// The frame rate of a `video/gpu` input, which its format does not state.
    pub fn set_fps(&mut self, num: u32, den: u32) {
        if let Some(gpu) = &mut self.gpu {
            gpu.fps = (num, den.max(1));
        }
    }

    /// Frames of a `video/gpu` input pass at most this often, the rest are dropped.
    pub fn set_max_fps(&mut self, num: u32, den: u32) {
        if let Some(gpu) = &mut self.gpu {
            gpu.max_fps = (num, den.max(1));
        }
    }

    pub fn warn(&mut self, ctx: &mut Ctx, kind: K) {
        if !self.warned.note(ctx, kind) {
            return;
        }
        let element = ctx.element();
        ctx.post(BusMessage::Warning { element, error: failed(ctx, self.name, kind) });
    }

    /// Says once what keeps the encoder from coding.
    pub fn disable(&mut self, ctx: &mut Ctx, kind: K) {
        if std::mem::replace(&mut self.disabled, true) {
            return;
        }
        log!(&*ctx, Level::Error, "disabled", kind = kind.name(), status = kind.va_status());
        let element = ctx.element();
        ctx.post(BusMessage::Warning { element, error: failed(ctx, self.name, kind) });
    }

    pub fn ensure_display(&mut self, ctx: &mut Ctx) -> bool {
        if self.display.is_some() {
            return true;
        }
        match probe::open_display() {
            Ok(display) => self.display = Some(display),
            Err(kind) => self.disable(ctx, kind),
        }
        self.display.is_some()
    }

    // Cold, once at preroll.
    #[allow(clippy::disallowed_methods)]
    pub fn preroll(&mut self, ctx: &mut Ctx, layouts: &[SurfaceFormat]) -> Result<(), Error> {
        if self.gpu.is_none() {
            return Ok(());
        }
        let display = if self.ensure_display(ctx) { self.display.as_ref() } else { None };
        let formats = display.map_or_else(Vec::new, |display| gpuin::offers(display, layouts));
        gpuframe::with_gpu_offers(&formats, |offers| ctx.offer_sink(IN, offers))
    }

    pub fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        if let Some(gpu) = &mut self.gpu {
            gpu.start(ctx, ctx.negotiated_sink(IN)).map_err(|e| failed(ctx, self.name, e))?;
        }
        Ok(())
    }

    /// The raw input's format as negotiated, where no event brought one.
    pub fn read_in_format(&mut self, ctx: &Ctx) {
        if self.in_fmt.is_none()
            && let Some(format) = ctx.negotiated_sink(IN)
        {
            self.in_fmt = enc::read_in_format(ctx, format);
        }
    }

    /// The input's share of an event, the caller did its own before.
    pub fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        match event {
            Event::FormatChange(format) => self.format_change(ctx, format),
            Event::FlushStart => {
                log!(&*ctx, Level::Debug, "flush", pending = self.staged.len());
                self.warned.summary(ctx, "flush");
                if let Some(gpu) = &mut self.gpu {
                    gpu.flush(ctx);
                }
                self.staged.discard();
            }
            Event::Eos => {
                let drained = self.staged.finish(&mut PadOut { ctx, pad: OUT, name: self.name })?;
                log!(
                    &*ctx,
                    Level::Info,
                    "eos",
                    frames = self.frames,
                    pending = self.staged.len(),
                    drained = drained
                );
                self.warned.summary(ctx, "eos");
            }
            _ => {}
        }
        Ok(())
    }

    fn format_change(&mut self, ctx: &Ctx, format: &FixedFormat) {
        if let Some(fmt) = enc::read_in_format(ctx, format) {
            log!(ctx, Level::Debug, "format_change", width = fmt.width, height = fmt.height);
            self.in_fmt = Some(fmt);
        }
        if let Some(gpu) = &mut self.gpu {
            gpu.format_change(ctx, format);
        }
    }

    /// Lets go of the input and what is staged, before the session goes.
    pub fn stop(&mut self) {
        self.staged.discard();
        if let Some(gpu) = &mut self.gpu {
            gpu.stop();
        }
    }

    /// Closes the display, the session on it is gone. The next run opens its own, what disabled
    /// this one may be gone.
    pub fn close(&mut self) {
        self.display = None;
        self.in_fmt = None;
        self.disabled = false;
    }

    /// Each pass, `false` while the end of the stream is held for frames still staged.
    pub fn resume(&mut self, ctx: &mut Ctx) -> Result<bool, Error> {
        self.staged.resume(&mut PadOut { ctx, pad: OUT, name: self.name })
    }

    /// Sends what is staged. A dry pool must not stop the input, upstream raw frames pin a pool a
    /// downstream muxer may be waiting on, so pictures are coded on up to `STAGED_MAX`.
    pub fn drain(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        if !self.staged.drain(&mut PadOut { ctx, pad: OUT, name: self.name })? {
            log!(&*ctx, Level::Trace, "out_pool_dry", staged = self.staged.len());
        }
        Ok(())
    }

    /// The format of a raw picture that is whole, else a warning and none.
    pub fn raw(&mut self, ctx: &mut Ctx, buf: &Buffer) -> Option<InFormat> {
        let Some(fmt) = self.in_fmt else {
            self.warn(ctx, K::FrameBeforeFormat);
            return None;
        };
        let (len, need) = (buf.memory.data().len(), fmt.frame_bytes());
        if len < need {
            self.warn(ctx, K::ShortFrame { len, need });
            return None;
        }
        Some(fmt)
    }

    /// The format of a `video/gpu` input's pictures `width` x `height`, `ten` where the encoder
    /// codes 10 bits.
    pub fn gpu_format(&self, width: u32, height: u32, ten: bool) -> Result<InFormat, K> {
        let gpu = self.gpu.as_ref().ok_or(K::NoGpuLink)?;
        let pixfmt = match gpu.link.ok_or(K::NoGpuLink)?.0 {
            P010 if !ten => return Err(K::GpuLayout { layout: "10-bit" }),
            P010 => RawPixFmt::P010,
            _ => RawPixFmt::Nv12,
        };
        Ok(InFormat { width, height, pixfmt, fps: gpu.fps })
    }

    /// The producer's frame `buf` names and its format. None for one the rate gate drops, and
    /// with a warning for one that is broken or never came.
    pub fn frame(
        &mut self,
        ctx: &mut Ctx,
        buf: &Buffer,
        ten: bool,
    ) -> Option<(InFormat, GpuFrame)> {
        let header = GpuFrameHeader::from_bytes(buf.memory.data())
            .filter(|header| enc::dims_in_range(header.disp_w, header.disp_h))
            .ok_or(K::GpuHeader);
        let named = header.and_then(|header| {
            let fmt = self.gpu_format(header.disp_w, header.disp_h, ten)?;
            Ok((fmt, header.token))
        });
        let (fmt, token) = match named {
            Ok(named) => named,
            Err(kind) => {
                self.warn(ctx, kind);
                return None;
            }
        };
        self.in_fmt = Some(fmt);
        let gpu = self.gpu.as_mut()?;
        let Some(frame) = gpu.take(token) else {
            self.warn(ctx, K::NoGpuFrame { token });
            return None;
        };
        // the rate gate, a key the source or a seek asks for passes
        let Incoming { pts, preview, intra, .. } = Incoming::of(buf);
        if !gpu.keep(pts, preview || intra) {
            drop(frame);
            ctx.count_drop();
            return None;
        }
        Some((fmt, frame))
    }

    /// `frame` as a surface a session of `coded` size reads, a warning and none for a smaller
    /// one. The driver pads a surface past the session's alignment (720 rows come as 736), the
    /// picture is the session's.
    pub fn import(
        &mut self,
        ctx: &mut Ctx,
        frame: &GpuFrame,
        coded: (u32, u32),
    ) -> Result<Option<ffi::VASurfaceID>, Error> {
        if frame.coded_w < coded.0 || frame.coded_h < coded.1 {
            let frame = (frame.coded_w, frame.coded_h);
            self.warn(ctx, K::CodedSize { coded: frame, session: coded });
            return Ok(None);
        }
        let imported = match (&mut self.gpu, &self.display) {
            (Some(gpu), Some(display)) => gpu.imported(display, frame),
            _ => Err(K::NoGpuLink),
        };
        imported.map(Some).map_err(|e| failed(ctx, self.name, e))
    }

    /// Announces `family` for pictures of `fmt`, a plain byte stream without a size.
    pub fn announce(&self, ctx: &mut Ctx, family: &'static str, fmt: InFormat) {
        let size = [
            (enc::F_WIDTH, ValueDesc::Int(fmt.width.into())),
            (enc::F_HEIGHT, ValueDesc::Int(fmt.height.into())),
        ];
        ctx.announce_format(OUT, family, if family == BYTES { &[] } else { &size });
    }

    /// Waits for the picture in `coded`, sends it and gives its buffer back to `engine`. `false`
    /// with a warning when it cannot be read, its buffer goes and the session makes another.
    pub fn send(
        &mut self,
        ctx: &mut Ctx,
        engine: &mut EncEngine,
        coded: VaBuffer,
        stamp: Stamp,
    ) -> Result<bool, Error> {
        let map = match enc::map_coded(&coded) {
            Ok(map) => map,
            Err(e) => {
                self.warn(ctx, K::Encode(e));
                return Ok(false);
            }
        };
        log!(&*ctx, Level::Trace, "encoded", bytes = map.len(), key = stamp.key);
        self.frames += 1;
        self.staged.send_coded(&mut PadOut { ctx, pad: OUT, name: self.name }, &[], &map, stamp)?;
        match map.unmap() {
            Ok(()) => engine.put_coded(coded),
            Err(e) => self.warn(ctx, K::Encode(e)),
        }
        Ok(true)
    }
}

/// The family of a plain byte stream.
pub(crate) const BYTES: &str = "bytes";

/// Most kbit/s a property asks for.
const KBPS_MAX: i64 = 500_000;
const HRD_MS_MAX: u32 = 10_000;

/// The quantizer, bitrate and GOP of an encoder with [`RATE_PROPS`], from its builder, its
/// properties and their live changes.
pub(crate) struct Rate {
    /// The constant quantizer, without a bitrate.
    pub qp: u8,
    /// Target kbit/s, 0 for constant quantizer.
    pub kbps: u32,
    /// Pictures from one key to the next.
    pub gop: u32,
    pub hrd_ms: u32,
    /// A live change the next picture carries.
    pub dirty: bool,
    warned_fixed: bool,
    qp_max: u8,
    gop_max: u32,
}

impl Rate {
    pub fn new(qp: u8, qp_max: u8, gop_max: u32) -> Rate {
        let gop = 60;
        Rate { qp, kbps: 0, gop, hrd_ms: 0, dirty: false, warned_fixed: false, qp_max, gop_max }
    }

    pub fn set_qp(&mut self, qp: u8) {
        self.qp = qp.min(self.qp_max);
    }

    pub fn set_gop(&mut self, gop: u32) {
        self.gop = gop.clamp(1, self.gop_max);
    }

    pub fn set_hrd_ms(&mut self, ms: u32) {
        self.hrd_ms = ms.min(HRD_MS_MAX);
    }

    pub fn start(&mut self, ctx: &Ctx) {
        let int = |name: &str| match ctx.prop(name) {
            Some(Value::Int(value)) => Some(value),
            _ => None,
        };
        if let Some(qp) = int("qp") {
            self.qp = qp.clamp(0, self.qp_max.into()) as u8;
        }
        if let Some(kbps) = int("bitrate") {
            self.kbps = kbps.clamp(0, KBPS_MAX) as u32;
        }
        if let Some(gop) = int("gop") {
            self.gop = gop.clamp(1, self.gop_max.into()) as u32;
        }
        if let Some(ms) = int("hrd") {
            self.hrd_ms = ms.clamp(0, HRD_MS_MAX.into()) as u32;
        }
    }

    /// A live change of the bitrate or the HRD, `open` with a session. The next picture carries
    /// it, VA takes misc parameters on any.
    pub fn event(&mut self, sh: &mut Shell, ctx: &mut Ctx, event: &Event, open: bool) {
        match *event {
            Event::PropChanged { name: "bitrate", value: Value::Int(_) }
                if open && self.kbps == 0 =>
            {
                if !std::mem::replace(&mut self.warned_fixed, true) {
                    sh.warn(ctx, K::BitrateOnFixedQuantizer);
                }
            }
            Event::PropChanged { name: "bitrate", value: Value::Int(kbps) } if kbps > 0 => {
                self.kbps = kbps.min(KBPS_MAX) as u32;
                self.dirty = true;
                log!(&*ctx, Level::Debug, "bitrate", kbps = self.kbps);
            }
            Event::PropChanged { name: "bitrate", value: Value::Int(_) } => {
                sh.warn(ctx, K::BitrateZero);
            }
            Event::PropChanged { name: "hrd", value: Value::Int(ms) } => {
                self.hrd_ms = ms.clamp(0, HRD_MS_MAX.into()) as u32;
                self.dirty = true;
                log!(&*ctx, Level::Debug, "hrd", ms = self.hrd_ms);
            }
            _ => {}
        }
    }

    pub fn mode(&self) -> u32 {
        if self.kbps > 0 { ffi::VA_RC_VBR } else { ffi::VA_RC_CQP }
    }

    pub fn bits_per_second(&self) -> u32 {
        self.kbps.saturating_mul(1000)
    }

    pub fn log(&self, ctx: &Ctx) {
        let (kbps, qp, gop) = (self.kbps, self.qp, self.gop);
        log!(
            ctx,
            Level::Info,
            "rate_control",
            cqp = kbps == 0,
            bitrate_kbps = kbps,
            qp = qp,
            gop = gop
        );
    }

    /// The misc buffers of a key picture or a live change, `qps` the quantizer range.
    pub fn buffers(
        &self,
        display: &Display,
        engine: &EncEngine,
        key: bool,
        qps: (u32, u32),
        fps: (u32, u32),
        out: &mut Vec<VaBuffer>,
    ) -> VaResult<()> {
        if self.kbps == 0 || !(key || self.dirty) {
            return Ok(());
        }
        rc_buffers_q(display, engine, self.kbps, qps, fps, out)?;
        if self.hrd_ms > 0 {
            out.push(hrd_buffer(display, engine, self.kbps, self.hrd_ms)?);
        }
        Ok(())
    }
}

/// Whether `event` asks for a key picture, a nonzero `force-keyframe`.
pub(crate) fn forces_key(ctx: &Ctx, event: &Event, open: bool) -> bool {
    let forced = matches!(
        event,
        Event::PropChanged { name: "force-keyframe", value: Value::Int(value) } if *value != 0
    );
    if forced {
        log!(ctx, Level::Debug, "forced_key", reason = "prop", session = open);
    }
    forced
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub qindex: u8,
    pub gop: u32,
    pub bitrate_kbps: u32,
    pub low_power: bool,
}

impl Default for Settings {
    fn default() -> Self {
        // the quantizer is the default of FFmpeg's `vp9_vaapi`
        Settings { qindex: 100, gop: 60, bitrate_kbps: 0, low_power: true }
    }
}

pub(crate) struct Picture {
    pub key: bool,
    pub frame_num: u32,
    pub coded: ffi::VABufferID,
}

pub(crate) trait Codec: Send + 'static {
    const FAMILY: &'static str;
    const ALIGN: u32;
    const PACKED: u32 = 0;
    type State: Send;
    fn desc(gpu: bool) -> &'static ElementDesc;
    fn profile(ten: bool) -> (ffi::VAProfile, &'static str);
    fn begin(
        display: &Display,
        profile: ffi::VAProfile,
        entrypoint: ffi::VAEntrypoint,
        engine: &EncEngine,
        cfg: &Settings,
        fmt: InFormat,
    ) -> Result<Self::State, K>;
    fn buffers(
        st: &mut Self::State,
        display: &Display,
        engine: &EncEngine,
        cfg: &Settings,
        fmt: InFormat,
        p: &Picture,
        out: &mut Vec<VaBuffer>,
    ) -> VaResult<()>;
    /// The picture is coded and read, reference state moves on. A dropped picture never
    /// reaches this, so the references stay what the bitstream says.
    fn commit(_st: &mut Self::State) {}
}

struct Session<S> {
    engine: EncEngine,
    ten: bool,
    low_power: bool,
    gop_pos: u32,
    codec: S,
}

/// VA-API VP9 or AV1 encoder, `video/raw` or `video/gpu` in, the codec's family out.
pub struct VaEnc<C: Codec> {
    cfg: Settings,
    // field order is drop order, the session goes before the display it lives on
    session: Option<Session<C::State>>,
    sh: Shell,
    bufs: FrameBufs,
    codec: PhantomData<C>,
}

// SAFETY: an Active element runs on one scheduler thread and never shares its display.
unsafe impl<C: Codec> Send for VaEnc<C> {}

#[cfg(test)]
impl<C: Codec> crate::enc_eos::Stage for VaEnc<C> {
    fn staged(&mut self) -> &mut Staged {
        &mut self.sh.staged
    }
}

impl<C: Codec> VaEnc<C> {
    pub const IN: SinkPad = IN;
    pub const OUT: SrcPad = OUT;

    pub(crate) fn with_settings(cfg: Settings) -> Self {
        let sh = Shell::new(C::desc(false).name);
        VaEnc { cfg, session: None, sh, bufs: FrameBufs::new(), codec: PhantomData }
    }

    pub fn zerocopy(mut self, channel: Arc<GpuFrameChannel>) -> Self {
        self.sh.gpu = Some(GpuIn::new(channel));
        self
    }

    /// The frame rate of a `video/gpu` input, which its format does not state.
    pub fn with_fps(mut self, num: u32, den: u32) -> Self {
        self.sh.set_fps(num, den);
        self
    }

    /// Frames of a `video/gpu` input pass at most this often, the rest are dropped.
    pub fn with_max_fps(mut self, num: u32, den: u32) -> Self {
        self.sh.set_max_fps(num, den);
        self
    }

    pub fn coded_align(&self) -> u32 {
        C::ALIGN
    }

    fn ensure_session(&mut self, ctx: &mut Ctx, fmt: InFormat) -> bool {
        let ten = fmt.pixfmt == RawPixFmt::P010;
        if let Some(s) = &self.session {
            if s.engine.codes(fmt) && s.ten == ten {
                return true;
            }
            log!(
                &*ctx,
                Level::Debug,
                "reinit",
                width = fmt.width,
                height = fmt.height,
                ten_bit = ten
            );
            self.session = None;
        }
        match self.open_session(fmt, ten) {
            Ok(s) => {
                let c = &self.cfg;
                log!(
                    &*ctx,
                    Level::Info,
                    "session",
                    width = fmt.width,
                    height = fmt.height,
                    ten_bit = ten,
                    low_power = s.low_power,
                );
                let cqp = c.bitrate_kbps == 0;
                log!(
                    &*ctx,
                    Level::Info,
                    "rate_control",
                    cqp = cqp,
                    bitrate_kbps = c.bitrate_kbps,
                    qindex = c.qindex,
                    gop = c.gop
                );
                self.session = Some(s);
                self.sh.announce(ctx, C::FAMILY, fmt);
                true
            }
            Err(e) => {
                self.sh.disable(ctx, e);
                false
            }
        }
    }

    fn open_session(&mut self, fmt: InFormat, ten: bool) -> Result<Session<C::State>, K> {
        if !fmt.width.is_multiple_of(2) || !fmt.height.is_multiple_of(2) {
            return Err(K::OddDimensions { width: fmt.width, height: fmt.height });
        }
        let display = self.sh.display.as_ref().ok_or(K::NoDevice)?;
        let caps = probe::probe().ok_or(K::NoDevice)?;
        let (profile, name) = C::profile(ten);
        let row = caps.profiles.iter().find(|p| p.name == name);
        let (enc, lp) = row.map_or((false, false), |p| (p.enc, p.enc_lp));
        let entrypoint = match (enc, lp) {
            (_, true) if self.cfg.low_power || !enc => ffi::VAEntrypointEncSliceLP,
            (true, _) => ffi::VAEntrypointEncSlice,
            _ => return Err(K::NoEncodeEntrypoint { profile: name }),
        };
        let rc = if self.cfg.bitrate_kbps > 0 { ffi::VA_RC_VBR } else { ffi::VA_RC_CQP };
        let engine = EncEngine::new_packed(
            display,
            profile,
            entrypoint,
            rc,
            fmt.pixfmt.surface(),
            fmt.width,
            fmt.height,
            C::ALIGN,
            C::PACKED,
            1,
        )
        .map_err(K::SessionSetup)?;
        let codec = C::begin(display, profile, entrypoint, &engine, &self.cfg, fmt)?;
        let low_power = entrypoint == ffi::VAEntrypointEncSliceLP;
        Ok(Session { engine, ten, low_power, gop_pos: 0, codec })
    }

    fn encode(&mut self, ctx: &mut Ctx, input: Input<'_>, due: Incoming<'_>) -> Result<(), Error> {
        let (Some(fmt), Some(display), Some(s)) =
            (self.sh.in_fmt, &self.sh.display, &mut self.session)
        else {
            return Ok(());
        };
        // a preview is a key frame of its own, the run proper opens on the next
        if due.preview {
            log!(&*ctx, Level::Debug, "forced_key", pts = due.pts);
            s.gop_pos = 0;
        }
        let key = s.gop_pos == 0;
        let coded = match picture::<C>(display, s, &self.cfg, fmt, input, key, &mut self.bufs) {
            Ok(coded) => coded,
            Err(e) => {
                self.sh.warn(ctx, K::Encode(e));
                return Ok(());
            }
        };
        let stamp = Stamp { pts: due.pts, duration: due.duration, key, preview: due.preview };
        if !self.sh.send(ctx, &mut s.engine, coded, stamp)? {
            return Ok(());
        }
        C::commit(&mut s.codec);
        s.engine.advance_recon();
        s.gop_pos += 1;
        if due.preview || s.gop_pos >= self.cfg.gop.max(1) {
            s.gop_pos = 0;
        }
        Ok(())
    }

    fn process_raw(&mut self, ctx: &mut Ctx, inputs: &mut Inputs<'_>) -> Result<(), Error> {
        loop {
            self.sh.drain(ctx)?;
            if self.sh.staged.full() {
                return Ok(());
            }
            let Some(inbuf) = inputs.pop() else { break };
            let Some(fmt) = self.sh.raw(ctx, &inbuf) else { continue };
            if self.ensure_session(ctx, fmt) {
                self.encode(ctx, Input::Raw(inbuf.memory.data()), Incoming::of(&inbuf))?;
            }
        }
        self.sh.drain(ctx)
    }

    fn process_gpu(&mut self, ctx: &mut Ctx, inputs: &mut Inputs<'_>) -> Result<(), Error> {
        loop {
            self.sh.drain(ctx)?;
            if self.sh.staged.full() {
                return Ok(());
            }
            let Some(inbuf) = inputs.pop() else { break };
            let Some((fmt, frame)) = self.sh.frame(ctx, &inbuf, true) else { continue };
            if !self.ensure_session(ctx, fmt) {
                continue;
            }
            let coded = self.session.as_ref().map_or((0, 0), |s| s.engine.coded());
            if let Some(surface) = self.sh.import(ctx, &frame, coded)? {
                self.encode(ctx, Input::Surface(surface), Incoming::of(&inbuf))?;
            }
        }
        self.sh.drain(ctx)
    }
}

/// Codes one picture and waits for it, its coded buffer to read.
fn picture<C: Codec>(
    display: &Display,
    s: &mut Session<C::State>,
    cfg: &Settings,
    fmt: InFormat,
    input: Input<'_>,
    key: bool,
    bufs: &mut FrameBufs,
) -> VaResult<VaBuffer> {
    let surface = match input {
        Input::Raw(data) => s.engine.upload(display, data, fmt.pixfmt)?,
        Input::Surface(surface) => surface,
    };
    let out = s.engine.take_coded(display)?;
    let p = Picture { key, frame_num: s.gop_pos, coded: out.id() };
    let built = C::buffers(&mut s.codec, display, &s.engine, cfg, fmt, &p, &mut bufs.hold);
    let submitted = built.and_then(|()| bufs.submit(display, &s.engine, surface));
    bufs.hold.clear();
    if let Err(e) = submitted {
        // read out and kept, not destroyed unread, the next picture writes it over
        enc::discard_coded(Some(&mut s.engine), out);
        return Err(e);
    }
    Ok(out)
}

impl<C: Codec> Element for VaEnc<C> {
    fn desc(&self) -> &'static ElementDesc {
        C::desc(self.sh.gpu.is_some())
    }

    fn preroll(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        self.sh.preroll(ctx, &[SurfaceFormat::NV12, SurfaceFormat::P010])
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        self.sh.start(ctx)
    }

    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        if !self.sh.resume(ctx)? {
            return Ok(Flow::Ok);
        }
        if self.sh.disabled || !self.sh.ensure_display(ctx) {
            while inputs.pop().is_some() {}
            return Ok(Flow::Ok);
        }
        if self.sh.gpu.is_some() {
            self.process_gpu(ctx, &mut inputs)?;
        } else {
            self.sh.read_in_format(ctx);
            self.process_raw(ctx, &mut inputs)?;
        }
        Ok(Flow::Ok)
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if let (Event::FlushStart, Some(s)) = (event, &mut self.session) {
            s.gop_pos = 0;
        }
        self.sh.event(ctx, event)
    }

    fn stop(&mut self, _ctx: &mut Ctx) {
        self.sh.stop();
        self.session = None;
        self.sh.close();
    }
}

/// A `#[repr(C)]` VA misc parameter struct of plain integers with no padding, so its bytes
/// are all initialised and [`misc_buffer`] may read them.
pub(crate) trait MiscParam: Copy {}
impl MiscParam for ffi::VAEncMiscParameterRateControl {}
impl MiscParam for ffi::VAEncMiscParameterFrameRate {}
impl MiscParam for ffi::VAEncMiscParameterHRD {}
impl MiscParam for ffi::VAEncMiscParameterBufferQualityLevel {}

/// The quality level VPL's balanced target usage is, iHD defaults to 7 without one. VDEnc
/// codes the same at any level, the shader encoders do not.
pub(crate) const QUALITY_BALANCED: u32 = 4;

/// The quality level misc buffer, 1 best to 7 fastest.
pub(crate) fn quality_buffer(
    display: &Display,
    engine: &EncEngine,
    level: u32,
) -> VaResult<VaBuffer> {
    let q = ffi::VAEncMiscParameterBufferQualityLevel {
        quality_level: level,
        va_reserved: [0; ffi::VA_PADDING_LOW],
    };
    misc_buffer(display, engine, ffi::VAEncMiscParameterTypeQualityLevel, &q)
}

pub(crate) fn misc_buffer<T: MiscParam>(
    display: &Display,
    engine: &EncEngine,
    misc_type: u32,
    value: &T,
) -> VaResult<VaBuffer> {
    const { assert!(4 + std::mem::size_of::<T>() <= MISC_MAX) };
    let size = std::mem::size_of::<T>();
    let mut bytes = [0u8; MISC_MAX];
    bytes[..4].copy_from_slice(&misc_type.to_ne_bytes());
    // SAFETY: T is a MiscParam, a padding free #[repr(C)] struct of integers, every byte of it
    // is initialised.
    bytes[4..4 + size].copy_from_slice(unsafe {
        std::slice::from_raw_parts(value as *const T as *const u8, size)
    });
    VaBuffer::new_typed_bytes(
        display,
        engine.context(),
        ffi::VAEncMiscParameterBufferType,
        &bytes[..4 + size],
    )
}

pub(crate) fn rc_buffers(
    display: &Display,
    engine: &EncEngine,
    bitrate_kbps: u32,
    max_q: u32,
    fps: (u32, u32),
    out: &mut Vec<VaBuffer>,
) -> VaResult<()> {
    rc_buffers_q(display, engine, bitrate_kbps, (1, max_q), fps, out)
}

/// The rate control and frame rate misc buffers, `q` the quantizer range.
pub(crate) fn rc_buffers_q(
    display: &Display,
    engine: &EncEngine,
    bitrate_kbps: u32,
    q: (u32, u32),
    fps: (u32, u32),
    out: &mut Vec<VaBuffer>,
) -> VaResult<()> {
    let rc = ffi::VAEncMiscParameterRateControl {
        bits_per_second: bitrate_kbps.saturating_mul(1000),
        target_percentage: 95,
        window_size: 1000,
        initial_qp: 0,
        min_qp: q.0,
        basic_unit_size: 0,
        rc_flags: 0,
        ICQ_quality_factor: 0,
        max_qp: q.1,
        quality_factor: 0,
        target_frame_size: 0,
        va_reserved: [0; ffi::VA_PADDING_LOW],
    };
    let (mut num, mut den) = if fps.0 > 0 { fps } else { (30, 1) };
    // Both halves are 16 bits, scaled down together so the rate stays.
    while num > 0xFFFF || den > 0xFFFF {
        num >>= 1;
        den = (den >> 1).max(1);
    }
    let fr = ffi::VAEncMiscParameterFrameRate {
        framerate: (den << 16) | num,
        framerate_flags: 0,
        va_reserved: [0; ffi::VA_PADDING_LOW],
    };
    out.push(misc_buffer(display, engine, ffi::VAEncMiscParameterTypeRateControl, &rc)?);
    out.push(misc_buffer(display, engine, ffi::VAEncMiscParameterTypeFrameRate, &fr)?);
    Ok(())
}

/// The HRD misc buffer, `hrd_ms` of the target bitrate deep and half full at the start.
pub(crate) fn hrd_buffer(
    display: &Display,
    engine: &EncEngine,
    bitrate_kbps: u32,
    hrd_ms: u32,
) -> VaResult<VaBuffer> {
    let bits = (bitrate_kbps as u64 * 1000).saturating_mul(hrd_ms as u64) / 1000;
    let buffer_size = bits.min(u32::MAX as u64) as u32;
    let hrd = ffi::VAEncMiscParameterHRD {
        initial_buffer_fullness: buffer_size / 2,
        buffer_size,
        va_reserved: [0; ffi::VA_PADDING_LOW],
    };
    misc_buffer(display, engine, ffi::VAEncMiscParameterTypeHRD, &hrd)
}

#[cfg(test)]
// Test code.
#[allow(clippy::disallowed_methods)]
mod tests {
    use profluens_core::memory::PoolConfig;

    use super::*;
    use crate::gpuframe::GpuFrameChannel;

    /// `prop` set to `value` twice on an encoder begun at `kbps`, its rate and the warnings said.
    fn changed(kbps: u32, prop: &'static str, value: i64) -> (u32, u32, bool, usize) {
        let (bus_tx, bus) = profluens_core::bus::Bus::channel();
        let pool = profluens_core::memory::Pool::with_config(PoolConfig::heap(1024, 2));
        let mut ctx = profluens_core::harness::bare_ctx(pool, bus_tx, 1, 1);
        let (mut rate, mut shell) = (Rate::new(26, 51, 256), Shell::new("rate"));
        rate.kbps = kbps;
        let event = Event::PropChanged { name: prop, value: Value::Int(value) };
        for _ in 0..2 {
            rate.event(&mut shell, &mut ctx, &event, true);
        }
        let said = std::iter::from_fn(|| bus.try_recv()).count();
        (rate.kbps, rate.hrd_ms, rate.dirty, said)
    }

    #[test]
    fn a_live_rate_change_is_bounded_and_rides_the_next_picture() {
        assert_eq!(changed(500, "bitrate", 900), (900, 0, true, 0));
        assert_eq!(changed(500, "bitrate", i64::MAX), (KBPS_MAX as u32, 0, true, 0));
        assert_eq!(changed(500, "hrd", i64::MAX), (500, HRD_MS_MAX, true, 0));
        assert_eq!(changed(500, "hrd", -5), (500, 0, true, 0));
        let (kbps, _, dirty, said) = changed(500, "bitrate", 0);
        assert_eq!((kbps, dirty, said > 0), (500, false, true), "no bitrate is no change");
        assert_eq!(changed(0, "bitrate", 900), (0, 0, false, 1), "a fixed quantizer says so once");
        assert_eq!(changed(500, "gop", 5), (500, 0, false, 0), "not one it takes live");
    }

    #[test]
    fn the_builders_stay_in_the_codecs_range() {
        let mut rate = Rate::new(40, 127, 1024);
        rate.set_qp(200);
        rate.set_gop(0);
        rate.set_hrd_ms(u32::MAX);
        assert_eq!((rate.qp, rate.gop, rate.hrd_ms), (127, 1, HRD_MS_MAX));
        rate.set_gop(5000);
        assert_eq!(rate.gop, 1024);
        assert_eq!(rate.mode(), ffi::VA_RC_CQP);
        rate.kbps = u32::MAX;
        assert_eq!((rate.mode(), rate.bits_per_second()), (ffi::VA_RC_VBR, u32::MAX));
    }

    #[test]
    fn a_gpu_format_follows_the_link() {
        let mut shell = Shell::new("format");
        let pixfmt = |shell: &Shell, ten| shell.gpu_format(64, 32, ten).map(|fmt| fmt.pixfmt).ok();
        assert_eq!(pixfmt(&shell, true), None, "no gpu input");
        shell.gpu = Some(GpuIn::new(GpuFrameChannel::new()));
        assert_eq!(pixfmt(&shell, true), None, "no layout on the link yet");
        for (kind, ten, want) in [
            (P010, true, Some(RawPixFmt::P010)),
            (P010, false, None),
            (crate::vpp::format::NV12, false, Some(RawPixFmt::Nv12)),
            (crate::vpp::format::NV12, true, Some(RawPixFmt::Nv12)),
        ] {
            if let Some(gpu) = &mut shell.gpu {
                gpu.link = Some((kind, 0));
            }
            assert_eq!(pixfmt(&shell, ten), want);
        }
    }
}
