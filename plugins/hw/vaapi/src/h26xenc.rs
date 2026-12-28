//! The encode element H.264 and H.265 share, a `Codec` gives the headers and the driver's parameter
//! buffers. IDR and P pictures alone, no reordering, so a picture's number since its IDR is its
//! frame_num and its POC. Headers are authored here and sent packed where the driver takes them.

// the elements are public over a codec trait and state that stay this crate's
#![allow(private_bounds, private_interfaces)]

use std::sync::Arc;
use std::sync::atomic::Ordering;

use profluens_codec_parsers::config::NalCodec;
use profluens_core::batch::Inputs;
use profluens_core::ctx::Ctx;
use profluens_core::element::{Element, ElementDesc, Flow};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::format::Value;
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::log;
use profluens_core::log::Level;
use profluens_core::time::Timestamp;
use profluens_video::color::{HdrStatic, StreamColor};
use profluens_video::keys::keyed;

use crate::bitwriter::BitWriter;
use crate::enc::{self, EncEngine, FrameBufs, InFormat, PadOut, RawPixFmt, Stamp};
use crate::encshell::{self, BYTES, Incoming, Rate, Shell};
use crate::encside;
use crate::error::VaapiErrorKind as K;
use crate::ffi;
use crate::gpuframe::{GpuFrame, GpuFrameChannel};
use crate::gpuin::{GpuIn, Input};
use crate::probe::{self, EncRefs};
use crate::stats::Stats;
use crate::va::{self, Buffer as VaBuffer, SurfaceFormat, VaResult};

/// References a P picture takes at most. VDEnc searches two at the balanced target usage and three
/// at the best (iHD MaxRefIdx0), its HEVC low delay B takes three.
pub const REFS: u32 = 3;

/// The quantizer of a session no `qp` was given, also its PPS's init_qp.
pub const DEFAULT_QP: u8 = 26;

/// The largest quantizer, and the longest GOP, whose picture numbers fit the 8 bits their headers
/// give them.
const QP_MAX: u8 = 51;
const GOP_MAX: u32 = 256;

/// Both codecs code pictures whole multiples of this, H.264 macroblocks (7.4.2.1.1) and a multiple
/// of HEVC's MinCbSizeY (7.4.3.2.1), its partial edge CTBs are legal.
pub(crate) const ALIGN: u32 = 16;

/// A packed header, its VAConfigAttribEncPackedHeaders bit, its type and its bytes.
pub(crate) type Packed<'a> = (u32, u32, &'a [u8]);

/// What differs between the two.
pub(crate) trait Codec: Default + Send + 'static {
    const DESC: &'static ElementDesc;
    const DESC_GPU: &'static ElementDesc;
    const NALS: NalCodec;
    /// The families of a start code stream and a length prefixed one.
    const ANNEXB: &'static str;
    const PREFIXED: &'static str;
    /// Codes 10 bit pictures.
    const TEN: bool;
    /// VDEnc without being asked for it.
    const LOW_POWER: bool;
    /// Writes the input's HDR metadata as SEI, whatever colour the VUI is pinned to.
    const HDR_SEI: bool;
    /// Any of these packed header bits and the driver puts the parameter sets in the stream.
    const SETS: u32;

    /// What a session keeps for its parameter buffers.
    type State: Send;
    type Sequence: Copy;
    type Picture: Copy;
    type Slice: Copy;

    fn profile(ten: bool) -> (ffi::VAProfile, &'static str);

    /// References a session for pictures of `fmt` keeps on a driver that takes `driver`.
    fn refs(fmt: InFormat, driver: EncRefs) -> u32;

    /// Writes the parameter sets of a session about to open.
    fn open(&mut self, opening: &Opening<'_>) -> Opened<Self::State>;

    /// The parameter sets as the driver takes them.
    fn sets(session: &Session<Self>) -> impl Iterator<Item = Packed<'_>>;

    fn sequence(session: &Session<Self>, fmt: InFormat, rate: &Rate) -> Self::Sequence;

    fn picture(session: &Session<Self>, rate: &Rate, coded: ffi::VABufferID) -> Self::Picture;

    fn slice(&self, session: &Session<Self>) -> Self::Slice;

    /// The slice header, from its start code on, into an empty `writer`.
    fn slice_header(&self, session: &Session<Self>, writer: &mut BitWriter);

    /// The next picture opens a GOP, asked once for each one coded into.
    fn restart(&mut self) {}

    /// Picture `seq` is on the GPU, `side` its side records.
    fn queued(&mut self, _seq: u64, _side: &[u8]) {}

    /// Whether [`Codec::dress`] has something to add to picture `seq`.
    fn dresses(&self, _state: &Self::State, _seq: u64, _key: bool) -> bool {
        false
    }

    /// Adds what the driver does not write to the access unit of picture `seq`.
    fn dress(&mut self, _ctx: &Ctx, _state: &Self::State, _seq: u64, _key: bool, _: &mut Vec<u8>) {}

    /// The stream ended.
    fn ended(&self, _ctx: &Ctx) {}
}

/// A session about to open, for its parameter sets.
pub(crate) struct Opening<'a> {
    pub engine: &'a EncEngine,
    pub fmt: InFormat,
    pub ten: bool,
    pub low_power: bool,
    pub qp: u8,
    /// A bitrate is set.
    pub brc: bool,
    /// The colour the VUI states.
    pub vui: &'a StreamColor,
    /// The input's.
    pub hdr: &'a HdrStatic,
}

pub(crate) struct Opened<S> {
    pub state: S,
    pub level: u8,
    /// The parameter sets back to back, Annex B.
    pub head: Vec<u8>,
    /// The configuration record of a length prefixed stream.
    pub record: Vec<u8>,
}

pub(crate) struct Session<C: Codec> {
    pub engine: EncEngine,
    /// The parameter sets an IDR carries.
    pub head: Vec<u8>,
    packed_mask: u32,
    /// The next picture's number since its IDR, 0 makes it one.
    pub pos: u32,
    ten: bool,
    /// The colour it was opened for.
    color: StreamColor,
    /// Inter pictures are coded as B slices with both lists the previous pictures, for a driver
    /// that takes no P slice (as ffmpeg's p_to_gpb).
    pub gpb: bool,
    pub state: C::State,
}

impl<C: Codec> Session<C> {
    pub fn key(&self) -> bool {
        self.pos == 0
    }

    /// References the next picture takes, the pictures since its IDR up to what the engine keeps,
    /// 0 for an IDR.
    pub fn refs_now(&self) -> u32 {
        self.pos.min(self.engine.refs() as u32)
    }

