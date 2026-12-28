//! What every decoder keeps besides its codec, the display, the pictures due and their way out,
//! read back into the pool's slots or handed on as dma-bufs.

use std::collections::VecDeque;
use std::sync::Arc;

use profluens_core::batch::Inputs;
use profluens_core::buffer::{Buffer, BufferFlags};
use profluens_core::bus::BusMessage;
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::format::{ConstraintDesc, FieldDesc, OfferDesc, ValueDesc};
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::log;
use profluens_core::log::Level;
use profluens_core::time::Timestamp;
use profluens_video::color::{self as colour, COLOR_OFFER_FIELDS, HdrStatic};
use profluens_video::decoder::{Color, color_fields};

use crate::error::{Transient, VaapiErrorKind as K, Verdict, Warned, failed, log_fatal};
use crate::ffi;
use crate::firstout::FirstOut;
use crate::gpuframe::{
    self, F_LAYOUT, F_MODIFIER, FAMILY_VIDEO_GPU, FrameToken, FrameTx, GPU_FRAME_HEADER_LEN,
    GpuFrame, GpuFrameChannel, GpuFrameHeader, Handoff,
};
use crate::probe;
use crate::stats::Stats;
use crate::va::{Display, ExportFn, ExportedSurface, ReadbackImage, SurfaceFormat, VaError};

pub(crate) const IN: SinkPad = SinkPad(0);
pub(crate) const OUT: SrcPad = SrcPad(0);

const FAMILY: &str = "video/raw";
const F_WIDTH: &str = "width";
const F_HEIGHT: &str = "height";
const F_PIXFMT: &str = "pixfmt";

/// How a picture read back lies in its buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Raw {
    Nv12,
    I420,
    P010,
}

impl Raw {
    const fn pixfmt(self) -> &'static str {
        match self {
            Raw::Nv12 => "nv12",
            Raw::I420 => "i420",
            Raw::P010 => "p010",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Raw::Nv12 => "NV12",
            Raw::I420 => "I420",
            Raw::P010 => "P010",
        }
    }
}

const fn raw_fields(pixfmts: &'static [ValueDesc]) -> [FieldDesc; 13] {
    let color = COLOR_OFFER_FIELDS;
    [
        FieldDesc { field: F_WIDTH, allowed: ConstraintDesc::Any, preferred: None },
        FieldDesc { field: F_HEIGHT, allowed: ConstraintDesc::Any, preferred: None },
        FieldDesc { field: F_PIXFMT, allowed: ConstraintDesc::Set(pixfmts), preferred: None },
        color[0],
        color[1],
        color[2],
        color[3],
        color[4],
        color[5],
        color[6],
        color[7],
        color[8],
        color[9],
    ]
}

static NV12_VALUES: [ValueDesc; 1] = [ValueDesc::Id(Raw::Nv12.pixfmt())];
static NV12_FIELDS: [FieldDesc; 13] = raw_fields(&NV12_VALUES);
static NV12_OFFERS: [OfferDesc; 1] = [OfferDesc { family: FAMILY, fields: &NV12_FIELDS }];
/// NV12 alone.
pub(crate) static SRCS_NV12: [PadDesc; 1] = [PadDesc { name: "src", offers: &NV12_OFFERS }];

static PLANAR_VALUES: [ValueDesc; 2] =
    [ValueDesc::Id(Raw::I420.pixfmt()), ValueDesc::Id(Raw::P010.pixfmt())];
static PLANAR_FIELDS: [FieldDesc; 13] = raw_fields(&PLANAR_VALUES);
static PLANAR_OFFERS: [OfferDesc; 1] = [OfferDesc { family: FAMILY, fields: &PLANAR_FIELDS }];
/// I420, and P010 of a 10 bit stream.
pub(crate) static SRCS_PLANAR: [PadDesc; 1] = [PadDesc { name: "src", offers: &PLANAR_OFFERS }];

/// Dma-bufs as the driver's probe offers them.
pub(crate) static SRCS_ZEROCOPY: [PadDesc; 1] =
    [PadDesc { name: "src", offers: OfferDesc::PROBED }];

pub(crate) const fn desc(
    name: &'static str,
    sinks: &'static [PadDesc],
    srcs: &'static [PadDesc],
    make_default: Option<fn() -> Box<dyn Element>>,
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
        io: false,
        couplings: &[],
    }
}

