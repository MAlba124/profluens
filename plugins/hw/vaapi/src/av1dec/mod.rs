//! `vaapiav1dec`, the VA-API AV1 decode element. The host parses OBUs and headers and
//! keeps the reference slots, the driver does entropy decoding and everything after.
//! With `apply_grain` the grained picture goes to `current_display_picture`, a second
//! surface, while `current_frame` stays the reference.

pub mod params;

pub use profluens_bitstream::av1::parse::{header, obu, refs, seq, stream};
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::sync::Arc;

use profluens_core::batch::Inputs;
use profluens_core::buffer::Buffer;
use profluens_core::ctx::Ctx;
use profluens_core::element::{Element, ElementDesc, Flow, PadDesc};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::format::OfferDesc;
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::log;
use profluens_core::log::Level;
use profluens_core::time::Timestamp;
use profluens_video::color::{ChromaSite, Matrix, Primaries, Range, TransferFn};
use profluens_video::decoder::{COLOR_FIELDS, Color};

use crate::decshell::{
    self, Decoder, PendingOut, Raw, SRCS_PLANAR, SRCS_ZEROCOPY, Shell, UnitDecoder, desc,
};
use crate::error::VaapiErrorKind as K;
use crate::ffi;
use crate::gpuframe::GpuFrameChannel;
use crate::stats::Stats;
use crate::va::{
    Buffer as VaBuffer, Config, Context, ReadbackImage, SurfaceFormat, Surfaces, VaError,
};
use profluens_bitstream::av1::{Dpb, Ref};
use profluens_bitstream::{DpbError, Event as DpbEvent, Events, Fate, Slot};

pub use header::{FrameHeader, FrameType};
pub use obu::Av1Error;
pub use seq::{ColorConfig, SequenceHeader};
pub use stream::{Frame, Group, Stream};

static SINK_OFFERS: [OfferDesc; 1] = [OfferDesc { family: "av1", fields: &COLOR_FIELDS }];
static SINKS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &SINK_OFFERS }];

static DESC_ZEROCOPY: ElementDesc = desc("vaapiav1dec", &SINKS, &SRCS_ZEROCOPY, None);
// Cold, boxes one element when the registry builds the default.
#[allow(clippy::disallowed_methods)]
pub(crate) static DESC: ElementDesc =
    desc("vaapiav1dec", &SINKS, &SRCS_PLANAR, Some(|| Box::new(VaapiAv1Dec::new())));

use header::NUM_REF_FRAMES;

/// A unit of more frames, as SVT-AV1's hierarchical alt-refs after a key frame, waits
/// for as many free surfaces as it decodes frames.
const UNIT_RESERVE: usize = 2;

/// A decoded frame, row `Slot` of the DPB's table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Pic {
    /// the reference, `current_frame`
    pub surface: ffi::VASurfaceID,
    /// the picture put out, grained when `apply_grain`, else `surface`
    pub display: ffi::VASurfaceID,
    pub width: u32,
    pub height: u32,
}

/// The reference surfaces of the DPB's slots, the ungrained ones.
pub(crate) fn ref_surfaces(
    slots: &[Option<Ref>; NUM_REF_FRAMES],
    pics: &[Pic],
) -> [ffi::VASurfaceID; NUM_REF_FRAMES] {
    let mut refs = [ffi::VA_INVALID_SURFACE; NUM_REF_FRAMES];
    for (r, s) in refs.iter_mut().zip(slots) {
        if let Some(p) = s.and_then(|s| pics.get(usize::from(s.slot.0))) {
            *r = p.surface;
        }
    }
    refs
}

/// A DPB refusal as the warning the element names it by, the slot index from the header.
pub(crate) fn refusal(slots: &[Option<Ref>; NUM_REF_FRAMES], h: &FrameHeader, e: DpbError) -> K {
    let empty = |i: u8| slots[usize::from(i & 7)].is_none();
    match e {
        DpbError::MissingReference if h.show_existing_frame => {
            K::Av1EmptyRefSlot { slot: h.frame_to_show_map_idx & 7 }
        }
        DpbError::MissingReference => match h.ref_frame_idx.iter().find(|&&i| empty(i)) {
            Some(&slot) => K::Av1EmptyRefSlot { slot },
            None => K::Dpb(e),
        },
        DpbError::NotShowable => K::Av1Stream(Av1Error::Invalid("show_existing_frame")),
        e => K::Dpb(e),
    }
}

