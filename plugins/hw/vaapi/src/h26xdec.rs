//! The decode element H.264 and H.265 share, a `Codec` gives the headers, the DPB and the driver's
//! parameter buffers. Access units in, framed by start codes or lengths, pictures out in the
//! order the DPB lets them go.

// the elements are public over a codec trait and state that stay this crate's
#![allow(private_bounds, private_interfaces)]

use std::collections::VecDeque;
use std::sync::Arc;

use profluens_bitstream::{Event as DpbEvent, Events, Slot};
use profluens_codec_parsers::prefixed::Framing;
use profluens_core::batch::Inputs;
use profluens_core::buffer::BufferFlags;
use profluens_core::ctx::Ctx;
use profluens_core::element::{Element, ElementDesc, Flow};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::log;
use profluens_core::log::Level;
use profluens_core::time::Timestamp;
use profluens_video::decoder::Color;

use crate::decproc::{self, Twins};
use crate::decshell::{self, Decoder, PendingOut, Raw, Shell};
use crate::error::VaapiErrorKind as K;
use crate::ffi;
use crate::gpuframe::GpuFrameChannel;
use crate::probe;
use crate::stats::Stats;
use crate::va::{Config, Context, MappedImage, SurfaceFormat, Surfaces};
use crate::vpp::Target;

/// What differs between the two.
pub(crate) trait Codec: Default + 'static {
    const DESC: &'static ElementDesc;
    const DESC_ZEROCOPY: &'static ElementDesc;
    const KIND: profluens_video::h26x::Codec;
    /// The layout an 8 bit picture is read back as.
    const EIGHT: Raw;

    /// Splits the access unit about to be decoded.
    fn split(&mut self, au: &[u8], head: bool, framing: &mut Framing);

    /// The NAL units [`Codec::split`] found.
    fn nals<'a>(&'a self, au: &'a [u8]) -> impl Iterator<Item = &'a [u8]>;

    fn decode(
        &mut self,
        pics: &mut Pics,
        ctx: &mut Ctx,
        au: &[u8],
        pts: Timestamp,
        duration: Timestamp,
    );

    /// Lets the next picture in output order go, false when none waits.
    fn bump(&mut self, ev: &mut Events) -> bool;

    /// Lets every picture out.
    fn flush(&mut self, ev: &mut Events);

    /// Lets go of every picture, those waiting for output unseen.
    fn discard(&mut self, ev: &mut Events);

    /// The DPB starts over.
    fn reset(&mut self);

    fn discard_dpb(&mut self, pics: &mut Pics) {
        let mut ev = Events::new();
        self.discard(&mut ev);
        pics.apply(&ev);
    }

    fn flush_dpb(&mut self, pics: &mut Pics) {
        let mut ev = Events::new();
        self.flush(&mut ev);
        pics.apply(&ev);
    }
}

/// The size of a stream's pictures as a session is made for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Geometry {
    pub width: u32,
    pub height: u32,
    pub crop: (u32, u32),
    /// The surfaces' size.
    pub coded: (u32, u32),
    /// The decoded picture, the crop lies in it.
    pub full: (u32, u32),
    pub format: SurfaceFormat,
    pub depth: u8,
    /// Decoded as Main 12, the extension picture and slice parameters.
    pub rext: bool,
}