    /// Those references, the last coded first, their surface and number. The initial list of
    /// H.264 (8.2.4.2.1) and RefPicSetStCurrBefore of H.265 (8.3.4).
    pub fn ref_list(&self) -> impl Iterator<Item = (ffi::VASurfaceID, u32)> {
        let back = |at: u32| (self.engine.recon_back(at as usize), self.pos - 1 - at);
        (0..self.refs_now()).map(back)
    }
}

/// VA-API H.264 or H.265 encoder element.
pub struct H26xEnc<C: Codec> {
    // Field order is drop order, what holds the display's handle goes before it.
    pub(crate) flight: enc::Flight,
    pub(crate) session: Option<Session<C>>,
    pub(crate) sh: Shell,

    rate: Rate,
    low_power: bool,
    /// The driver's quality level, 1 best to 7 fastest.
    quality: u32,
    keys: Option<(Arc<[i64]>, i64)>,
    /// The stamp of the frame before, for [`keyed`], none after a flush.
    key_prev: Option<i64>,

    prefixed: bool,
    bytes_out: bool,
    bufs: FrameBufs,
    slice_header: BitWriter,
    cadence: enc::IntraCadence,
    /// The picture size a zero-copy session opens at in `start`.
    ahead: Option<(u32, u32)>,
    /// The input's colour, stated in the VUI unless one is pinned.
    color: StreamColor,
    pinned: Option<StreamColor>,
    stats: Arc<Stats>,
    /// Waits for a picture in the driver, the encoder has its own thread.
    blocking: bool,
    fences: enc::Fences,
    reads: enc::Reads,
    pub(crate) codec: C,
}

// SAFETY: the element runs on one thread at a time, its group's after preroll, its own when
// Active or its upstream's when Passive. The display moves with it and is never used from two
// threads at once, which libva permits as nothing in it is thread affine.
unsafe impl<C: Codec> Send for H26xEnc<C> {}

#[cfg(test)]
impl<C: Codec> crate::enc_eos::Stage for H26xEnc<C> {
    fn staged(&mut self) -> &mut enc::Staged {
        &mut self.sh.staged
    }
}

impl<C: Codec> Default for H26xEnc<C> {
    fn default() -> Self {
        Self::new()
    }
}

impl<C: Codec> H26xEnc<C> {
    pub const IN: SinkPad = encshell::IN;
    pub const OUT: SrcPad = encshell::OUT;

    pub fn new() -> Self {
        H26xEnc {
            flight: enc::Flight::new(1),
            session: None,
            sh: Shell::new(C::DESC.name),
            rate: Rate::new(DEFAULT_QP, QP_MAX, GOP_MAX),
            low_power: C::LOW_POWER,
            quality: encshell::QUALITY_BALANCED,
            keys: None,
            key_prev: None,
            prefixed: false,
            bytes_out: false,
            bufs: FrameBufs::new(),
            slice_header: BitWriter::new(),
            cadence: enc::IntraCadence::default(),
            ahead: None,
            color: StreamColor::default(),
            pinned: None,
            stats: Arc::default(),
            blocking: false,
            fences: enc::Fences::new(),
            reads: enc::Reads::default(),
            codec: C::default(),
        }
    }