pub(crate) fn stated_color(c: &ColorConfig) -> Color {
    Color {
        matrix: Matrix::from_h273(c.matrix_coefficients),
        range: Some(if c.color_range { Range::Full } else { Range::Limited }),
        transfer: TransferFn::from_h273(c.transfer_characteristics),
        primaries: Primaries::from_h273(c.color_primaries),
        chroma: ChromaSite::from_av1(u32::from(c.chroma_sample_position)),
        ..Color::default()
    }
}

pub(crate) fn supported(s: &SequenceHeader) -> bool {
    let c = &s.color;
    s.seq_profile == 0
        && !c.mono_chrome
        && c.subsampling_x
        && c.subsampling_y
        && matches!(c.bit_depth, 8 | 10)
}

struct VaState {
    // Field order is drop order, the context goes before its surfaces and its config.
    context: Context,
    surfaces: Surfaces,
    _config: Config,
    format: SurfaceFormat,
    grain: bool,
    free: VecDeque<ffi::VASurfaceID>,
    coded_w: u32,
    coded_h: u32,
    readback: Option<ReadbackImage>,
}

pub struct VaapiAv1Dec {
    // Field order is drop order, the buffers and the session go before the display the shell
    // holds.
    group_bufs: Vec<VaBuffer>,
    va: Option<VaState>,

    dpb: Dpb,
    /// the DPB's slots, a row per target surface seen
    slots: Vec<Pic>,
    /// per slot, held by the DPB
    held: Vec<bool>,
    /// per slot, the picture its next `Output` puts out
    outs: Vec<Option<PendingOut>>,
    /// Spatial layers shown in the temporal unit in hand, one bit each.
    shown_layers: u8,
    tiles: Vec<ffi::VASliceParameterBufferAV1>,
    /// leaves the film grain off every picture
    no_grain: bool,
    sh: Shell,
}

// SAFETY: `SchedHint::Active`, the element runs on one scheduler thread and never
// shares its `Display`. The display preroll opens moves to that thread with the element.
unsafe impl Send for VaapiAv1Dec {}

impl Default for VaapiAv1Dec {
    fn default() -> Self {
        Self::new()
    }
}

impl VaapiAv1Dec {
    pub const IN: SinkPad = decshell::IN;
    pub const OUT: SrcPad = decshell::OUT;

    pub fn new() -> Self {
        Self::with_zerocopy(None)
    }

    pub fn new_zerocopy(channel: Arc<GpuFrameChannel>) -> Self {
        Self::with_zerocopy(Some(channel))
    }

    /// The decoder's counters, pictures and waits for the GPU.
    pub fn stats(&self) -> Arc<Stats> {
        Arc::clone(&self.sh.stats)
    }

    /// With false the pictures go out without their film grain.
    pub fn with_film_grain(mut self, apply: bool) -> Self {
        self.no_grain = !apply;
        self
    }

    // Cold: once per element. The lists are sized for their bound here.
    #[allow(clippy::disallowed_methods)]
    fn with_zerocopy(zerocopy: Option<Arc<GpuFrameChannel>>) -> Self {
        VaapiAv1Dec {
            group_bufs: Vec::with_capacity(32),
            va: None,
            dpb: Dpb::new(),
            slots: Vec::with_capacity(32),
            held: Vec::with_capacity(32),
            outs: Vec::with_capacity(32),
            shown_layers: 0,
            tiles: Vec::with_capacity(64),
            no_grain: false,
            sh: Shell::new(DESC.name, Raw::I420, zerocopy),
        }
    }