/// A picture due.
#[derive(Clone, Copy)]
pub(crate) struct PendingOut {
    pub surface: ffi::VASurfaceID,
    /// The surface that leaves, the decode surface's twin when the decoder shrinks. The geometry
    /// is its.
    pub export: ffi::VASurfaceID,
    pub pts: Timestamp,
    pub duration: Timestamp,
    pub width: u32,
    pub height: u32,
    pub crop_x: u32,
    pub crop_y: u32,
    pub coded_w: u32,
    pub coded_h: u32,
    pub format: SurfaceFormat,
    pub color: Color,
    pub preview: bool,
    /// Every slice of it is intra, the source's scene change most often.
    pub intra: bool,
}

fn frame_bytes(width: u32, height: u32, ten_bit: bool) -> usize {
    let (width, height) = (width as usize, height as usize);
    (width * height + 2 * width.div_ceil(2) * height.div_ceil(2)) << usize::from(ten_bit)
}

/// Bytes before chroma column `crop_x / 2` in an interleaved CbCr row, two samples a column.
fn chroma_crop_bytes(crop_x: u32, bps: usize) -> usize {
    (crop_x / 2) as usize * 2 * bps
}

pub(crate) enum CopyFail {
    Planes(u32),
    Overrun(&'static str, u32),
}

/// The picture `out` from a mapped surface's `planes` into `dst`, `rows` a plane's row and its
/// first bytes. The mapped surface is read whole, iHD's `vaGetImage` of a smaller region gave wrong
/// chroma for 640x360 in 640x368 surfaces. NV12 to I420 stays on the CPU, an I420 image is slower
/// at 4K. The mapping may be uncached and slow by the byte, so chroma is split from a copy of its
/// row in `line`.
pub(crate) fn copy_out<'a>(
    planes: u32,
    rows: impl Fn(usize, u32, usize) -> Option<&'a [u8]>,
    line: &mut Vec<u8>,
    out: &PendingOut,
    raw: Raw,
    dst: &mut [u8],
) -> Result<(), CopyFail> {
    if planes < 2 {
        return Err(CopyFail::Planes(planes));
    }
    let bps = if raw == Raw::P010 { 2 } else { 1 };
    let (cw, ch) = (out.width.div_ceil(2) as usize, out.height.div_ceil(2) as usize);
    let (y_row, c_row) = (out.width as usize * bps, cw * 2 * bps);
    let (y_at, c_at) = (out.crop_x as usize * bps, chroma_crop_bytes(out.crop_x, bps));
    let (y_dst, chroma_dst) = dst.split_at_mut(y_row * out.height as usize);
    for (row, d) in (0..).zip(y_dst.chunks_exact_mut(y_row)) {
        let src = rows(0, out.crop_y + row, y_at + y_row).ok_or(CopyFail::Overrun("Y", row))?;
        d.copy_from_slice(&src[y_at..]);
    }
    let chroma = |row: u32| {
        let src = rows(1, out.crop_y / 2 + row, c_at + c_row);
        src.map(|bytes| &bytes[c_at..]).ok_or(CopyFail::Overrun("CbCr", row))
    };
    if raw != Raw::I420 {
        for (row, d) in (0..).zip(chroma_dst.chunks_exact_mut(c_row)) {
            d.copy_from_slice(chroma(row)?);
        }
        return Ok(());
    }
    if line.len() < c_row {
        line.resize(c_row, 0);
    }
    let line = &mut line[..c_row];
    let (cb_dst, cr_dst) = chroma_dst.split_at_mut(cw * ch);
    let split = cb_dst.chunks_exact_mut(cw).zip(cr_dst.chunks_exact_mut(cw));
    for (row, (cb, cr)) in (0..).zip(split) {
        line.copy_from_slice(chroma(row)?);
        for ((cb, cr), &[from_cb, from_cr]) in
            cb.iter_mut().zip(cr.iter_mut()).zip(line.as_chunks::<2>().0)
        {
            (*cb, *cr) = (from_cb, from_cr);
        }
    }
    Ok(())
}

/// The state every decoder shares. It holds the display, so it is the last field of a decoder,
/// what lives on the display drops ahead of it.
pub(crate) struct Shell {
    name: &'static str,
    /// The layout an 8 bit picture is read back as.
    eight: Raw,
    /// Pictures due, in output order.
    pub queue: VecDeque<PendingOut>,
    pub side: crate::colour::HdrCarry,
    pub hdr: HdrStatic,
    line: Vec<u8>,