/// What a picture asks of the session it is decoded in.
pub(crate) struct Wanted {
    pub geometry: Geometry,
    pub profile: ffi::VAProfile,
    /// A profile the driver has to list and the failure when it does not.
    pub needs: Option<(&'static str, K)>,
    pub refs: u32,
    pub reorder: u32,
    /// A sequence starts here, an undersized session is made again.
    pub starts: bool,
}

pub(crate) struct Session {
    // Field order is drop order, the context goes before its surfaces and its config.
    pub context: Context,
    /// The scaled twins of the surfaces when the decoder shrinks.
    pub twins: Option<Twins>,
    pub surfaces: Surfaces,
    _config: Config,
    free: VecDeque<ffi::VASurfaceID>,
    pub geometry: Geometry,
    count: u32,
}

/// The pictures of a decoder, the surfaces they are decoded into and who holds each.
pub(crate) struct Pics {
    // Field order is drop order, the sessions go before the display they live on.
    pub va: Option<Session>,
    retired: Vec<Session>,
    /// the VA surface of each DPB slot
    pub slots: Vec<ffi::VASurfaceID>,
    /// per slot, held by the DPB
    pub held: Vec<bool>,
    /// per slot, the picture to put out when the DPB lets it go, none when it is not shown
    outs: Vec<Option<PendingOut>>,
    /// decode sessions opened, one opened mid sequence waits for a key
    pub sessions: u32,
    /// Pictures leave scaled into this box by the decode call, bars around them when fixed.
    shrink: Option<(Target, bool)>,
    pub sh: Shell,
}

impl Pics {
    /// Opens a session for `want` unless the one open fits. False when there is none after it.
    // Cold, VA config, context and surfaces, once per sequence that needs others.
    #[allow(clippy::disallowed_methods)]
    pub fn ensure(&mut self, ctx: &mut Ctx, want: &Wanted) -> bool {
        let geometry = want.geometry;
        let (width, height, depth) = (geometry.width, geometry.height, geometry.depth);
        let zerocopy = self.sh.zerocopy();
        // Undersized, the exhaustion path emits below the reorder budget and frames display out of
        // order.
        let count = crate::va::decode_surface_count(want.refs, want.reorder, zerocopy);
        // 12 bit pictures leave as P010 twins, a consumer never sees P012
        let twelve = (Target { max_width: 0, max_height: 0, depth: 10 }, false);
        let asked = self.shrink.or((depth > 10).then_some(twelve));
        let shrink = match asked.filter(|_| zerocopy) {
            Some((target, fixed)) => {
                match decproc::plan(width, height, depth.min(10), target, fixed) {
                    Some(plan) => {
                        decproc::needed(plan, width, height, geometry.crop, geometry.format)
                    }
                    None => {
                        self.sh.fail(ctx, K::ProcSize { width, height });
                        return false;
                    }
                }
            }
            None => None,
        };
        if let Some(va) = &self.va {
            if va.geometry == geometry
                && va.twins.as_ref().map(|twins| twins.plan) == shrink
                && (va.count >= count || !want.starts)
            {
                return true;
            }
            log!(&*ctx, Level::Debug, "reinit", width = width, height = height, depth = depth);
            self.retire();
        }
        if let Some((profile, kind)) = want.needs
            && !probe::probe().is_some_and(|caps| caps.decodes_profile(profile))
        {
            self.sh.fail(ctx, kind);
            return false;
        }
        let Some(display) = &self.sh.display else {
            return false;
        };
        let (coded_w, coded_h) = geometry.coded;
        let (refs, reorder) = (want.refs, want.reorder);
        log!(
            &*ctx,
            Level::Info,
            "surfaces",
            count = count,
            refs = refs,
            reorder = reorder,
            depth = depth
        );
        log!(
            &*ctx,
            Level::Info,
            "session",
            width = width,
            height = height,
            coded_w = coded_w,
            coded_h = coded_h
        );
        let config = match shrink {
            Some(_) => Config::new_decode_processing(display, want.profile, geometry.format),
            None => Config::new_decode_for(display, want.profile, geometry.format),
        };
        let built = config.and_then(|config| {
            let surfaces = Surfaces::new(display, geometry.format, coded_w, coded_h, count)?;
            let context =
                Context::new(display, &config, coded_w as i32, coded_h as i32, &surfaces)?;
            Ok((config, surfaces, context))
        });
        let crop = (geometry.crop.0, geometry.crop.1, width, height);
        let made = built.map_err(K::SessionSetup).and_then(|(config, surfaces, context)| {
            let twins = shrink
                .map(|plan| Twins::new(display, plan, count, crop, geometry.full))
                .transpose()?;
            Ok((config, surfaces, context, twins))
        });
        let (config, surfaces, context, twins) = match made {
            Ok(made) => made,
            Err(kind) => {
                self.sh.fail(ctx, kind);
                return false;
            }
        };
        if let Some(twins) = &twins {
            let plan = twins.plan;
            log!(
                &*ctx,
                Level::Info,
                "shrink",
                width = plan.width,
                height = plan.height,
                layout = twins.kind().name
            );
        }
        let twin_count = if twins.is_some() { count } else { 0 };
        self.sh.stats.made(count + twin_count, twin_count);
        let free = VecDeque::from(surfaces.ids().to_vec());
        self.va =
            Some(Session { context, twins, surfaces, _config: config, free, geometry, count });
        self.sessions = self.sessions.wrapping_add(1);
        true
    }