    /// `video/gpu` in, the frames of the producer on `channel`, NV12 and for H.265 P010 too, which
    /// encodes as Main 10.
    pub fn new_zerocopy(channel: Arc<GpuFrameChannel>) -> Self {
        let mut enc = Self::new();
        enc.sh.gpu = Some(GpuIn::new(channel));
        enc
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

    /// Constant-QP quantizer (0..51). The `qp` prop overrides.
    pub fn with_qp(mut self, qp: u8) -> Self {
        self.rate.set_qp(qp);
        self
    }

    /// Keyframe (IDR) period in frames (1 = all-intra). The `gop` prop overrides.
    pub fn with_gop(mut self, gop: u32) -> Self {
        self.rate.set_gop(gop);
        self
    }

    /// Also force an IDR on every frame within `tol` ns of one of the sorted `keys`.
    pub fn with_keys(mut self, keys: Arc<[i64]>, tol: i64) -> Self {
        self.keys = Some((keys, tol.max(0)));
        self
    }

    /// Target bitrate in kbit/s (0 = CQP). The `bitrate` prop overrides.
    pub fn with_bitrate(mut self, kbps: u32) -> Self {
        self.rate.kbps = kbps;
        self
    }

    /// HRD buffer depth in ms at the target bitrate (0 = off). The `hrd` prop overrides.
    pub fn with_hrd_ms(mut self, ms: u32) -> Self {
        self.rate.set_hrd_ms(ms);
        self
    }

    /// The colour the VUI states whatever the input announces, so a head written before the
    /// session (see `parameter_sets`) is the SPS it writes. An H.265 stream's SEI keeps the
    /// input's HDR metadata.
    pub fn with_colour(mut self, color: StreamColor) -> Self {
        self.pinned = Some(color);
        self
    }

    /// Opens the session for `width` x `height` pictures in `start`, beside the demuxer and the
    /// decoder, instead of on the first picture, at the depth the link names. A first picture of
    /// another size, depth or colour reopens it.
    pub fn with_ahead(mut self, width: u32, height: u32) -> Self {
        self.ahead = Some((width, height));
        self
    }

    /// Encodes on VDEnc (EncSliceLP) where the driver has it, on by default for H.265. The shader
    /// encoder (EncSlice) loads the render engine past what a 1080p60 stream leaves free.
    pub fn with_low_power(mut self, on: bool) -> Self {
        self.low_power = on;
        self
    }

    /// The driver's quality level, 1 best to 7 fastest, VPL's balanced 4 without one. Takes
    /// effect from the next IDR.
    pub fn with_quality_level(mut self, level: u32) -> Self {
        self.quality = level.clamp(1, 7);
        self
    }

    /// Pictures kept on the GPU at once, 1 to 4. With more than one the next picture is queued
    /// behind one still coding, so the engine never waits for the CPU between them.
    pub fn with_depth(mut self, depth: usize) -> Self {
        self.flight.set_depth(depth);
        self
    }

    /// Waits for a picture in the driver, in steps that let a seek's flush through, instead of
    /// asking for a timed wake. For an encoder on its own thread (Active), never one on its
    /// producer's (Passive), which would stall the producer.
    pub fn with_blocking_waits(mut self, on: bool) -> Self {
        self.blocking = on;
        self
    }

    /// The encoder's counters, pictures, polls and waits for the GPU.
    pub fn stats(&self) -> Arc<Stats> {
        Arc::clone(&self.stats)
    }

    /// The colour a session is opened for, another one opens it anew.
    fn opened_for(&self) -> StreamColor {
        if C::HDR_SEI { self.color } else { self.pinned.unwrap_or(self.color) }
    }

    /// Whether the session codes pictures of `fmt` as it is.
    fn session_fits(&self, fmt: InFormat) -> bool {
        self.session.as_ref().is_some_and(|s| {
            s.engine.codes(fmt) && s.ten == ten_bit::<C>(fmt) && s.color == self.opened_for()
        })
    }

    /// The next picture opens a GOP, nothing to do where it does already.
    fn restart(&mut self) {
        if let Some(s) = &mut self.session
            && s.pos > 0
        {
            s.pos = 0;
            self.codec.restart();
        }
    }

    pub(crate) fn ensure_session(&mut self, ctx: &mut Ctx, fmt: InFormat) -> bool {
        if self.session_fits(fmt) {
            return true;
        }
        if self.session.is_some() {
            log!(
                &*ctx,
                Level::Debug,
                "reinit",
                width = fmt.width,
                height = fmt.height,
                ten_bit = ten_bit::<C>(fmt)
            );
            self.reads.tell(ctx, &self.fences, true);
            self.fences.close(ctx);
            self.restart();
            self.session = None;
        }
        let record = match self.open_session(ctx, fmt) {
            Ok(record) => record,
            Err(kind) => {
                self.sh.warn(ctx, kind);
                return false;
            }
        };
        let family = match (self.bytes_out, self.prefixed) {
            (true, _) => BYTES,
            (false, true) => C::PREFIXED,
            (false, false) => C::ANNEXB,
        };
        self.sh.announce(ctx, family, fmt);
        if self.prefixed {
            let none = Timestamp::NONE;
            let stamp = Stamp { pts: none, duration: none, key: true, preview: false };
            self.sh.staged.push(record, stamp);
        }
        true
    }

    /// Opens the session for `fmt`, its configuration record.
    fn open_session(&mut self, ctx: &mut Ctx, fmt: InFormat) -> Result<Vec<u8>, K> {
        // cropping counts 2-sample units for 4:2:0 (H.264 7.4.2.1.1, H.265 7.4.3.2.1)
        if !fmt.width.is_multiple_of(2) || !fmt.height.is_multiple_of(2) {
            return Err(K::OddDimensions { width: fmt.width, height: fmt.height });
        }
        let ten = ten_bit::<C>(fmt);
        let (engine, entrypoint, packed_mask, gpb) = self.open_engine(ctx, fmt, ten)?;
        let low_power = entrypoint == ffi::VAEntrypointEncSliceLP;
        let opened = self.codec.open(&Opening {
            engine: &engine,
            fmt,
            ten,
            low_power,
            qp: self.rate.qp,
            brc: self.rate.kbps > 0,
            vui: self.pinned.as_ref().unwrap_or(&self.color),
            hdr: &self.color.hdr,
        });
        log!(
            &*ctx,
            Level::Info,
            "session",
            width = fmt.width,
            height = fmt.height,
            level = opened.level,
            ten_bit = ten
        );
        let refs = engine.refs();
        log!(&*ctx, Level::Info, "entrypoint", low_power = low_power, gpb = gpb, refs = refs);
        log!(&*ctx, Level::Debug, "packed_headers", mask = packed_mask);
        self.rate.log(ctx);
        self.stats.made(engine.surfaces_made(), 0);
        self.fences.open(ctx, engine.recon_ids().len());
        self.session = Some(Session {
            engine,
            head: opened.head,
            packed_mask,
            pos: 0,
            ten,
            color: self.opened_for(),
            gpb,
            state: opened.state,
        });
        Ok(opened.record)
    }

    /// The first entrypoint that takes the session, its packed headers and whether it wants low
    /// delay B.
    fn open_engine(
        &self,
        ctx: &Ctx,
        fmt: InFormat,
        ten: bool,
    ) -> Result<(EncEngine, ffi::VAEntrypoint, u32, bool), K> {
        let display = self.sh.display.as_ref().ok_or(K::NoDevice)?;
        let (profile, name) = C::profile(ten);
        let row = probe::probe().and_then(|caps| caps.profiles.iter().find(|p| p.name == name));
        let (enc, lp) = row.map_or((true, false), |p| (p.enc, p.enc_lp));
        if self.low_power && !lp && !C::LOW_POWER {
            log!(ctx, Level::Warn, "low_power_unavailable", fallback = "EncSlice");
        }
        let mut refused = K::NoEncodeEntrypoint { profile: name };
        for entrypoint in entrypoints(enc, lp, self.low_power).into_iter().flatten() {
            let attribute = ffi::VAConfigAttribEncPackedHeaders;
            let packed_mask = va::config_attribute(display, profile, entrypoint, attribute);
            let packed_mask = packed_mask.ok().flatten().unwrap_or(0);
            let driver = EncRefs::query(display, profile, entrypoint);
            let engine = EncEngine::new_packed(
                display,
                profile,
                entrypoint,
                self.rate.mode(),
                if ten { SurfaceFormat::P010 } else { SurfaceFormat::NV12 },
                fmt.width,
                fmt.height,
                ALIGN,
                packed_mask,
                C::refs(fmt, driver) as usize,
            );
            match engine {
                Ok(engine) => return Ok((engine, entrypoint, packed_mask, driver.gpb)),
                Err(e) => {
                    log!(ctx, Level::Info, "entrypoint_refused", status = e.status);
                    refused = K::SessionSetup(e);
                }
            }
        }
        Err(refused)
    }

    /// Reads the oldest picture in flight once the GPU is done with it and sends it, waiting
    /// for it as `how` says. False while it is still being coded, a wake asked for.
    fn finish(&mut self, ctx: &mut Ctx, how: enc::How) -> Result<bool, Error> {
        let Some(f) = self.flight.front() else {
            return Ok(true);
        };
        let fence = f.fence;
        if how != enc::How::Wait {
            let done = match how {
                // a signalled fence is the answer, the driver is not asked
                enc::How::Poll if fence == enc::Fence::Signalled => Ok(true),
                enc::How::Poll => f.coded.idle(),
                _ => {
                    let since = crate::stats::mark();
                    let done = loop {
                        match f.coded.wait(enc::WAIT_STEP_NS) {
                            Ok(false) if !ctx.command_pending() => {}
                            done => break done,
                        }
                    };
                    self.stats.waited(since);
                    done
                }
            };
            match done {
                Ok(true) => {}
                Ok(false) => {
                    // a fenced picture's completion wakes the encoder, the rest poll
                    if fence != enc::Fence::Pending {
                        self.stats.polled();
                        ctx.wake_within(enc::POLL_WAKE);
                    }
                    return Ok(false);
                }
                // read by the map below, iHD fails every picture after a coded buffer destroyed
                // unread
                Err(e) => self.sh.warn(ctx, K::Encode(e)),
            }
        }
        let Some(f) = self.flight.pop() else {
            return Ok(true);
        };
        // the map waits for the GPU
        let since = crate::stats::mark();
        let map = enc::map_coded(&f.coded);
        if how == enc::How::Wait {
            self.stats.waited(since);
        }
        self.reads.mapped(fence, how, since);
        self.reads.tell(ctx, &self.fences, false);
        self.stats.frame();
        // a picture that cannot be read takes its buffer along, the session makes another
        let Ok(map) = map.map_err(|e| self.sh.warn(ctx, K::Encode(e))) else {
            return Ok(true);
        };
        // a session goes once nothing of it is in flight
        let Some(s) = &mut self.session else {
            return Ok(true);
        };
        let (key, head) = (f.stamp.key, if f.head { &s.head[..] } else { &[] });
        log!(&*ctx, Level::Trace, "encoded", bytes = head.len() + map.len(), key = key);
        self.sh.frames += 1;
        if self.prefixed || self.codec.dresses(&s.state, f.seq, key) {
            let b = &mut self.bufs;
            b.coded.clear();
            b.coded.extend_from_slice(head);
            map.append_to(&mut b.coded);
            self.codec.dress(ctx, &s.state, f.seq, key, &mut b.coded);
            if self.prefixed {
                b.conv.clear();
                encside::annexb_to_lengths(C::NALS, &b.coded, &mut b.conv);
                std::mem::swap(&mut b.coded, &mut b.conv);
            }
            let out = &mut PadOut { ctx, pad: Self::OUT, name: self.sh.name };
            self.sh.staged.send_or_stage(out, &mut b.coded, f.stamp)?;
        } else {
            let out = &mut PadOut { ctx, pad: Self::OUT, name: self.sh.name };
            self.sh.staged.send_coded(out, &[head], &map, f.stamp)?;
        }
        match map.unmap() {
            Ok(()) => s.engine.put_coded(f.coded),
            Err(e) => self.sh.warn(ctx, K::Encode(e)),
        }
        Ok(true)
    }

    /// Reads every picture the GPU is done with, in order, a wake asked for the first it is not.
    fn finish_ready(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        self.flight.reap(self.session.as_mut().map(|s| &mut s.engine), false);
        while !self.flight.is_empty() && self.finish(ctx, enc::How::Poll)? {}
        Ok(())
    }

    /// With no input left, reads what is done. A full ring on an encoder with its own thread
    /// waits for its oldest picture in the driver, the engine busy with the rest. One with
    /// room keeps it for the next input, which must not wait behind a picture coding, and
    /// polls for the pictures in flight.
    fn finish_idle(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        if self.blocking && self.flight.full() {
            self.finish(ctx, enc::How::Step)?;
            return Ok(());
        }
        self.finish_ready(ctx)
    }

    /// How the ring full waits for the oldest picture.
    fn room(&self) -> enc::How {
        if self.blocking { enc::How::Step } else { enc::How::Poll }
    }

    /// Reads every picture in flight, waiting for each.
    pub(crate) fn finish_all(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        while !self.flight.is_empty() {
            self.finish(ctx, enc::How::Wait)?;
        }
        self.flight.reap(self.session.as_mut().map(|s| &mut s.engine), true);
        Ok(())
    }

    /// Why the next picture has to be a key, none when it need not be. Each picture asks once, in
    /// order.
    fn key_reason(&mut self, due: &Incoming<'_>, pos: u32) -> Option<&'static str> {
        // a source intra picture off its keyframe grid is a scene change, a P there smears for
        // frames, a quarter GOP from the last IDR at least, never off a key list's grid
        let cut = self.cadence.note(due.intra);
        let cut = cut && self.keys.is_none() && pos >= (self.rate.gop / 4).max(1);
        let at = due.pts.nanos().map(|at| at as i64);
        let prev = self.key_prev;
        self.key_prev = at.or(prev);
        let listed =
            |(keys, tol): &(Arc<[i64]>, i64)| at.is_some_and(|at| keyed(keys, *tol, prev, at));
        match pos {
            0 => None,
            _ if due.preview => Some("preview"),
            _ if cut => Some("intra"),
            _ if self.keys.as_ref().is_some_and(listed) => Some("key_list"),
            _ => None,
        }
    }

    /// Hands the picture to the GPU, it goes out on [`Self::finish`]. `frame` is the producer's
    /// picture the GPU reads, held until then.
    pub(crate) fn encode(
        &mut self,
        ctx: &mut Ctx,
        input: Input<'_>,
        frame: Option<GpuFrame>,
        due: Incoming<'_>,
    ) -> Result<(), Error> {
        let made = |s: &Session<C>| (s.pos, s.engine.surfaces_made(), s.engine.coded_made());
        let Some((pos, surfaces, coded_bufs)) = self.session.as_ref().map(made) else {
            return Ok(());
        };
        if let Some(reason) = self.key_reason(&due, pos) {
            log!(&*ctx, Level::Debug, "forced_key", pts = due.pts, reason = reason);
            self.restart();
        }
        let queued = self.queue(input);
        let Some(s) = &mut self.session else {
            return Ok(());
        };
        self.stats.made(s.engine.surfaces_made() - surfaces, 0);
        let coded_bufs = u64::from(s.engine.coded_made() - coded_bufs);
        self.stats.coded_bufs.fetch_add(coded_bufs, Ordering::Relaxed);
        let (coded, head) = match queued {
            Ok(queued) => queued,
            Err(e) => {
                self.sh.warn(ctx, K::Encode(e));
                return Ok(());
            }
        };
        self.rate.dirty = false; // the RC/HRD update rode this frame's submission
        let key = s.key();
        let (slot, recon, dpy) = (s.engine.recon_slot(), s.engine.recon_cur(), s.engine.dpy());
        s.engine.advance_recon();
        s.pos += 1;
        if due.preview || s.pos >= self.rate.gop {
            self.restart();
        }
        let (seq, fence) = self.fences.queued(ctx, dpy, recon, slot);
        self.codec.queued(seq, due.side);
        let stamp = Stamp { pts: due.pts, duration: due.duration, key, preview: due.preview };
        self.flight.push(enc::InFlight { coded, head, stamp, _frame: frame, seq, fence });
        Ok(())
    }

    /// Hands one picture to the GPU, its coded buffer and whether the parameter sets go in front.
    fn queue(&mut self, input: Input<'_>) -> VaResult<(VaBuffer, bool)> {
        let (Some(display), Some(fmt), Some(s)) =
            (&self.sh.display, self.sh.in_fmt, &mut self.session)
        else {
            return Err(va::VaError { status: ffi::VA_STATUS_ERROR_INVALID_VALUE, ctx: "session" });
        };
        let surface = match input {
            Input::Raw(data) => s.engine.upload(display, data, fmt.pixfmt)?,
            Input::Surface(surface) => surface,
        };
        let coded = s.engine.take_coded(display)?;

        let (bufs, rate, key) = (&mut self.bufs, &self.rate, s.key());
        let built = (|| {
            let engine = &s.engine;
            if key {
                let sequence = C::sequence(s, fmt, rate);
                bufs.param(display, engine, ffi::VAEncSequenceParameterBufferType, &sequence)?;
                // iHD encodes at its fastest target usage (7) without one, VPL's balanced 4 is ours
                bufs.hold.push(encshell::quality_buffer(display, engine, self.quality)?);
            }
            rate.buffers(display, engine, key, (1, QP_MAX.into()), fmt.fps, &mut bufs.hold)?;
            if key {
                for (bit, kind, nals) in C::sets(s) {
                    if s.packed_mask & bit != 0 {
                        bufs.packed(display, engine, kind, nals, nals.len() as u32 * 8, true)?;
                    }
                }
            }
            let picture = C::picture(s, rate, coded.id());
            bufs.param(display, engine, ffi::VAEncPictureParameterBufferType, &picture)?;
            if s.packed_mask & ffi::VA_ENC_PACKED_HEADER_SLICE != 0 {
                let writer = &mut self.slice_header;
                writer.clear();
                self.codec.slice_header(s, writer);
                let (kind, bits) = (ffi::VAEncPackedHeaderSlice, writer.bit_len());
                bufs.packed(display, engine, kind, writer.as_bytes(), bits, false)?;
            }
            let slice = self.codec.slice(s);
            bufs.param(display, engine, ffi::VAEncSliceParameterBufferType, &slice)
        })();
        let queued = built.and_then(|()| bufs.queue(&s.engine, surface));
        bufs.hold.clear();
        if let Err(e) = queued {
            // read out and kept, not destroyed unread, the next picture writes it over
            enc::discard_coded(Some(&mut s.engine), coded);
            return Err(e);
        }
        // Without packed headers the coded buffer holds only the slice, the sets go in front.
        Ok((coded, key && s.packed_mask & C::SETS == 0))
    }

    fn process_gpu(&mut self, ctx: &mut Ctx, inputs: &mut Inputs<'_>) -> Result<(), Error> {
        loop {
            self.sh.drain(ctx)?;
            // a seek's flush waits behind no picture it would discard
            if self.sh.staged.full() || ctx.command_pending() {
                return Ok(());
            }
            // room on the GPU first, the oldest picture read if it is done, else the input
            // waits for the wake and the caller goes on
            if self.flight.full() && !self.finish(ctx, self.room())? {
                return Ok(());
            }
            let Some(inbuf) = inputs.pop() else { break };
            log!(&*ctx, Level::Trace, "input", pts = inbuf.pts);
            let Some((fmt, frame)) = self.sh.frame(ctx, &inbuf, C::TEN) else { continue };
            // a session rebuilt reads its pictures first
            if !self.session_fits(fmt) {
                self.finish_all(ctx)?;
            }
            if !self.ensure_session(ctx, fmt) {
                continue; // warned inside
            }
            let coded = self.session.as_ref().map_or((0, 0), |s| s.engine.coded());
            if let Some(surface) = self.sh.import(ctx, &frame, coded)? {
                // the GPU codes it while the next picture is prepared, a full ring returns above
                self.encode(ctx, Input::Surface(surface), Some(frame), Incoming::of(&inbuf))?;
            }
        }
        self.sh.drain(ctx)
    }

    fn process_raw(&mut self, ctx: &mut Ctx, inputs: &mut Inputs<'_>) -> Result<(), Error> {
        self.sh.read_in_format(ctx);
        loop {
            self.sh.drain(ctx)?;
            // a seek's flush waits behind no picture it would discard
            if self.sh.staged.full() || ctx.command_pending() {
                return Ok(());
            }
            let Some(inbuf) = inputs.pop() else { break };
            let Some(fmt) = self.sh.raw(ctx, &inbuf) else { continue };
            // every picture out first, a session rebuilt or the one upload surface waits for them
            self.finish_all(ctx)?;
            if !self.ensure_session(ctx, fmt) {
                continue; // warned inside
            }
            self.encode(ctx, Input::Raw(inbuf.memory.data()), None, Incoming::of(&inbuf))?;
            // the GPU codes it while the caller goes on, it leaves on the next pass
            break;
        }
        self.sh.drain(ctx)
    }
}

fn ten_bit<C: Codec>(fmt: InFormat) -> bool {
    C::TEN && fmt.pixfmt == RawPixFmt::P010
}

/// The entrypoints a session tries in order, VDEnc first when asked or alone, the shader encoder
/// where it refuses the session (Gen9's takes no VBR, others no small picture). VDEnc-only parts
/// offer EncSliceLP alone.
pub(crate) fn entrypoints(enc: bool, lp: bool, low_power: bool) -> [Option<ffi::VAEntrypoint>; 2] {
    let vdenc = (lp && (low_power || !enc)).then_some(ffi::VAEntrypointEncSliceLP);
    [vdenc, enc.then_some(ffi::VAEntrypointEncSlice)]
}

impl<C: Codec> Element for H26xEnc<C> {
    fn desc(&self) -> &'static ElementDesc {
        if self.sh.gpu.is_some() { C::DESC_GPU } else { C::DESC }
    }

    fn preroll(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        let layouts = [SurfaceFormat::NV12, SurfaceFormat::P010];
        self.sh.preroll(ctx, if C::TEN { &layouts } else { &layouts[..1] })
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        self.rate.start(ctx);
        if let Some(Value::Int(on)) = ctx.prop("low-power") {
            self.low_power = on != 0;
        }
        let family = ctx.negotiated_src(Self::OUT).and_then(|f| ctx.family_name(f.family));
        self.prefixed = family == Some(C::PREFIXED);
        self.bytes_out = family == Some(BYTES);
        if let Some(format) = ctx.negotiated_sink(Self::IN) {
            self.color = StreamColor::read(ctx, format);
        }
        self.sh.start(ctx)?;
        if let Some((width, height)) = self.ahead
            && let Ok(fmt) = self.sh.gpu_format(width, height, C::TEN)
            && self.sh.ensure_display(ctx)
        {
            self.ensure_session(ctx, fmt);
        }
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        if !self.sh.resume(ctx)? {
            return Ok(Flow::Ok);
        }
        while let Some(c) = ctx.io().next_completion() {
            if let Some((seq, signalled)) = self.fences.completed(&c) {
                self.flight.unfence(seq, signalled);
            }
        }
        self.finish_ready(ctx)?;
        if !self.sh.ensure_display(ctx) {
            while inputs.pop().is_some() {}
            return Ok(Flow::Ok);
        }
        if self.sh.gpu.is_some() {
            self.process_gpu(ctx, &mut inputs)?;
        } else {
            self.process_raw(ctx, &mut inputs)?;
        }
        self.finish_idle(ctx)?;
        Ok(Flow::Ok)
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        let open = self.session.is_some();
        match event {
            Event::FormatChange(format) => self.color = StreamColor::read(ctx, format),
            Event::FlushStart => {
                self.flight.park(self.session.as_mut().map(|s| &mut s.engine));
                self.cadence.reset();
                self.key_prev = None;
                self.restart();
            }
            Event::Eos => self.finish_all(ctx)?,
            Event::PropChanged { .. } if encshell::forces_key(ctx, event, open) => self.restart(),
            _ => self.rate.event(&mut self.sh, ctx, event, open),
        }
        self.sh.event(ctx, event)?;
        if matches!(event, Event::Eos) {
            self.codec.ended(ctx);
        }
        Ok(())
    }

    fn stop(&mut self, ctx: &mut Ctx) {
        // read and dropped before the session goes
        self.flight.park(None);
        self.flight.reap(None, true);
        self.sh.stop();
        self.reads.tell(ctx, &self.fences, true);
        self.fences.close(ctx);
        self.session = None;
        self.sh.close();
    }
}

#[cfg(test)]
// Test vectors, not an element hot path.
#[allow(clippy::disallowed_methods)]
mod tests {
    use profluens_core::buffer::BufferFlags;
    use profluens_core::bus::BusMessage;
    use profluens_core::format::ValueDesc;
    use profluens_core::harness::Harness;