    shape: Option<(u32, u32, u64, u32, Color)>,
    alloc_stalled: bool,
    ended: bool,
    disabled: bool,
    pub failed: bool,
    transient: Transient,
    pub warned: Warned,
    pub emitted: u64,
    /// The input in hand is decoded for the references alone.
    pub only: bool,
    /// The first picture holds the next decode until its group put out.
    pub first: FirstOut,

    zerocopy: Option<Arc<GpuFrameChannel>>,
    pub stats: Arc<Stats>,
    tx: Option<FrameTx>,
    released: Vec<FrameToken>,
    next_token: FrameToken,
    /// Surfaces handed on and not yet back. None of them is decoded into, that would tear the
    /// picture shown.
    pub in_flight: Vec<(ffi::VASurfaceID, FrameToken)>,
    /// The modifier the link fixed and the layout it is for, any when the link names none.
    link: Option<(Option<u32>, u64)>,
    pub export: ExportFn,

    pub display: Option<Display>,
}

impl Shell {
    // Cold, once per element. The lists are sized for their bound here.
    #[allow(clippy::disallowed_methods)]
    pub fn new(name: &'static str, eight: Raw, zerocopy: Option<Arc<GpuFrameChannel>>) -> Shell {
        Shell {
            name,
            eight,
            queue: VecDeque::with_capacity(16),
            side: crate::colour::HdrCarry::new(),
            hdr: HdrStatic::default(),
            line: Vec::new(),
            shape: None,
            alloc_stalled: false,
            ended: false,
            disabled: false,
            failed: false,
            transient: Transient::default(),
            warned: Warned::default(),
            emitted: 0,
            only: false,
            first: FirstOut::new(),
            zerocopy,
            stats: Arc::default(),
            tx: None,
            released: Vec::with_capacity(16),
            next_token: 1,
            in_flight: Vec::with_capacity(16),
            link: None,
            export: ExportedSurface::export,
            display: None,
        }
    }

    pub fn zerocopy(&self) -> bool {
        self.zerocopy.is_some()
    }

    /// A queued handoff exports the picture as it is, the dma-buf's fence orders the consumer.
    pub fn queued(&self) -> bool {
        self.zerocopy.as_ref().is_some_and(|channel| channel.handoff() == Handoff::Queued)
    }

    pub fn warn(&mut self, ctx: &mut Ctx, kind: K) {
        if !self.warned.note(ctx, kind) {
            return;
        }
        let element = ctx.element();
        ctx.post(BusMessage::Warning { element, error: failed(ctx, self.name, kind) });
    }

    pub fn picture_failed(&mut self, ctx: &mut Ctx, e: &VaError, kind: K) {
        match self.transient.judge(e) {
            Verdict::Drop => self.warn(ctx, kind),
            Verdict::Fail => self.fail(ctx, kind),
        }
    }

    pub fn fail(&mut self, ctx: &mut Ctx, kind: K) {
        if std::mem::replace(&mut self.failed, true) {
            return;
        }
        self.queue.clear();
        log_fatal(ctx, kind);
        let element = ctx.element();
        ctx.post(BusMessage::Error { element, error: failed(ctx, self.name, kind) });
    }

    fn ensure_display(&mut self, ctx: &mut Ctx) -> bool {
        if self.display.is_some() {
            return true;
        }
        let kind = match probe::probe().map(|caps| Display::open(&caps.device)) {
            Some(Ok(display)) => {
                self.display = Some(display);
                return true;
            }
            Some(Err(e)) => K::DisplayOpen(e),
            None => K::NoDevice,
        };
        if !std::mem::replace(&mut self.disabled, true) {
            self.warn(ctx, kind);
        }
        false
    }

    // Cold, once at preroll.
    #[allow(clippy::disallowed_methods)]
    pub fn preroll(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        if self.zerocopy.is_none() {
            return Ok(());
        }
        // kept for the session, a display opened again on the element's thread is 2 to 5 ms
        // ahead of its first picture
        let display = if self.ensure_display(ctx) { self.display.as_ref() } else { None };
        let formats = match display.map(gpuframe::exported_formats) {
            Some(Ok(formats)) => formats,
            Some(Err(e)) => {
                self.warn(ctx, K::ExportProbe(e));
                Vec::new()
            }
            None => Vec::new(),
        };
        gpuframe::with_gpu_offers(&formats, |offers| ctx.offer_src(OUT, offers))
    }