    // Cold: VA setup, once per stream and per sequence that outgrows it.
    #[allow(clippy::disallowed_methods)]
    fn ensure_va(&mut self, ctx: &mut Ctx, seq: &SequenceHeader, key: bool) -> bool {
        let ten_bit = seq.color.bit_depth == 10;
        let format = if ten_bit { SurfaceFormat::P010 } else { SurfaceFormat::NV12 };
        let grain = seq.film_grain_params_present;
        let (w, h) = (seq.max_frame_width, seq.max_frame_height);
        let (mut coded_w, mut coded_h) = (w.next_multiple_of(16), h.next_multiple_of(16));
        if let Some(va) = &self.va {
            if va.format == format && va.coded_w >= w && va.coded_h >= h && (va.grain || !grain) {
                return true;
            }
            if !key {
                self.sh.warn(ctx, K::Av1Resize { width: w, height: h });
                return false;
            }
            if va.format == format {
                (coded_w, coded_h) = (coded_w.max(va.coded_w), coded_h.max(va.coded_h));
            }
            log!(
                &*ctx,
                Level::Debug,
                "reinit",
                width = w,
                height = h,
                ten_bit = ten_bit,
                grain = grain
            );
        }
        self.teardown_session(ctx);
        let Some(display) = &self.sh.display else {
            return false;
        };
        let per_frame = 1 + u32::from(grain);
        let refs = NUM_REF_FRAMES as u32 * per_frame;
        let reserve = UNIT_RESERVE as u32 * per_frame;
        let count = crate::va::decode_surface_count(refs, reserve, self.sh.zerocopy());
        log!(&*ctx, Level::Info, "surfaces", count = count, width = coded_w, height = coded_h);
        log!(
            &*ctx,
            Level::Info,
            "session",
            ten_bit = ten_bit,
            grain = grain,
            zero_copy = self.sh.zerocopy()
        );
        let readback_mode = !self.sh.zerocopy();
        let built =
            Config::new_decode_for(display, ffi::VAProfileAV1Profile0, format).and_then(|config| {
                let surfaces = Surfaces::new(display, format, coded_w, coded_h, count)?;
                let context =
                    Context::new(display, &config, coded_w as i32, coded_h as i32, &surfaces)?;
                let readback = match readback_mode {
                    true => Some(ReadbackImage::new(
                        display,
                        format.fourcc,
                        format.bits_per_pixel,
                        coded_w,
                        coded_h,
                    )?),
                    false => None,
                };
                Ok((config, context, surfaces, readback))
            });
        let (config, context, surfaces, readback) = match built {
            Ok(b) => b,
            Err(e) => {
                self.sh.fail(ctx, K::SessionSetup(e));
                return false;
            }
        };
        self.sh.stats.made(count, 0);
        let free = surfaces.ids().iter().copied().collect();
        self.va = Some(VaState {
            _config: config,
            context,
            format,
            grain,
            surfaces,
            free,
            coded_w,
            coded_h,
            readback,
        });
        true
    }

    fn teardown_session(&mut self, ctx: &Ctx) {
        // the frames die with the session, the parser keeps its slots for the key frame in hand
        let mut ev = Events::new();
        self.dpb.drop_frames(&mut ev);
        self.apply(&ev);
        self.slots.clear();
        self.held.clear();
        self.outs.clear();
        self.sh.drop_session(ctx);
        self.va = None;
    }

    fn acquire_surface(&mut self) -> Option<ffi::VASurfaceID> {
        self.va.as_mut().and_then(|va| va.free.pop_front())
    }

    fn surface_referenced(&self, id: ffi::VASurfaceID) -> bool {
        self.slots
            .iter()
            .zip(&self.held)
            .any(|(p, &held)| held && (p.surface == id || p.display == id))
            || self.sh.holds(id)
    }

    /// A frame that failed, the frames up to the next key frame parse and are skipped. `quiet`
    /// when the DPB waited for a key frame already.
    fn lose(&mut self, ctx: &mut Ctx, quiet: bool, kind: Option<K>) {
        if let Some(kind) = kind.filter(|_| !quiet) {
            self.sh.warn(ctx, kind);
        }
        self.dpb.await_key();
    }

    fn decode_unit(&mut self, ctx: &mut Ctx, tu: &[u8], pts: Timestamp, duration: Timestamp) {
        let mut at = 0;
        self.shown_layers = 0;
        loop {
            let quiet = self.dpb.awaiting_key();
            // a parse error resets the parser and waits for a key frame
            let mut frame = match self.dpb.next_frame(tu, &mut at) {
                Ok(Some(f)) => f,
                Ok(None) => return,
                Err(e) => return self.lose(ctx, quiet, Some(K::Av1Stream(e))),
            };
            if !quiet && self.dpb.awaiting_key() {
                // A new sequence starts at a key frame, section 7.5.
                log!(&*ctx, Level::Debug, "seq_change", key = false, pts = pts);
            }
            frame.header.film_grain.apply_grain &= !self.no_grain;
            if !self.frame(ctx, tu, &frame, pts, duration) {
                return;
            }
        }
    }