    /// A retired session lives until no holder names its surfaces. Destroyed at once, a release
    /// put a dead id on the new free list and vaBeginPicture failed with
    /// VA_STATUS_ERROR_INVALID_SURFACE.
    fn retire(&mut self) {
        if let Some(va) = self.va.take() {
            self.retired.push(va);
        }
        self.prune_retired();
    }

    fn prune_retired(&mut self) {
        let mut at = 0;
        while at < self.retired.len() {
            if self.retired[at].surfaces.ids().iter().any(|&id| self.referenced(id)) {
                at += 1;
            } else {
                self.retired.swap_remove(at);
            }
        }
    }

    /// The surface the next picture is decoded into, `refs` the pictures the DPB holds.
    pub fn target(&mut self, ctx: &mut Ctx, refs: usize) -> Option<ffi::VASurfaceID> {
        let target = self.va.as_mut().and_then(|va| va.free.pop_front());
        if target.is_none() {
            let (queued, out) = (self.sh.queue.len(), self.sh.in_flight.len());
            log!(&*ctx, Level::Debug, "no_surface", dpb = refs, queued = queued, out = out);
            self.sh.warn(ctx, K::NoFreeSurface);
        }
        target
    }

    fn exhausted(&self) -> bool {
        self.va.as_ref().is_some_and(|va| va.free.is_empty())
    }

    fn referenced(&self, id: ffi::VASurfaceID) -> bool {
        self.slots.iter().zip(&self.held).any(|(&surface, &held)| held && surface == id)
            || self.sh.holds(id)
    }

    /// A surface still held must not become a decode target.
    pub fn release(&mut self, id: ffi::VASurfaceID) {
        if self.referenced(id) {
            return;
        }
        match &mut self.va {
            // To the back, a compositor may read a little past its release.
            Some(va) if va.surfaces.ids().contains(&id) => {
                if !va.free.contains(&id) {
                    va.free.push_back(id);
                }
            }
            _ => self.prune_retired(),
        }
    }

    /// The picture in `surface` as it leaves, its twin when the decoder shrinks.
    pub fn picture(
        &self,
        surface: ffi::VASurfaceID,
        (pts, duration): (Timestamp, Timestamp),
        color: Color,
        preview: bool,
        intra: bool,
    ) -> Option<PendingOut> {
        let va = self.va.as_ref()?;
        let geometry = &va.geometry;
        let color = Color { hdr: self.sh.hdr, dovi: self.sh.side.dovi, ..color };
        let whole = PendingOut {
            surface,
            export: surface,
            pts,
            duration,
            width: geometry.width,
            height: geometry.height,
            crop_x: geometry.crop.0,
            crop_y: geometry.crop.1,
            coded_w: geometry.coded.0,
            coded_h: geometry.coded.1,
            format: geometry.format,
            color,
            preview,
            intra,
        };
        let Some(twins) = &va.twins else { return Some(whole) };
        Some(PendingOut {
            export: twins.of(&va.surfaces, surface).unwrap_or(surface),
            width: twins.plan.width,
            height: twins.plan.height,
            crop_x: 0,
            crop_y: 0,
            coded_w: twins.coded.0,
            coded_h: twins.coded.1,
            format: twins.kind().surface(),
            ..whole
        })
    }

    /// The DPB's name of surface `id`, a slot per surface seen, held from here on with what it
    /// puts out.
    pub fn hold(&mut self, id: ffi::VASurfaceID, out: Option<PendingOut>) -> Slot {
        let at = match self.slots.iter().position(|&surface| surface == id) {
            Some(at) => at,
            None => {
                self.slots.push(id);
                self.held.push(false);
                self.outs.push(None);
                self.slots.len() - 1
            }
        };
        (self.held[at], self.outs[at]) = (true, out);
        Slot(at as u16)
    }

    /// `slot` is no picture of the DPB's any more.
    pub fn let_go(&mut self, slot: Slot) {
        let at = usize::from(slot.0);
        (self.held[at], self.outs[at]) = (false, None);
        self.release(self.slots[at]);
    }