    use super::*;
    use crate::h264enc::{H264, VaapiH264Enc};
    use crate::h265enc::H265;

    fn encodes<C: Codec>(test: &str) -> bool {
        let ok = crate::probe().is_some_and(|caps| caps.supports_encode(C::ANNEXB));
        if !ok {
            eprintln!("skip {test}: no VA-API {} encode", C::ANNEXB);
        }
        ok
    }

    fn due(pts: Timestamp) -> Incoming<'static> {
        Incoming { side: &[], pts, duration: Timestamp::NONE, preview: false, intra: false }
    }

    fn has_idr<C: Codec>(au: &[u8]) -> bool {
        profluens_video::h26x::annexb_nals(au).any(|nal| match C::NALS {
            NalCodec::H264 => nal[0] & 0x1F == 5,
            NalCodec::H265 => matches!(nal[0] >> 1 & 0x3F, 19 | 20),
        })
    }

    #[test]
    fn vdenc_goes_first_when_asked_or_alone() {
        let (lp, shader) = (ffi::VAEntrypointEncSliceLP, ffi::VAEntrypointEncSlice);
        let order = |enc, has_lp, low_power| -> Vec<_> {
            entrypoints(enc, has_lp, low_power).into_iter().flatten().collect()
        };
        assert_eq!(order(true, true, true), [lp, shader], "the shader encoder behind it");
        assert_eq!(order(true, true, false), [shader], "not asked for");
        assert_eq!(order(false, true, false), [lp], "the only one there is");
        assert_eq!(order(true, false, true), [shader], "asked for and not there");
        assert_eq!(order(false, false, true), [], "no encoder");
    }