    /// False once the element failed.
    fn frame(
        &mut self,
        ctx: &mut Ctx,
        tu: &[u8],
        frame: &Frame,
        pts: Timestamp,
        duration: Timestamp,
    ) -> bool {
        let h = &frame.header;
        let quiet = self.dpb.awaiting_key();
        let mut ev = Events::new();
        // begin may release the slots of frames never decoded, whatever it gives
        let fate = match self.dpb.begin(h, &mut ev) {
            Ok(fate) => fate,
            Err(e) => {
                self.apply(&ev);
                let kind = refusal(self.dpb.slots(), h, e);
                self.lose(ctx, quiet, Some(kind));
                return true;
            }
        };
        if fate == Fate::Skip {
            if ev.as_slice().iter().any(|e| matches!(e, DpbEvent::Output(_))) {
                self.show_again(ctx, frame.spatial_id, &ev, quiet, pts, duration);
            } else {
                self.apply(&ev);
                log!(&*ctx, Level::Trace, "await_key", pts = pts);
            }
            return true;
        }
        self.apply(&ev);
        let Some(seq) = self.dpb.stream().seq else {
            self.abandon(ctx, h, Some(K::Av1Stream(Av1Error::NoSequenceHeader)));
            return true;
        };
        if !supported(&seq) {
            let c = &seq.color;
            self.sh.fail(
                ctx,
                K::UnsupportedAv1 {
                    profile: seq.seq_profile,
                    bit_depth: c.bit_depth,
                    mono_chrome: c.mono_chrome,
                    subsampling_x: c.subsampling_x,
                    subsampling_y: c.subsampling_y,
                },
            );
            self.abandon(ctx, h, None);
            return false;
        }
        if h.show_frame && !self.take_shown(frame.spatial_id) {
            self.abandon(ctx, h, Some(K::Av1Stream(Av1Error::Invalid("show_frame"))));
            return true;
        }
        if !self.ensure_va(ctx, &seq, h.frame_type == FrameType::Key) {
            self.abandon(ctx, h, None);
            return !self.sh.failed;
        }
        // A size past the surfaces would overrun the driver's write and the readback row.
        if let Some(va) = &self.va
            && (h.upscaled_width > va.coded_w || h.frame_height > va.coded_h)
        {
            self.abandon(ctx, h, Some(K::Av1Stream(Av1Error::Invalid("frame_size"))));
            return true;
        }
        let Some(target) = self.acquire_surface() else {
            self.abandon(ctx, h, Some(K::NoFreeSurface));
            return true;
        };
        let display = match h.film_grain.apply_grain {
            false => Some(target),
            true => self.acquire_surface(),
        };
        let Some(display) = display else {
            self.release(target);
            self.abandon(ctx, h, Some(K::NoFreeSurface));
            return true;
        };
        if let Err(e) = self.submit(&seq, frame, tu, target, display) {
            self.sh.picture_failed(ctx, &e, K::Submit(e));
            self.release(target);
            self.release(display);
            self.abandon(ctx, h, None);
            return !self.sh.failed;
        }
        let (width, height) = (h.upscaled_width, h.frame_height);
        let out = match h.show_frame {
            true => self
                .sh
                .goes_out(ctx, pts)
                .and_then(|preview| self.pending(display, width, height, pts, duration, preview)),
            false => None,
        };
        self.decoded(h, fate, Pic { surface: target, display, width, height }, out);
        true
    }

    /// A frame the DPB began that was never decoded. The slots it would have taken are let go,
    /// so a frame naming one of them fails instead of decoding against the frame before.
    fn abandon(&mut self, ctx: &mut Ctx, h: &FrameHeader, kind: Option<K>) {
        if let Some(kind) = kind {
            self.sh.warn(ctx, kind);
        }
        let mut ev = Events::new();
        self.dpb.abandon(h, &mut ev);
        self.apply(&ev);
    }

    /// Ends a frame decoded into `pic` with `fate`, `out` what it puts out. One shown but
    /// without `out` is decoded for the references alone.
    fn decoded(&mut self, h: &FrameHeader, fate: Fate, pic: Pic, out: Option<PendingOut>) {
        let slot = self.slot_of(pic.surface);
        let i = usize::from(slot.0);
        self.slots[i] = pic;
        self.held[i] = true;
        let mut h = *h;
        h.show_frame &= out.is_some();
        self.outs[i] = out;
        let mut ev = Events::new();
        self.dpb.end(&h, fate, slot, &mut ev);
        self.apply(&ev);
    }