    pub fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        if let (Some(ch), None) = (&self.zerocopy, &self.tx) {
            self.tx = Some(ch.take_tx().ok_or_else(|| failed(ctx, self.name, K::ChannelTaken))?);
        }
        let fixed = ctx.negotiated_src(OUT);
        let layout = gpuframe::link_layout(ctx, fixed).map(|(fourcc, _)| fourcc);
        self.link = gpuframe::link_modifier(ctx, fixed).map(|modifier| (layout, modifier));
        Ok(())
    }

    /// Closes the display, what lives on it is gone before.
    pub fn stop(&mut self) {
        if let (Some(ch), Some(tx)) = (&self.zerocopy, self.tx.take()) {
            ch.put_tx(tx);
        }
        self.in_flight.clear();
        self.queue.clear();
        self.first.reset();
        self.display = None;
    }

    /// Whether `id` is due or out.
    pub fn holds(&self, id: ffi::VASurfaceID) -> bool {
        self.queue.iter().any(|out| out.surface == id)
            || self.in_flight.iter().any(|(surface, _)| *surface == id)
    }

    /// The pictures due die with their session.
    pub fn drop_session(&mut self, ctx: &Ctx) {
        if !self.queue.is_empty() {
            log!(ctx, Level::Debug, "teardown_drop", queued = self.queue.len());
        }
        for _ in self.queue.drain(..) {
            ctx.count_drop();
        }
        self.in_flight.clear();
    }

    /// Whether a picture at `pts` goes out, and as a preview. A decode-only one counts a drop.
    pub fn goes_out(&self, ctx: &mut Ctx, pts: Timestamp) -> Option<bool> {
        let before = self.only || ctx.before_presentation(pts, Timestamp::ZERO);
        let preview = before && !self.only && ctx.take_preview();
        if before && !preview {
            log!(&*ctx, Level::Trace, "decode_only", pts = pts);
            ctx.count_drop();
            return None;
        }
        Some(preview)
    }

    fn stalled(&mut self, ctx: &Ctx, dry: bool) {
        if dry && !self.alloc_stalled {
            let pool = ctx.pool_stats();
            log!(
                ctx,
                Level::Debug,
                "alloc_stall",
                outstanding = pool.outstanding,
                max_slots = pool.max_slots,
                acquires = pool.acquires,
                recycles = pool.recycles,
            );
        }
        self.alloc_stalled = dry;
    }

    fn raw_of(&self, out: &PendingOut) -> Raw {
        if out.format == SurfaceFormat::P010 { Raw::P010 } else { self.eight }
    }

    /// The slot `out` is read back into, none while the pool is dry. Taken before the surface is
    /// mapped, one mapped first would be mapped again on every pass.
    pub fn raw_slot(&mut self, ctx: &mut Ctx, out: &PendingOut) -> Result<Option<Buffer>, Error> {
        let raw = self.raw_of(out);
        let need = frame_bytes(out.width, out.height, raw == Raw::P010);
        if ctx.grow_slots(need) {
            log!(&*ctx, Level::Debug, "grow_slots", bytes = need);
        }
        let slot = ctx.try_alloc();
        self.stalled(ctx, slot.is_none());
        let Some(buf) = slot else { return Ok(None) };
        let capacity = buf.memory.capacity();
        if capacity < need {
            let (layout, width, height) = (raw.name(), out.width, out.height);
            let kind = K::FrameSlot { layout, width, height, need, capacity };
            return Err(failed(ctx, self.name, kind));
        }
        Ok(Some(buf))
    }

    /// Copies `out` into `buf` from a mapped surface, see [`copy_out`].
    pub fn copy<'a>(
        &mut self,
        out: &PendingOut,
        buf: &mut Buffer,
        planes: u32,
        rows: impl Fn(usize, u32, usize) -> Option<&'a [u8]>,
    ) -> Result<(), CopyFail> {
        let raw = self.raw_of(out);
        let need = frame_bytes(out.width, out.height, raw == Raw::P010);
        let dst = &mut buf.memory.as_mut_full()[..need];
        copy_out(planes, rows, &mut self.line, out, raw, dst)?;
        buf.memory.set_len(need);
        Ok(())
    }

    /// Sends `out` read back into `buf`, once the surface is unmapped.
    pub fn send_raw(
        &mut self,
        ctx: &mut Ctx,
        out: &PendingOut,
        mut buf: Buffer,
        copied: Result<(), CopyFail>,
    ) {
        match copied {
            Ok(()) => {}
            Err(CopyFail::Planes(planes)) => return self.warn(ctx, K::NotNv12 { planes }),
            Err(CopyFail::Overrun(plane, row)) => {
                return self.warn(ctx, K::PlaneOverrun { plane, row });
            }
        }
        let shape = Some((out.width, out.height, 0, out.format.fourcc, out.color));
        if self.shape != shape {
            log!(&*ctx, Level::Debug, "announce", width = out.width, height = out.height);
            let pixfmt = ValueDesc::Id(self.raw_of(out).pixfmt());
            let mut fields = [(F_PIXFMT, pixfmt); 3 + colour::FIELDS.len()];
            fields[0] = (F_WIDTH, ValueDesc::Int(out.width as i64));
            fields[1] = (F_HEIGHT, ValueDesc::Int(out.height as i64));
            let used = 3 + color_fields(ctx, IN, out.color, &mut fields[3..]);
            ctx.announce_format(OUT, FAMILY, &fields[..used]);
            self.shape = shape;
        }
        self.stamp(out, &mut buf);
        log!(&*ctx, Level::Trace, "frame", pts = buf.pts);
        self.push(ctx, buf);
    }

    /// Reads `out` back into `buf` through `image` and sends it.
    pub fn send_image(
        &mut self,
        ctx: &mut Ctx,
        out: &PendingOut,
        mut buf: Buffer,
        image: &mut ReadbackImage,
    ) {
        let view = match image.read(out.surface, out.coded_w, out.coded_h) {
            Ok(view) => view,
            Err(e) => return self.picture_failed(ctx, &e, K::Readback(e)),
        };
        let rows = |plane: usize, row: u32, len: usize| view.row(plane, row, len);
        let copied = self.copy(out, &mut buf, view.num_planes(), rows);
        drop(view);
        self.send_raw(ctx, out, buf, copied);
    }

    fn stamp(&mut self, out: &PendingOut, buf: &mut Buffer) {
        buf.pts = out.pts;
        buf.duration = out.duration;
        if out.preview {
            buf.flags |= BufferFlags::PREVIEW;
        }
        if out.intra {
            buf.flags |= BufferFlags::INTRA;
        }
        self.side.attach(buf.pts.0, &mut buf.memory);
    }

    fn push(&mut self, ctx: &mut Ctx, buf: Buffer) {
        ctx.out(OUT).push(buf);
        self.emitted += 1;
        self.first.sent(ctx);
        self.transient.ok();
    }

    /// Whether `out` may be handed on, the GPU wrote it unless the handoff is queued. A pending
    /// command, a seek's flush, cuts the wait short, the decoder runs again after it.
    pub fn written(&mut self, ctx: &mut Ctx, out: &PendingOut) -> bool {
        let Some(dpy) = self.display.as_ref().map(Display::raw).filter(|_| !self.queued()) else {
            return true;
        };
        let since = crate::stats::mark();
        let done = crate::va::wait_surface(dpy, out.export, || ctx.command_pending());
        self.stats.waited(since);
        if !done {
            ctx.wake_within(crate::enc::POLL_WAKE);
        }
        done
    }

    /// Hands `out` on as a dma-buf, false while the pool is dry.
    pub fn send_gpu(&mut self, ctx: &mut Ctx, out: &PendingOut) -> Result<bool, Error> {
        let Some(dpy) = self.display.as_ref().map(Display::raw) else {
            return Ok(true);
        };
        let export = if self.queued() { ExportedSurface::export_queued } else { self.export };
        let mut exported = match export(dpy, out.export) {
            Ok(exported) => exported,
            Err(e) => {
                // iHD fails `vaSyncSurface` now and then under rapid seeks, for one picture.
                self.warn(ctx, K::Export(e));
                return Ok(true);
            }
        };
        let (fourcc, modifier) = (exported.drm_format, exported.drm_modifier);
        let same = self.link.filter(|(layout, _)| layout.is_none_or(|fixed| fixed == fourcc));
        if let Some((_, negotiated)) = same.filter(|&(_, fixed)| fixed != modifier) {
            let kind = K::ModifierChanged { negotiated, exported: modifier };
            return Err(failed(ctx, self.name, kind));
        }
        let Some(layout) = gpuframe::layout_of(fourcc) else {
            self.warn(ctx, K::NotNv12 { planes: exported.planes.len() as u32 });
            return Ok(true);
        };

        let slot = match ctx.try_alloc_sized(GPU_FRAME_HEADER_LEN) {
            Ok(slot) => slot,
            Err(e) => {
                let kind = K::HeaderSlot { need: e.n, capacity: e.max };
                return Err(failed(ctx, self.name, kind));
            }
        };
        self.stalled(ctx, slot.is_none());
        let Some(mut buf) = slot else { return Ok(false) };
        let capacity = buf.memory.as_mut_full().len();
        if capacity < GPU_FRAME_HEADER_LEN {
            let kind = K::HeaderSlot { need: GPU_FRAME_HEADER_LEN, capacity };
            return Err(failed(ctx, self.name, kind));
        }

        let shape = Some((out.width, out.height, modifier, fourcc, out.color));
        if self.shape != shape {
            log!(&*ctx, Level::Debug, "announce_gpu", width = out.width, height = out.height);
            let mut fields =
                [(F_WIDTH, ValueDesc::Int(out.width as i64)); 4 + colour::FIELDS.len()];
            fields[1] = (F_HEIGHT, ValueDesc::Int(out.height as i64));
            fields[2] = (F_LAYOUT, ValueDesc::Id(layout));
            fields[3] = (F_MODIFIER, ValueDesc::Int(modifier as i64));
            let used = 4 + color_fields(ctx, IN, out.color, &mut fields[4..]);
            ctx.announce_format(OUT, FAMILY_VIDEO_GPU, &fields[..used]);
            self.shape = shape;
            self.link = Some((Some(fourcc), modifier));
        }

        let token = self.next_token;
        self.next_token = self.next_token.wrapping_add(1);
        let header = GpuFrameHeader {
            token,
            coded_w: out.coded_w,
            coded_h: out.coded_h,
            disp_w: out.width,
            disp_h: out.height,
            crop_x: out.crop_x,
            crop_y: out.crop_y,
        };
        header.write_to(buf.memory.as_mut_full());
        buf.memory.set_len(GPU_FRAME_HEADER_LEN);
        self.stamp(out, &mut buf);
        let frame = GpuFrame {
            token,
            fds: std::mem::take(&mut exported.fds),
            drm_format: fourcc,
            coded_w: exported.coded_w,
            coded_h: exported.coded_h,
            disp_w: out.width,
            disp_h: out.height,
            crop_x: out.crop_x,
            crop_y: out.crop_y,
            planes: std::mem::take(&mut exported.planes),
            epoch: ctx.applied_seek_gen(),
            lease: None,
        };
        drop(exported);
        // ahead of the buffer, a fast sink finds the frame of every token it reads
        let sent = self.tx.as_mut().is_some_and(|tx| tx.push(frame, buf.memory.clone()));
        if !sent {
            self.warned.note_name(ctx, "channel_full", 0);
            return Ok(true);
        }
        self.in_flight.push((out.surface, token));
        log!(&*ctx, Level::Trace, "gpu_frame", pts = buf.pts, token = token);
        self.push(ctx, buf);
        Ok(true)
    }

    /// The surface of the frame `token`, back from the consumer.
    fn returned(&mut self, token: FrameToken) -> Option<ffi::VASurfaceID> {
        let at = self.in_flight.iter().position(|(_, sent)| *sent == token)?;
        Some(self.in_flight.swap_remove(at).0)
    }
}