    /// Carries out what the DPB asked, in order.
    pub fn apply(&mut self, ev: &Events) {
        for event in ev.as_slice() {
            match *event {
                DpbEvent::Output(slot) => {
                    self.sh.queue.extend(self.outs[usize::from(slot.0)].take());
                }
                DpbEvent::Release(slot) => self.let_go(slot),
            }
        }
    }
}

/// The VA-API decode element of `C`.
pub struct H26xDec<C: Codec> {
    // Field order is drop order, a codec's buffers go before the display they live on.
    pub(crate) codec: C,
    pub(crate) pics: Pics,
    /// How the input is framed, by the family linked or announced.
    framing: Framing,
}

// SAFETY: `SchedHint::Active`, the element runs on one scheduler thread and never shares its
// `Display`. The display preroll opens moves to that thread with the element, as do the buffers a
// codec, one of this crate's two, keeps on it.
unsafe impl<C: Codec> Send for H26xDec<C> {}

impl<C: Codec> Default for H26xDec<C> {
    fn default() -> Self {
        Self::new()
    }
}

impl<C: Codec> H26xDec<C> {
    pub const IN: SinkPad = decshell::IN;
    pub const OUT: SrcPad = decshell::OUT;

    pub fn new() -> Self {
        Self::with_zerocopy(None)
    }

    /// Zero-copy mode, decoded surfaces are exported as dma-bufs into `channel` instead of read
    /// back.
    pub fn new_zerocopy(channel: Arc<GpuFrameChannel>) -> Self {
        Self::with_zerocopy(Some(channel))
    }

    /// The decoder's counters, pictures and waits for the GPU.
    pub fn stats(&self) -> Arc<Stats> {
        Arc::clone(&self.pics.sh.stats)
    }

    /// Zero-copy pictures leave scaled into `target` by the decode call itself, placed in its box
    /// with bars when `fixed`, see [`crate::decproc`]. The driver must do decode processing for
    /// the stream's profile.
    pub fn with_shrink(mut self, target: Target, fixed: bool) -> Self {
        self.pics.shrink = Some((target, fixed));
        self
    }

    #[cfg(test)]
    pub(crate) fn with_export(mut self, export: crate::va::ExportFn) -> Self {
        self.pics.sh.export = export;
        self
    }

    // Cold, once per element.
    #[allow(clippy::disallowed_methods)]
    fn with_zerocopy(zerocopy: Option<Arc<GpuFrameChannel>>) -> Self {
        H26xDec {
            codec: C::default(),
            pics: Pics {
                va: None,
                retired: Vec::new(),
                slots: Vec::new(),
                held: Vec::new(),
                outs: Vec::new(),
                sessions: 0,
                shrink: None,
                sh: Shell::new(C::DESC.name, C::EIGHT, zerocopy),
            },
            framing: Framing::AnnexB,
        }
    }
}

impl<C: Codec> Decoder for H26xDec<C> {
    fn sh(&mut self) -> &mut Shell {
        &mut self.pics.sh
    }

    fn release(&mut self, id: ffi::VASurfaceID) {
        self.pics.release(id);
    }

    fn send(&mut self, ctx: &mut Ctx, out: &PendingOut) -> Result<bool, Error> {
        let sh = &mut self.pics.sh;
        if sh.zerocopy() {
            return Ok(sh.written(ctx, out) && sh.send_gpu(ctx, out)?);
        }
        let Some(mut buf) = sh.raw_slot(ctx, out)? else {
            return Ok(false);
        };
        let Some(display) = &sh.display else {
            return Ok(true);
        };
        let image = match MappedImage::acquire_for(
            display,
            out.surface,
            out.coded_w,
            out.coded_h,
            out.format,
        ) {
            Ok(image) => image,
            Err(e) => {
                sh.picture_failed(ctx, &e, K::Readback(e));
                return Ok(true);
            }
        };
        let rows = |plane: usize, row: u32, len: usize| image.row(plane, row, len);
        let copied = sh.copy(out, &mut buf, image.num_planes(), rows);
        drop(image);
        sh.send_raw(ctx, out, buf, copied);
        Ok(true)
    }

    fn discard(&mut self) {
        self.codec.discard_dpb(&mut self.pics);
    }

    fn end(&mut self) {
        self.codec.flush_dpb(&mut self.pics);
    }

    /// They go when the DPB lets them out.
    fn skip_held(&mut self, ctx: &Ctx) {
        for out in &mut self.pics.outs {
            if out.as_ref().is_some_and(|due| ctx.before_presentation(due.pts, Timestamp::ZERO)) {
                *out = None;
                ctx.count_drop();
            }
        }
    }
}

impl<C: Codec> Element for H26xDec<C> {
    fn desc(&self) -> &'static ElementDesc {
        if self.pics.sh.zerocopy() { C::DESC_ZEROCOPY } else { C::DESC }
    }