    /// A frame shown again, its `Output` in `ev`. A key frame took every slot after it.
    fn show_again(
        &mut self,
        ctx: &mut Ctx,
        spatial_id: u8,
        ev: &Events,
        quiet: bool,
        pts: Timestamp,
        duration: Timestamp,
    ) {
        let shown = self.take_shown(spatial_id);
        let again = ev.as_slice().iter().find_map(|e| match *e {
            DpbEvent::Output(slot) => Some(slot),
            DpbEvent::Release(_) => None,
        });
        if shown
            && let Some(slot) = again
            && let Some(preview) = self.sh.goes_out(ctx, pts)
        {
            let i = usize::from(slot.0);
            let p = self.slots[i];
            self.outs[i] = self.pending(p.display, p.width, p.height, pts, duration, preview);
        }
        self.apply(ev);
        if !shown {
            self.lose(ctx, quiet, Some(K::Av1Stream(Av1Error::Invalid("show_existing_frame"))));
        }
    }

    /// One shown frame per spatial layer and temporal unit (7.5). False for a second one,
    /// which is how a hostile unit asks for a readback per 3-byte header.
    fn take_shown(&mut self, spatial_id: u8) -> bool {
        let bit = 1u8 << (spatial_id & 3);
        let first = self.shown_layers & bit == 0;
        self.shown_layers |= bit;
        first
    }

    /// Carries out what the DPB asked, in order.
    fn apply(&mut self, ev: &Events) {
        for e in ev.as_slice() {
            match *e {
                DpbEvent::Output(slot) => {
                    if let Some(out) = self.outs[usize::from(slot.0)].take() {
                        self.sh.queue.push_back(out);
                    }
                }
                DpbEvent::Release(slot) => {
                    let i = usize::from(slot.0);
                    (self.held[i], self.outs[i]) = (false, None);
                    let p = self.slots[i];
                    self.release(p.surface);
                    self.release(p.display);
                }
            }
        }
    }

    /// The DPB's name of target surface `id`, a slot per surface seen.
    fn slot_of(&mut self, id: ffi::VASurfaceID) -> Slot {
        let i = match self.slots.iter().position(|p| p.surface == id) {
            Some(i) => i,
            None => {
                self.slots.push(Pic { surface: id, display: id, width: 0, height: 0 });
                self.held.push(false);
                self.outs.push(None);
                self.slots.len() - 1
            }
        };
        Slot(i as u16)
    }

    fn submit(
        &mut self,
        seq: &SequenceHeader,
        frame: &Frame,
        tu: &[u8],
        target: ffi::VASurfaceID,
        display: ffi::VASurfaceID,
    ) -> Result<(), VaError> {
        // The buffers are taken out so every exit frees them while the display is open.
        let mut bufs = std::mem::take(&mut self.group_bufs);
        let r = self.render(seq, frame, tu, target, display, &mut bufs);
        bufs.clear();
        self.group_bufs = bufs;
        r
    }

    fn render(
        &mut self,
        seq: &SequenceHeader,
        frame: &Frame,
        tu: &[u8],
        target: ffi::VASurfaceID,
        display: ffi::VASurfaceID,
        bufs: &mut Vec<VaBuffer>,
    ) -> Result<(), VaError> {
        let (Some(dpy), Some(va)) = (&self.sh.display, &self.va) else {
            return Ok(());
        };
        let refs = ref_surfaces(self.dpb.slots(), &self.slots);
        let pic = params::pic_param(seq, &frame.header, refs, target, display);
        let pic_buf =
            VaBuffer::new_struct(dpy, &va.context, ffi::VAPictureParameterBufferType, &pic)?;
        let st = self.dpb.stream();
        for g in &st.groups {
            self.tiles.clear();
            let tiles = st.tiles.get(g.first..g.first + g.count).unwrap_or(&[]);
            self.tiles.extend(tiles.iter().map(|t| params::tile_param(t, g)));
            let data = tu.get(g.data_start..g.data_end).unwrap_or(&[]);
            bufs.push(VaBuffer::new_array(
                dpy,
                &va.context,
                ffi::VASliceParameterBufferType,
                &self.tiles,
            )?);
            bufs.push(VaBuffer::new_data(dpy, &va.context, data)?);
        }
        va.context.begin(target)?;
        let rendered = va.context.render(&[pic_buf.id()]).and_then(|()| {
            for [tiles, data] in bufs.as_chunks::<2>().0 {
                va.context.render(&[tiles.id(), data.id()])?;
            }
            Ok(())
        });
        // vaEndPicture runs after a failed render too, so the context is not left mid-picture.
        let ended = va.context.end();
        rendered.and(ended)
    }