    fn preview_then_key<C: Codec>() {
        let test = C::DESC.name;
        if !encodes::<C>(test) {
            return;
        }
        let (w, h) = (384u32, 128u32);
        let mut hx = Harness::with_pool(H26xEnc::<C>::new(), 256 * 1024, 16);
        hx.fix_sink_format(
            H26xEnc::<C>::IN,
            "video/raw",
            &[
                ("width", ValueDesc::Int(w.into())),
                ("height", ValueDesc::Int(h.into())),
                ("pixfmt", ValueDesc::Id("nv12")),
                ("fps", ValueDesc::Rat(25, 1)),
            ],
        );
        for i in 0..6u64 {
            let frame: Vec<u8> = (0..(w * h * 3 / 2) as usize)
                .map(|p| ((p as u64 + i * 7) % 220 + 16) as u8)
                .collect();
            let mut b = hx.alloc(&frame);
            b.pts = Timestamp::from_nanos(i * 40_000_000);
            if i == 0 {
                b.flags = BufferFlags::PREVIEW;
            }
            hx.push(b).expect("pushed");
        }
        // the last picture leaves with the end, the GPU had it in flight
        let out = hx.eos().expect("the end");
        assert_eq!(out.len(), 6, "every picture coded");
        let key = |i: usize| out[i].flags.contains(BufferFlags::KEYFRAME);
        let preview = |i: usize| out[i].flags.contains(BufferFlags::PREVIEW);
        assert!(key(0) && preview(0), "the preview is a key and says so, {:?}", out[0].flags);
        assert!(key(1) && !preview(1), "the run opens on a key of its own, {:?}", out[1].flags);
        assert!(!key(2) && !preview(2), "then the gop runs on, {:?}", out[2].flags);
        let idr = |i: usize| has_idr::<C>(out[i].memory.data());
        assert!(idr(0) && idr(1) && !idr(2), "the flags match the slices");
    }