    fn preroll(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        self.pics.sh.preroll(ctx)
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        self.pics.sh.start(ctx)?;
        let linked =
            ctx.negotiated_sink(Self::IN).and_then(|format| ctx.family_name(format.family));
        self.framing = Framing::of(linked);
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let emitted = self.pics.sh.emitted;
        if !self.ready(ctx, &mut inputs)? {
            return Ok(Flow::Ok);
        }
        loop {
            if !self.send_next(ctx)? {
                return Ok(Flow::Ok);
            }
            while self.pics.exhausted() {
                if !self.pics.sh.in_flight.is_empty() {
                    // The sink's app drops the frame on any thread.
                    ctx.await_recycle();
                    ctx.await_outside();
                    self.take_back();
                    if self.pics.exhausted() {
                        return Ok(Flow::Ok);
                    }
                    continue;
                }
                if self.pics.sh.queue.is_empty() {
                    // the reorder holds them, its next picture goes out ahead
                    let mut ev = Events::new();
                    if !self.codec.bump(&mut ev) {
                        break; // held by the DPB alone, the drop in `decode` is the fuse
                    }
                    self.pics.apply(&ev);
                    continue;
                }
                if !self.send_next(ctx)? {
                    return Ok(Flow::Ok);
                }
            }
            // a picture put out goes downstream now, the next decode would hold it back
            if ctx.command_pending() || self.pics.sh.emitted != emitted {
                return Ok(Flow::Ok);
            }
            if self.pics.sh.first.holds(ctx) {
                return Ok(Flow::Ok);
            }
            let Some(unit) = inputs.pop() else { break };
            let (codec, sh) = (&mut self.codec, &mut self.pics.sh);
            sh.only = unit.flags.contains(BufferFlags::DECODE_ONLY);
            let au = unit.memory.data();
            codec.split(au, unit.flags.contains(BufferFlags::HEADER), &mut self.framing);
            if sh.side.gather(C::KIND, codec.nals(au), &unit.memory, unit.pts.0, &mut sh.hdr) {
                let (mastering, light) = (sh.hdr.mastering, sh.hdr.light);
                log!(
                    &*ctx,
                    Level::Debug,
                    "hdr_sei",
                    max_nits = mastering.max_luminance / 10_000,
                    max_cll = light.max_cll
                );
            }
            codec.decode(&mut self.pics, ctx, au, unit.pts, unit.duration);
        }
        Ok(Flow::Ok)
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if let Event::FormatChange(f) = event {
            let to = self.framing.turned(ctx.family_name(f.family));
            if to.is_lengths() != self.framing.is_lengths() {
                log!(&*ctx, Level::Debug, "framing", lengths = to.is_lengths());
            }
            self.framing = to;
        }
        self.on_event(ctx, event)
    }

    fn stop(&mut self, _ctx: &mut Ctx) {
        self.codec.reset();
        let pics = &mut self.pics;
        pics.slots.clear();
        pics.held.clear();
        pics.outs.clear();
        pics.retired.clear();
        pics.va = None;
        pics.sh.stop();
    }
}

#[cfg(test)]
mod tests {
    use profluens_core::harness::Harness;

    use super::*;
    use crate::export_failure::{H264, H265, units};
    use crate::{VaapiH264Dec, VaapiH265Dec};

    fn pictures<C: Codec>(dec: H26xDec<C>, stream: &[u8]) -> usize {
        let units = units(stream, C::KIND == profluens_video::h26x::Codec::H265);
        let largest = units.iter().map(|unit| unit.len()).max().expect("a unit");
        assert!(largest < 320 * 240 * 3 / 2, "a picture outgrows the slots");
        let mut harness = Harness::with_pool(dec, largest, 64);
        let mut shown = 0;
        for unit in &units {
            let buf = harness.alloc(unit);
            harness.push(buf).expect("push");
            shown += harness.drain_outputs().len();
        }
        shown + harness.eos().expect("eos").len()
    }

    /// Needs a device, skips without.
    #[test]
    fn slots_too_small_for_a_picture_grow_to_it() {
        let caps = crate::probe();
        let decodes = |family| caps.is_some_and(|caps| caps.supports(family));
        if !decodes("h264/annexb") || !decodes("h265/annexb") {
            eprintln!("skip, no VA-API device decodes h264 and h265");
            return;
        }
        assert_eq!(pictures(VaapiH264Dec::new(), H264), 20);
        assert_eq!(pictures(VaapiH265Dec::new(), H265), 20);
    }
}