/// The steps every decoder takes with its [`Shell`].
pub(crate) trait Decoder {
    fn sh(&mut self) -> &mut Shell;

    /// Surface `id` is free again unless the DPB or the shell holds it.
    fn release(&mut self, id: ffi::VASurfaceID);

    /// Sends `out`, false when it has to wait. The caller releases its surface.
    fn send(&mut self, ctx: &mut Ctx, out: &PendingOut) -> Result<bool, Error>;

    /// Lets go of every picture the DPB holds, those waiting for output unseen.
    fn discard(&mut self);

    /// The stream ended, the pictures a reorder holds are due.
    fn end(&mut self) {}

    /// Drops the pictures a reorder holds that end before the point.
    fn skip_held(&mut self, _ctx: &Ctx) {}

    fn send_next(&mut self, ctx: &mut Ctx) -> Result<bool, Error> {
        let Some(out) = self.sh().queue.pop_front() else {
            return Ok(true);
        };
        let sent = self.send(ctx, &out);
        match sent {
            Ok(false) => self.sh().queue.push_front(out),
            Ok(true) | Err(_) => self.release(out.surface),
        }
        sent
    }

    /// Sends the pictures due but the last `keep`, false when one has to wait.
    fn send_due(&mut self, ctx: &mut Ctx, keep: usize) -> Result<bool, Error> {
        while self.sh().queue.len() > keep {
            if !self.send_next(ctx)? {
                return Ok(false);
            }
            self.take_back();
        }
        Ok(true)
    }

