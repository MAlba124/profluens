//! A producer that hands its pictures on as queued, the dma-buf's fence ordering the consumer's
//! reads, codes what one that waits for each picture codes, byte for byte, with the encoder
//! keeping one to three pictures on the GPU, on its own thread and inline on the decoder's, with
//! and without vaapipostproc between. The same for each decoder, AV1 with film grain too, whose
//! picture is a second surface. Skips without VA-API decode of the codec and H.264 encode.

// Test code.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

#[path = "common/av1.rs"]
mod av1;
#[path = "common/chain.rs"]
mod chain;

use std::sync::Arc;
use std::sync::mpsc;

use profluens_core::batch::Inputs;
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::format::OfferDesc;
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::pipeline::Pipeline;
use profluens_core::time::Timestamp;

use profluens_vaapi::gpuframe::{FrameRx, GpuFrameChannel, GpuFrameHeader, Handoff, wait_readable};
use profluens_vaapi::vpp::{Target, VaapiPostProc};
use profluens_vaapi::{Stats, VaapiAv1Dec, VaapiH264Dec, VaapiH264Enc, VaapiH265Dec, VaapiVp9Dec};

use chain::{Codec, Collect, UnitSrc};

const IPB: &[u8] = include_bytes!("fixtures/ipb_320x240.h264");
const HEVC: &[u8] = include_bytes!("fixtures/ipb_320x240.hevc");
const VP9: &[u8] = include_bytes!("fixtures/alloc_352x288.ivf");
/// The fixture over again, so the surfaces and the in-flight ring cycle.
const LOOPS: usize = 6;

#[derive(Clone, Copy)]
struct Shape {
    handoff: Handoff,
    depth: usize,
    inline: bool,
    vpp: bool,
    /// A pipeline with a reactor, the encoder woken by each picture's fence instead of a timer.
    reactor: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stream {
    H264,
    H265,
    Vp9,
    Av1,
    Av1Grain,
}

impl Stream {
    fn family(self) -> &'static str {
        match self {
            Stream::H264 => "h264/annexb",
            Stream::H265 => "h265/annexb",
            Stream::Vp9 => "vp9",
            Stream::Av1 | Stream::Av1Grain => "av1",
        }
    }

    fn units(self) -> Vec<Vec<u8>> {
        let one = match self {
            Stream::H264 => Codec::H264.units(IPB),
            Stream::H265 => Codec::H265.units(HEVC),
            Stream::Vp9 => av1::demux_ivf(VP9),
            Stream::Av1 => av1::demux_ivf(av1::TOOLS),
            Stream::Av1Grain => av1::demux_ivf(av1::GRAIN),
        };
        (0..LOOPS).flat_map(|_| one.clone()).collect()
    }

    fn decoder(self, channel: &Arc<GpuFrameChannel>) -> (Box<dyn Element>, Arc<Stats>) {
        let c = Arc::clone(channel);
        match self {
            Stream::H264 => {
                let d = VaapiH264Dec::new_zerocopy(c);
                let s = d.stats();
                (Box::new(d), s)
            }
            Stream::H265 => {
                let d = VaapiH265Dec::new_zerocopy(c);
                let s = d.stats();
                (Box::new(d), s)
            }
            Stream::Vp9 => {
                let d = VaapiVp9Dec::new_zerocopy(c);
                let s = d.stats();
                (Box::new(d), s)
            }
            Stream::Av1 | Stream::Av1Grain => {
                let d = VaapiAv1Dec::new_zerocopy(c);
                let s = d.stats();
                (Box::new(d), s)
            }
        }
    }
}

struct Out {
    frames: Vec<(Timestamp, Vec<u8>)>,
    dec_waits: u64,
    vpp_waits: u64,
    enc_waits: u64,
    enc_polls: u64,
    /// Coded buffers the encoder made, one a picture it keeps in flight, reused after.
    enc_coded_bufs: u64,
}

