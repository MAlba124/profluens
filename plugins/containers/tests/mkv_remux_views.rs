//! A muxer holds the frames of its open Cluster. As views they keep whole read windows, and a mux
//! that counted only the frames let the demuxer's pool run dry, so nothing went on.

#![cfg(all(feature = "mkv_demux", feature = "mkv_mux"))]
// A test source and sink copy into heap buffers of their own.
#![allow(clippy::disallowed_methods)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use profluens_containers::mkv::ebml::id;
use profluens_containers::mkv::{MatroskaReader, MatroskaWriter, MkvDemux, MkvMux, TrackConfig};
use profluens_core::batch::Inputs;
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::format::OfferDesc;
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::pull::Ask;

static BYTES: [OfferDesc; 1] = [OfferDesc::any("bytes")];
static SRC_PADS: [PadDesc; 1] = [PadDesc { name: "src", offers: &BYTES }];
static SRC: ElementDesc = ElementDesc {
    name: "readsrc",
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

static KEEP_PADS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &BYTES }];
static KEEP: ElementDesc = ElementDesc {
    name: "keep",
    sinks: &KEEP_PADS,
    srcs: &[],
    props: &[],
    sched: SchedHint::Active,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: None,
    io: false,
    couplings: &[],
};

struct ReadSrc {
    data: Arc<Vec<u8>>,
}

impl Element for ReadSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC
    }
    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        ctx.offer_ranges(SrcPad(0));
        Ok(())
    }
    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(Ask { offset, len, tag, mut buf }) = ctx.next_ask(SrcPad(0)) {
            let from = (offset as usize).min(self.data.len());
            let to = (from + len as usize).min(self.data.len());
            buf.memory.as_mut_full()[..to - from].copy_from_slice(&self.data[from..to]);
            buf.memory.set_len(to - from);
            ctx.serve(SrcPad(0), tag, buf);
        }
        Ok(if ctx.asks_over(SrcPad(0)) { Flow::Eos } else { Flow::Ok })
    }
}

struct Keep(Arc<Mutex<Vec<u8>>>);

impl Element for Keep {
    fn desc(&self) -> &'static ElementDesc {
        &KEEP
    }
    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(buf) = inputs.pop() {
            self.0.lock().unwrap().extend_from_slice(buf.memory.data());
        }
        Ok(Flow::Ok)
    }
}

/// Remuxes the first of two VP9 tracks at the pipeline's default pool, 120 frames of `size` bytes
/// beside as many of `beside` that no pad takes.
fn remux(size: usize, beside: usize) {
    let mut tracks = vec![TrackConfig::video(1, "V_VP9", vec![], 640, 360)];
    if beside > 0 {
        tracks.push(TrackConfig::video(2, "V_VP9", vec![], 1920, 1080));
    }
    let mut writer = MatroskaWriter::new(tracks);
    let mut file = Vec::new();
    writer.write_header(&mut file).expect("header");
    for at in 0..120u64 {
        for (track, bytes) in [(1, size), (2, beside)].into_iter().filter(|(_, bytes)| *bytes > 0) {
            let frame = vec![at as u8; bytes];
            writer.write_frame(&mut file, track, at * 40_000_000, &frame, at == 0).expect("frame");
        }
    }
    writer.finalize(&mut file);
    let head =
        file[..file.windows(4).position(|bytes| bytes == id::CLUSTER).expect("a Cluster")].to_vec();
    let out = Arc::new(Mutex::new(Vec::new()));
    let mut pipeline = profluens_reactor::pipeline();
    let src = pipeline.add(ReadSrc { data: Arc::new(file) });
    let demux = pipeline.add(MkvDemux::new(head));
    pipeline.link(src.src(SrcPad(0)), demux.sink(MkvDemux::IN)).expect("src ! demux");
    let pads = pipeline.preroll().expect("preroll").srcs;
    let mux = pipeline.add_boxed(Box::new(MkvMux::multi(1)));
    pipeline.link(pads[0].element.src(pads[0].pad), mux.sink(SinkPad(0))).expect("demux ! mux");
    let sink = pipeline.add(Keep(Arc::clone(&out)));
    pipeline.link(mux.src(SrcPad(0)), sink.sink(SinkPad(0))).expect("mux ! sink");
    pipeline.set_stall_look(Some(Duration::from_millis(300)));
    pipeline.run().unwrap_or_else(|error| panic!("{size} beside {beside}: {error:?}"));
    let mut reader = MatroskaReader::new();
    reader.push(&out.lock().unwrap()).expect("the output parses");
    let frames = std::iter::from_fn(|| reader.next_frame()).count();
    assert_eq!(frames, 120, "{size} beside {beside}");
}

#[test]
fn a_remux_beside_a_large_track_that_is_off_goes_on() {
    for (size, beside) in [(20_000, 200_000), (40_000, 200_000), (100_000, 60_000)] {
        remux(size, beside);
    }
}

#[test]
fn a_remux_of_one_track_goes_on() {
    (0..20).for_each(|_| remux(200_000, 0));
}