    /// Releases the surfaces the consumer let go of.
    fn take_back(&mut self) {
        let sh = self.sh();
        let Some(tx) = sh.tx.as_mut() else { return };
        let mut released = std::mem::take(&mut sh.released);
        tx.drain_released(&mut released);
        for token in released.drain(..) {
            if let Some(surface) = self.sh().returned(token) {
                self.release(surface);
            }
        }
        self.sh().released = released;
    }

    fn drain(&mut self, ctx: &mut Ctx) -> Result<bool, Error> {
        self.take_back();
        let sent = self.send_due(ctx, 0)?;
        if !sent {
            ctx.hold_end();
        }
        Ok(sent)
    }

    /// The head of a `process`, false when no input is to be decoded.
    fn ready(&mut self, ctx: &mut Ctx, inputs: &mut Inputs<'_>) -> Result<bool, Error> {
        if self.sh().failed {
            while inputs.pop().is_some() {
                ctx.count_drop();
            }
            return Ok(false);
        }
        if !self.sh().ensure_display(ctx) {
            while inputs.pop().is_some() {}
            return Ok(false);
        }
        self.take_back();
        Ok(!self.sh().ended || self.drain(ctx)?)
    }

    fn on_event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        match event {
            Event::FlushStart => {
                let sh = self.sh();
                log!(&*ctx, Level::Debug, "flush", queued = sh.queue.len());
                sh.warned.summary(ctx, "flush");
                sh.side.clear();
                // a surface still shown stays out across the flush
                self.take_back();
                while let Some(out) = self.sh().queue.pop_front() {
                    self.release(out.surface);
                }
                // resumes at a clean random access point
                self.discard();
                let sh = self.sh();
                (sh.alloc_stalled, sh.ended) = (false, false);
                sh.first.reset();
            }
            Event::SkippedTo { to_time } => {
                log!(&*ctx, Level::Debug, "skip", to = *to_time);
                self.skip_held(ctx);
                let mut at = 0;
                while let Some(&out) = self.sh().queue.get(at) {
                    if !ctx.before_presentation(out.pts, Timestamp::ZERO) {
                        at += 1;
                        continue;
                    }
                    self.sh().queue.remove(at);
                    ctx.count_drop();
                    self.release(out.surface);
                }
            }
            Event::Eos => {
                self.sh().ended = true;
                self.end();
                self.drain(ctx)?;
                let sh = self.sh();
                log!(&*ctx, Level::Info, "eos", emitted = sh.emitted, failed = sh.failed);
                sh.warned.summary(ctx, "eos");
            }
            _ => {}
        }
        Ok(())
    }
}