    #[test]
    fn a_preview_and_the_picture_after_it_are_both_keys() {
        preview_then_key::<H264>();
        preview_then_key::<H265>();
    }

    /// A picture near a listed time is a key, once for each time, and the source's own scene cuts
    /// make none beside the list.
    fn keys_as_listed<C: Codec>() {
        let test = C::DESC.name;
        if !encodes::<C>(test) {
            return;
        }
        let (w, h, frame_ns) = (384u32, 128u32, 40_000_000u64);
        let keys: Arc<[i64]> =
            [3u64, 7].iter().map(|at| (at * frame_ns + 9_000_000) as i64).collect();
        let enc = H26xEnc::<C>::new().with_gop(100).with_keys(keys, 10_000_000);
        let mut hx = Harness::with_pool(enc, 256 * 1024, 64);
        let fields = [
            ("width", ValueDesc::Int(w.into())),
            ("height", ValueDesc::Int(h.into())),
            ("pixfmt", ValueDesc::Id("nv12")),
        ];
        hx.fix_sink_format(H26xEnc::<C>::IN, "video/raw", &fields);
        for at in 0..60u64 {
            let mut picture = hx.alloc(&noise(w, h, at));
            picture.pts = Timestamp::from_nanos(at * frame_ns);
            if at == 45 {
                picture.flags = BufferFlags::INTRA;
            }
            hx.push(picture).expect("pushed");
        }
        let out = hx.eos().expect("the end");
        let keys: Vec<usize> =
            (0..out.len()).filter(|at| has_idr::<C>(out[*at].memory.data())).collect();
        assert_eq!((out.len(), keys), (60, vec![0, 3, 7]), "{test}");
    }