fn encode(stream: Stream, s: Shape) -> Out {
    let (tx, rx) = mpsc::channel();
    let mut p = if s.reactor { profluens_reactor::pipeline() } else { Pipeline::new() };
    p.set_pool(256 * 1024, 16);
    let (a, b) =
        (GpuFrameChannel::with_handoff(s.handoff), GpuFrameChannel::with_handoff(s.handoff));
    let src = p.add(UnitSrc::new(stream.units()));
    let (dec, dec_stats) = stream.decoder(&a);
    let dec = p.add_boxed(dec);
    let vpp = s.vpp.then(|| {
        let target = Target { max_width: 320, max_height: 240, depth: 8 };
        let v = VaapiPostProc::new_zerocopy(target, Arc::clone(&a))
            .with_fixed_size()
            .with_gpu_output(Arc::clone(&b));
        let st = v.stats();
        (p.add(v), st)
    });
    let enc_in = if s.vpp { b } else { a };
    let enc = VaapiH264Enc::new_zerocopy(enc_in)
        .with_fps(25, 1)
        .with_qp(26)
        .with_gop(30)
        .with_depth(s.depth);
    let enc_stats = enc.stats();
    let enc = p.add(enc);
    let sink = p.add(Collect(tx));
    if s.inline {
        if let Some((vpp, _)) = &vpp {
            p.set_element_sched(*vpp, SchedHint::Passive);
        }
        p.set_element_sched(enc, SchedHint::Passive);
    }
    p.preroll().expect("preroll");
    p.link(src.src(SrcPad(0)), dec.sink(SinkPad(0))).expect("src to decoder");
    match &vpp {
        Some((vpp, _)) => {
            p.link(dec.src(SrcPad(0)), vpp.sink(VaapiPostProc::IN)).expect("decoder to vpp");
            p.link(vpp.src(VaapiPostProc::OUT), enc.sink(SinkPad(0))).expect("vpp to encoder");
        }
        None => {
            p.link(dec.src(SrcPad(0)), enc.sink(SinkPad(0))).expect("decoder to encoder");
        }
    }
    p.link(enc.src(SrcPad(0)), sink.sink(SinkPad(0))).expect("encoder to sink");
    p.set_element_pool(dec, 512 * 1024, 32);
    if let Some((vpp, _)) = &vpp {
        p.set_element_pool(*vpp, 256 * 1024, 16);
    }
    p.set_element_pool(enc, 1 << 20, 8);
    p.run().expect("the run ends");
    let w = chain::warnings(&p);
    assert!(w.is_empty(), "warned {w:?}");
    let vpp_waits = vpp.as_ref().map_or(0, |(_, st)| st.snapshot().waits);
    drop(p);
    let enc = enc_stats.snapshot();
    Out {
        frames: rx.try_iter().collect(),
        dec_waits: dec_stats.snapshot().waits,
        vpp_waits,
        enc_waits: enc.waits,
        enc_polls: enc.polls,
        enc_coded_bufs: enc.coded_bufs,
    }
}

fn supported(test: &str, stream: Stream) -> bool {
    let ok = profluens_vaapi::probe()
        .is_some_and(|c| c.supports(stream.family()) && c.supports_encode("h264/annexb"));
    if !ok {
        eprintln!("skip {test}: no VA-API {} decode and H.264 encode", stream.family());
    }
    ok
}

fn check(test: &str, stream: Stream, vpp: bool) {
    if !supported(test, stream) {
        return;
    }
    let done = Shape { handoff: Handoff::Done, depth: 1, inline: false, vpp, reactor: false };
    let base = encode(stream, done);
    assert_eq!(base.frames.len(), stream.units().len(), "{test} every picture");
    assert_eq!(base.enc_coded_bufs, 1, "{test} one picture in flight, one coded buffer");
    assert!(base.dec_waits > 0, "{test} the decoder waits for each picture it hands on");
    if vpp {
        assert!(base.vpp_waits > 0, "{test} vaapipostproc waits for each picture it hands on");
    }
    for inline in [false, true] {
        for depth in 1..=3 {
            let s = Shape { handoff: Handoff::Queued, depth, inline, vpp, reactor: false };
            let out = encode(stream, s);
            assert_eq!(out.frames, base.frames, "{test} queued, depth {depth}, inline {inline}");
            assert_eq!(
                (out.dec_waits, out.vpp_waits),
                (0, 0),
                "{test} nobody waited, depth {depth}"
            );
            // the ring is read without waiting, only the end drains it waiting for each picture
            assert!(
                out.enc_waits <= depth as u64,
                "{test} the encoder waited {} times",
                out.enc_waits
            );
            let made = out.enc_coded_bufs;
            assert!(
                (1..=depth as u64).contains(&made),
                "{test} {made} coded buffers at depth {depth}"
            );
        }
    }
}

/// With a reactor the encoder is woken by each picture's fence, so it polls for almost none
/// of them. The pictures still code the same.
#[test]
fn a_reactor_wakes_the_encoder_on_each_fence() {
    let test = "fenced";
    if !supported(test, Stream::H264) {
        return;
    }
    let done =
        Shape { handoff: Handoff::Done, depth: 1, inline: false, vpp: false, reactor: false };
    let base = encode(Stream::H264, done);
    for inline in [false, true] {
        let queued =
            Shape { handoff: Handoff::Queued, depth: 2, inline, vpp: false, reactor: false };
        let polled = encode(Stream::H264, queued);
        let fenced = encode(Stream::H264, Shape { reactor: true, ..queued });
        assert_eq!(fenced.frames, base.frames, "{test} inline {inline} codes the same");
        assert!(
            fenced.enc_polls * 4 < polled.enc_polls.max(4),
            "{test} inline {inline} polled {} times against {} on a timer",
            fenced.enc_polls,
            polled.enc_polls
        );
    }
}