/// A decoder of units that show at most one picture each, in decode order, VP9 and AV1.
pub(crate) trait UnitDecoder: Decoder {
    fn free_surfaces(&self) -> usize;

    /// The surfaces `unit` decodes into.
    fn needs(&mut self, unit: &[u8]) -> usize;

    fn decode(&mut self, ctx: &mut Ctx, unit: &Buffer);

    fn process_units(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let emitted = self.sh().emitted;
        if !self.ready(ctx, &mut inputs)? {
            return Ok(Flow::Ok);
        }
        loop {
            // The newest picture stays back a unit so its decode overlaps the previous readback.
            let keep = usize::from(inputs.front().is_some() && !self.sh().first.fresh());
            if !self.send_due(ctx, keep)? {
                return Ok(Flow::Ok);
            }
            // a picture put out goes downstream now, the next decode would hold it back
            if ctx.command_pending() || self.sh().emitted != emitted {
                return Ok(Flow::Ok);
            }
            if self.sh().first.holds(ctx) {
                return Ok(Flow::Ok);
            }
            let Some(front) = inputs.front() else { break };
            let need = self.needs(front.memory.data());
            // The one held back goes first, it may be what the sink waits for.
            if self.free_surfaces() < need && !self.send_due(ctx, 0)? {
                return Ok(Flow::Ok);
            }
            while self.free_surfaces() < need && !self.sh().in_flight.is_empty() {
                // The sink's app drops the frame on any thread.
                ctx.await_recycle();
                ctx.await_outside();
                self.take_back();
                if self.free_surfaces() < need {
                    return Ok(Flow::Ok);
                }
            }
            let Some(unit) = inputs.pop() else { break };
            self.sh().only = unit.flags.contains(BufferFlags::DECODE_ONLY);
            self.decode(ctx, &unit);
        }
        self.send_due(ctx, 0)?;
        Ok(Flow::Ok)
    }
}