    #[test]
    fn a_key_list_places_the_keys() {
        keys_as_listed::<H264>();
        keys_as_listed::<H265>();
    }

    /// A flush while a picture is on the GPU, the pictures after it code clean and open on a
    /// key. iHD 26.1 fails every picture after a coded buffer destroyed unread.
    fn flush_with_one_in_flight<C: Codec>() {
        let test = C::DESC.name;
        if !encodes::<C>(test) {
            return;
        }
        let (w, h) = (384u32, 128u32);
        let mut hx = Harness::with_pool(H26xEnc::<C>::new().with_bitrate(500), 256 * 1024, 16);
        hx.fix_sink_format(
            H26xEnc::<C>::IN,
            "video/raw",
            &[
                ("width", ValueDesc::Int(w.into())),
                ("height", ValueDesc::Int(h.into())),
                ("pixfmt", ValueDesc::Id("nv12")),
                ("fps", ValueDesc::Rat(25, 1)),
            ],
        );
        let frame = |i: u64| -> Vec<u8> {
            (0..(w * h * 3 / 2) as usize).map(|p| ((p as u64 + i * 7) % 220 + 16) as u8).collect()
        };
        for i in 0..4u64 {
            let mut b = hx.alloc(&frame(i));
            b.pts = Timestamp::from_nanos(i * 40_000_000);
            hx.push(b).expect("pushed");
        }
        while hx.pull(H26xEnc::<C>::OUT).is_some() {}
        hx.seek(0, Timestamp::from_nanos(10 * 40_000_000)).expect("the flush");
        for i in 10..16u64 {
            let mut b = hx.alloc(&frame(i));
            b.pts = Timestamp::from_nanos(i * 40_000_000);
            hx.push(b).expect("pushed");
        }
        let out = hx.eos().expect("the end");
        let warned: Vec<String> = hx
            .bus_messages()
            .into_iter()
            .filter_map(|m| match m {
                BusMessage::Warning { error, .. } => Some(format!("{error}")),
                _ => None,
            })
            .collect();
        assert!(warned.is_empty(), "{test} warned {warned:?}");
        assert_eq!(out.len(), 6, "{test} every picture after the flush");
        assert!(out[0].flags.contains(BufferFlags::KEYFRAME), "{test} the run opens on a key");
    }

    #[test]
    fn the_pictures_after_a_flush_with_one_in_flight_code_clean() {
        flush_with_one_in_flight::<H264>();
        flush_with_one_in_flight::<H265>();
    }

    #[repr(C)]
    struct Timespec {
        sec: i64,
        nsec: i64,
    }

    unsafe extern "C" {
        fn clock_gettime(clock: i32, ts: *mut Timespec) -> i32;
    }