#[test]
fn queued_decode_to_encode_codes_what_waiting_codes() {
    check("queued_dec_enc", Stream::H264, false);
}

#[test]
fn queued_decode_through_vaapipostproc_codes_what_waiting_codes() {
    check("queued_dec_vpp_enc", Stream::H264, true);
}

#[test]
fn queued_h265_decode_codes_what_waiting_codes() {
    check("queued_h265", Stream::H265, false);
    check("queued_h265_vpp", Stream::H265, true);
}

#[test]
fn queued_vp9_decode_codes_what_waiting_codes() {
    check("queued_vp9", Stream::Vp9, false);
    check("queued_vp9_vpp", Stream::Vp9, true);
}

#[test]
fn queued_av1_decode_codes_what_waiting_codes() {
    check("queued_av1", Stream::Av1, false);
    check("queued_av1_vpp", Stream::Av1, true);
}

/// The grained picture is not the surface the decode call names, its write has a fence too.
#[test]
fn queued_av1_film_grain_codes_what_waiting_codes() {
    check("queued_av1_grain", Stream::Av1Grain, false);
    check("queued_av1_grain_vpp", Stream::Av1Grain, true);
}

static GPU_TAKEN: [OfferDesc; 1] = [OfferDesc::any("video/gpu")];
static GPU_SINK_PADS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &GPU_TAKEN }];
static GPU_SINK_DESC: ElementDesc = ElementDesc {
    name: "gpucollect",
    sinks: &GPU_SINK_PADS,
    srcs: &[],
    props: &[],
    sched: SchedHint::Active,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: None,
    io: false,
    couplings: &[],
};

/// Takes each frame off the channel and waits for it to be readable, the result sent on.
struct GpuCollect {
    channel: Arc<GpuFrameChannel>,
    frames: Option<FrameRx>,
    out: mpsc::Sender<Seen>,
}

/// Whether a frame could be read as it came and within a second.
struct Seen {
    token: u64,
    at_once: Result<bool, i32>,
    within: Result<bool, i32>,
}

impl Element for GpuCollect {
    fn desc(&self) -> &'static ElementDesc {
        &GPU_SINK_DESC
    }

    fn start(&mut self, _ctx: &mut Ctx) -> Result<(), Error> {
        self.frames = self.channel.take_rx();
        Ok(())
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(b) = inputs.pop() {
            let Some(h) = GpuFrameHeader::from_bytes(b.memory.data()) else { continue };
            if let Some(frame) = self.frames.as_mut().and_then(|f| f.take(h.token)) {
                let at_once = wait_readable(&frame.fds, 0);
                let within = wait_readable(&frame.fds, 1000);
                let _ = self.out.send(Seen { token: h.token, at_once, within });
            }
        }
        Ok(Flow::Ok)
    }

    fn stop(&mut self, _ctx: &mut Ctx) {
        if let Some(f) = self.frames.take() {
            self.channel.put_rx(f);
        }
    }
}

/// A frame handed on as queued is readable once its writer is done, which the dma-buf says.
#[test]
fn a_queued_frame_becomes_readable() {
    for stream in [Stream::H264, Stream::H265, Stream::Vp9, Stream::Av1, Stream::Av1Grain] {
        if !profluens_vaapi::probe().is_some_and(|c| c.supports(stream.family())) {
            eprintln!("skip queued_readable: no VA-API {} decode", stream.family());
            continue;
        }
        let mut p = Pipeline::new();
        p.set_pool(256 * 1024, 16);
        let ch = GpuFrameChannel::queued();
        let src = p.add(UnitSrc::new(stream.units()));
        let dec = p.add_boxed(stream.decoder(&ch).0);
        let (tx, rx) = mpsc::channel();
        let sink = p.add(GpuCollect { channel: Arc::clone(&ch), frames: None, out: tx });
        p.preroll().expect("preroll");
        p.link(src.src(SrcPad(0)), dec.sink(SinkPad(0))).expect("src to decoder");
        p.link(dec.src(SrcPad(0)), sink.sink(SinkPad(0))).expect("decoder to sink");
        p.set_element_pool(dec, 512 * 1024, 32);
        p.run().expect("the run ends");
        let w = chain::warnings(&p);
        assert!(w.is_empty(), "{stream:?} warned {w:?}");
        drop(p);
        let seen: Vec<Seen> = rx.try_iter().collect();
        assert_eq!(seen.len(), stream.units().len(), "{stream:?} every picture");
        let early = seen.iter().filter(|s| s.at_once == Ok(false)).count();
        eprintln!("{stream:?}: {early} of {} frames came before they were written", seen.len());
        for s in seen {
            assert_eq!(s.within, Ok(true), "{stream:?} frame {} readable in a second", s.token);
        }
    }
}