    fn pending(
        &self,
        surface: ffi::VASurfaceID,
        width: u32,
        height: u32,
        pts: Timestamp,
        duration: Timestamp,
        preview: bool,
    ) -> Option<PendingOut> {
        let (Some(va), Some(seq)) = (&self.va, &self.dpb.stream().seq) else {
            return None;
        };
        let color = Color { hdr: self.sh.hdr, dovi: self.sh.side.dovi, ..stated_color(&seq.color) };
        Some(PendingOut {
            surface,
            export: surface,
            pts,
            duration,
            width,
            height,
            crop_x: 0,
            crop_y: 0,
            coded_w: va.coded_w,
            coded_h: va.coded_h,
            format: va.format,
            color,
            preview,
            intra: false,
        })
    }
}

impl Decoder for VaapiAv1Dec {
    fn sh(&mut self) -> &mut Shell {
        &mut self.sh
    }

    fn release(&mut self, id: ffi::VASurfaceID) {
        if self.surface_referenced(id) {
            return;
        }
        if let Some(va) = &mut self.va
            && va.surfaces.ids().contains(&id)
            && !va.free.contains(&id)
        {
            va.free.push_back(id);
        }
    }

    fn send(&mut self, ctx: &mut Ctx, out: &PendingOut) -> Result<bool, Error> {
        if self.sh.zerocopy() {
            return Ok(self.sh.written(ctx, out) && self.sh.send_gpu(ctx, out)?);
        }
        let Some(buf) = self.sh.raw_slot(ctx, out)? else {
            return Ok(false);
        };
        if let Some(image) = self.va.as_mut().and_then(|va| va.readback.as_mut()) {
            self.sh.send_image(ctx, out, buf, image);
        }
        Ok(true)
    }

    /// The parser starts over at the next key frame.
    fn discard(&mut self) {
        let mut ev = Events::new();
        self.dpb.discard(&mut ev);
        self.apply(&ev);
    }
}

impl UnitDecoder for VaapiAv1Dec {
    fn free_surfaces(&self) -> usize {
        self.va.as_ref().map_or(usize::MAX, |va| va.free.len())
    }

    fn needs(&mut self, tu: &[u8]) -> usize {
        let seq = self.dpb.stream().seq.as_ref();
        let reduced = seq.is_some_and(|s| s.reduced_still_picture_header);
        let per_frame = 1 + usize::from(seq.is_some_and(|s| s.film_grain_params_present));
        let want = stream::decoded_frames(tu, reduced).max(1) * per_frame;
        let cap = self
            .va
            .as_ref()
            .map_or(want, |va| va.surfaces.ids().len().saturating_sub(NUM_REF_FRAMES * per_frame));
        want.min(cap.max(per_frame))
    }

    fn decode(&mut self, ctx: &mut Ctx, unit: &Buffer) {
        self.sh.side.gather_av1(&unit.memory, unit.pts.0, &mut self.sh.hdr);
        self.decode_unit(ctx, unit.memory.data(), unit.pts, unit.duration);
    }
}

impl Element for VaapiAv1Dec {
    fn desc(&self) -> &'static ElementDesc {
        if self.sh.zerocopy() { &DESC_ZEROCOPY } else { &DESC }
    }

    fn preroll(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        self.sh.preroll(ctx)
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        self.sh.start(ctx)
    }

    fn process(&mut self, ctx: &mut Ctx, inputs: Inputs<'_>) -> Result<Flow, Error> {
        self.process_units(ctx, inputs)
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        self.on_event(ctx, event)
    }

    fn stop(&mut self, _ctx: &mut Ctx) {
        self.dpb = Dpb::new();
        self.slots.clear();
        self.held.clear();
        self.outs.clear();
        self.va = None;
        self.sh.stop();
    }
}