    /// CPU time of every thread of the process, ns, the driver's included.
    fn cpu_ns() -> u64 {
        const CLOCK_PROCESS_CPUTIME_ID: i32 = 2;
        let mut ts = Timespec { sec: 0, nsec: 0 };
        // SAFETY: ts is a valid out struct for the call.
        let r = unsafe { clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &mut ts) };
        assert_eq!(r, 0, "clock_gettime");
        ts.sec as u64 * 1_000_000_000 + ts.nsec as u64
    }

    /// A bare context on a pool of `slots` slots of `slot` bytes, the element driven by hand.
    fn bare_ctx(slot: usize, slots: u32) -> (Ctx, profluens_core::bus::Bus) {
        use profluens_core::memory::{Pool, PoolConfig};
        let pool = Pool::with_config(PoolConfig::heap(slot, slots));
        let (bus_tx, bus) = profluens_core::bus::Bus::channel();
        (profluens_core::harness::bare_ctx(pool, bus_tx, 1, 1), bus)
    }

    type Out = profluens_core::buffer::Buffer;

    /// Codes `input` and reads it, the pictures out.
    fn code(el: &mut VaapiH264Enc, ctx: &mut Ctx, input: Input<'_>, i: u64) -> Vec<Out> {
        let pts = Timestamp::from_nanos(i * 33_333_333);
        el.encode(ctx, input, None, due(pts)).expect("coded");
        el.finish_all(ctx).expect("read");
        let mut batch = ctx.take_output(VaapiH264Enc::OUT);
        std::iter::from_fn(|| batch.pop_front()).collect()
    }

    /// A picture the driver refuses leaves its coded buffer to the next. A flush with a
    /// picture in flight parks it unread, the pictures after read it and take its buffer back,
    /// so the session makes one more at most and codes on.
    #[test]
    fn a_refused_picture_and_a_flush_keep_the_coded_buffer() {
        let test = "a_refused_picture_and_a_flush_keep_the_coded_buffer";
        if !encodes::<H264>(test) {
            return;
        }
        let (w, h) = (320u32, 240u32);
        let fmt = InFormat { width: w, height: h, pixfmt: RawPixFmt::Nv12, fps: (30, 1) };
        let (mut ctx, bus) = bare_ctx(256 * 1024, 16);
        let mut el = VaapiH264Enc::new();
        assert!(el.sh.ensure_display(&mut ctx), "{test} display");
        el.sh.in_fmt = Some(fmt);
        assert!(el.ensure_session(&mut ctx, fmt), "{test} session");
        let made = |el: &VaapiH264Enc| el.session.as_ref().map(|s| s.engine.coded_made());
        let (frame, bad) = (noise(w, h, 1), Input::Surface(ffi::VA_INVALID_SURFACE));
        assert_eq!(code(&mut el, &mut ctx, Input::Raw(&frame), 0).len(), 1, "{test} first");
        assert_eq!(made(&el), Some(1), "{test} one buffer");

        assert!(code(&mut el, &mut ctx, bad, 1).is_empty(), "{test} a refused picture is none");
        let warned =
            std::iter::from_fn(|| bus.try_recv()).any(|m| matches!(m, BusMessage::Warning { .. }));
        assert!(warned, "{test} the refusal is a warning");
        let out = code(&mut el, &mut ctx, Input::Raw(&frame), 2);
        assert_eq!((out.len(), made(&el)), (1, Some(1)), "{test} the next picture, same buffer");

        let pts = Timestamp::from_nanos(3 * 33_333_333);
        el.encode(&mut ctx, Input::Raw(&frame), None, due(pts)).expect("3");
        assert!(!el.flight.is_empty(), "{test} a picture in flight at the flush");
        el.event(&mut ctx, &Event::FlushStart).expect("the flush");
        assert!(el.flight.is_empty() && ctx.take_output(VaapiH264Enc::OUT).is_empty());
        assert_eq!(el.flight.parked(), 1, "{test} the flush waits for no picture");
        for i in 4..10 {
            let out = code(&mut el, &mut ctx, Input::Raw(&noise(w, h, i)), i);
            assert_eq!(out.len(), 1, "{test} picture {i} after the flush");
            let idr = has_idr::<H264>(out[0].memory.data());
            assert_eq!(idr, i == 4, "{test} the run after the flush opens on a key");
        }
        assert_eq!(el.flight.parked(), 0, "{test} the parked picture was read");
        assert!(made(&el) <= Some(2), "{test} one buffer more at most");
        el.stop(&mut ctx);
    }

    /// A session coding from its producer's surfaces makes no upload surface of its own, the
    /// first raw picture makes it.
    #[test]
    fn the_upload_surface_waits_for_a_raw_picture() {
        let test = "the_upload_surface_waits_for_a_raw_picture";
        if !encodes::<H264>(test) {
            return;
        }
        let (w, h) = (320u32, 240u32);
        let fmt = InFormat { width: w, height: h, pixfmt: RawPixFmt::Nv12, fps: (30, 1) };
        let (mut ctx, _bus) = bare_ctx(256 * 1024, 16);
        let mut el = VaapiH264Enc::new();
        let stats = el.stats();
        assert!(el.sh.ensure_display(&mut ctx), "{test} display");
        el.sh.in_fmt = Some(fmt);
        assert!(el.ensure_session(&mut ctx, fmt), "{test} session");
        let refs = el.session.as_ref().map(|s| s.engine.recon_ids().len() as u64);
        let input = |el: &VaapiH264Enc| el.session.as_ref().and_then(|s| s.engine.input());
        let producer = el.sh.display.as_ref().map(|d| va::Surfaces::new_nv12(d, w, h, 1));
        let producer = producer.expect("display").expect("a producer's surface");
        for i in 0..3 {
            let out = code(&mut el, &mut ctx, Input::Surface(producer.ids()[0]), i);
            assert_eq!(out.len(), 1, "{test} picture {i} from the producer's surface");
        }
        assert_eq!(input(&el), None, "{test} no upload surface");
        assert_eq!(Some(stats.snapshot().surfaces), refs, "{test} the references alone");
        assert_eq!(code(&mut el, &mut ctx, Input::Raw(&noise(w, h, 3)), 3).len(), 1);
        assert!(input(&el).is_some(), "{test} the raw picture made it");
        assert_eq!(Some(stats.snapshot().surfaces), refs.map(|r| r + 1), "{test} and one more");
        assert_eq!(code(&mut el, &mut ctx, Input::Raw(&noise(w, h, 4)), 4).len(), 1);
        assert_eq!(Some(stats.snapshot().surfaces), refs.map(|r| r + 1), "{test} made once");
        drop(producer);
        el.stop(&mut ctx);
    }

    /// A noisy picture, so an intra picture codes to a realistic size.
    fn noise(w: u32, h: u32, seed: u64) -> Vec<u8> {
        let mut x = seed | 1;
        (0..(w * h * 3 / 2) as usize)
            .map(|p| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                ((p as u64 % 1920) / 8 + (x & 31) + 16) as u8
            })
            .collect()
    }

    /// Per picture CPU and wall time of the encoder at 1080p, every picture coded from the
    /// engine's input surface uploaded once, so the time is the encoder's own and no upload's.
    /// All intra (`gop` 1) and a 60 picture GOP, best of five runs of 300.
    /// `cargo test -p profluens-vaapi --lib --release -- --ignored --nocapture --test-threads=1
    /// time_1080p_encode`
    #[test]
    #[ignore]
    fn time_1080p_encode() {
        let test = "time_1080p_encode";
        if !encodes::<H264>(test) {
            return;
        }
        const FRAMES: u64 = 300;
        let (w, h) = (1920u32, 1080u32);
        let fmt = InFormat { width: w, height: h, pixfmt: RawPixFmt::Nv12, fps: (30, 1) };
        let frame = noise(w, h, 7);
        for gop in [1u32, 60] {
            let (mut best_cpu, mut best_wall, mut bytes) = (u64::MAX, u64::MAX, 0usize);
            for run in 0..5 {
                let (mut ctx, _bus) = bare_ctx(4 << 20, 16);
                let mut el = VaapiH264Enc::new().with_gop(gop);
                assert!(el.sh.ensure_display(&mut ctx), "{test} display");
                el.sh.in_fmt = Some(fmt);
                assert!(el.ensure_session(&mut ctx, fmt), "{test} session");
                let pic = |el: &mut VaapiH264Enc, ctx: &mut Ctx, input: Input<'_>, i: u64| {
                    code(el, ctx, input, i).iter().map(|b| b.memory.len()).sum::<usize>()
                };
                pic(&mut el, &mut ctx, Input::Raw(&frame), 0);
                let surface = el.session.as_ref().and_then(|s| s.engine.input()).expect("input");
                let (mut cpu, mut wall) = (0u64, 0u64);
                bytes = 0;
                for i in 1..=FRAMES {
                    let (c0, t0) = (cpu_ns(), std::time::Instant::now());
                    bytes += pic(&mut el, &mut ctx, Input::Surface(surface), i);
                    cpu += cpu_ns() - c0;
                    wall += t0.elapsed().as_nanos() as u64;
                }
                el.stop(&mut ctx);
                let (c, t) = (cpu / FRAMES, wall / FRAMES);
                eprintln!("{test} gop {gop} run {run}, cpu {c} ns/picture, wall {t} ns/picture");
                (best_cpu, best_wall) = (best_cpu.min(c), best_wall.min(t));
            }
            let mean = bytes as u64 / FRAMES;
            eprintln!(
                "{test} gop {gop} best, cpu {best_cpu} ns/picture, wall {best_wall} ns/picture, \
                 {mean} bytes/picture"
            );
        }
    }
}