#[cfg(test)]
// Test vectors, not an element hot path.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    /// CONFWIN_A crops left, the chroma row starts at a Cb sample, not at the Cr before it.
    #[test]
    fn a_left_crop_starts_the_interleaved_chroma_row_at_its_cb() {
        // 8 bit row of Cb0 Cr0 Cb1 Cr1 and on, Cb the even values, Cr the odd
        let row: Vec<u8> = (0..32).collect();
        let at = chroma_crop_bytes(8, 1);
        assert_eq!((row[at], row[at + 1]), (8, 9), "Cb4 then Cr4");
        // P010, two bytes a sample
        assert_eq!(chroma_crop_bytes(8, 2), 16);
        assert_eq!(chroma_crop_bytes(0, 2), 0);
    }

    fn picture(crop: (u32, u32), size: (u32, u32), format: SurfaceFormat) -> PendingOut {
        PendingOut {
            surface: 1,
            export: 1,
            pts: Timestamp::ZERO,
            duration: Timestamp::ZERO,
            width: size.0,
            height: size.1,
            crop_x: crop.0,
            crop_y: crop.1,
            coded_w: 16,
            coded_h: 16,
            format,
            color: Color::default(),
            preview: false,
            intra: false,
        }
    }

    /// A 16x16 surface whose bytes name their place, copied at an odd size and off the origin.
    #[test]
    fn a_cropped_picture_lands_in_each_layout() {
        for (raw, format, bps) in [
            (Raw::Nv12, SurfaceFormat::NV12, 1usize),
            (Raw::I420, SurfaceFormat::NV12, 1),
            (Raw::P010, SurfaceFormat::P010, 2),
        ] {
            let pitch = 16 * bps;
            let mapped: Vec<u8> = (0..pitch * 24).map(|at| (at * 7 % 251) as u8).collect();
            let at = |plane: usize, row: usize| (if plane == 0 { 0 } else { 16 } + row) * pitch;
            let rows = |plane: usize, row: u32, len: usize| {
                let from = at(plane, row as usize);
                mapped.get(from..from + len)
            };
            let out = picture((4, 2), (7, 5), format);
            let mut dst = vec![0u8; frame_bytes(7, 5, bps == 2)];
            let copied = copy_out(2, rows, &mut Vec::new(), &out, raw, &mut dst);
            assert!(copied.is_ok(), "{raw:?}");
            let mut want = Vec::new();
            for row in 0..5 {
                let from = at(0, 2 + row) + 4 * bps;
                want.extend_from_slice(&mapped[from..from + 7 * bps]);
            }
            let chroma: Vec<&[u8]> = (0..3)
                .map(|row| at(1, 1 + row) + 4 * bps)
                .map(|from| &mapped[from..from + 8 * bps])
                .collect();
            match raw {
                Raw::I420 => (0..2).for_each(|part| {
                    chroma.iter().for_each(|row| want.extend(row.iter().skip(part).step_by(2)));
                }),
                Raw::Nv12 | Raw::P010 => chroma.iter().for_each(|row| want.extend_from_slice(row)),
            }
            assert_eq!(dst, want, "{raw:?}");
        }
    }

    #[test]
    fn a_short_mapping_is_named_not_read() {
        let out = picture((0, 0), (8, 8), SurfaceFormat::NV12);
        let mapped = [0u8; 8 * 10];
        let rows = |plane: usize, row: u32, len: usize| {
            let from = (plane * 8 + row as usize) * 8;
            mapped.get(from..from + len)
        };
        let mut dst = vec![0u8; frame_bytes(8, 8, false)];
        let mut copy =
            |planes| copy_out(planes, rows, &mut Vec::new(), &out, Raw::I420, &mut dst).err();
        assert!(matches!(copy(1), Some(CopyFail::Planes(1))));
        assert!(matches!(copy(2), Some(CopyFail::Overrun("CbCr", 2))));
    }
}
