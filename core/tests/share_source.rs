//! Which sink pads of an element [`Ctx::share_source`] says have an element upstream in common.

use std::sync::{Arc, Mutex};

use profluens_core::batch::Inputs;
use profluens_core::clock::MockClock;
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::format::OfferDesc;
use profluens_core::id::{ElementId, SinkPad, SrcPad};
use profluens_core::pipeline::Pipeline;

const fn desc(
    name: &'static str,
    sinks: &'static [PadDesc],
    srcs: &'static [PadDesc],
) -> ElementDesc {
    ElementDesc {
        name,
        sinks,
        srcs,
        props: &[],
        sched: SchedHint::Active,
        inputs: if sinks.is_empty() { InputPolicy::None } else { InputPolicy::Any },
        latency: LatencyDesc::NONE,
        make_default: None,
        io: false,
        couplings: &[],
    }
}

static BYTES: [OfferDesc; 1] = [OfferDesc::any("bytes")];
static PADS: [PadDesc; 4] = [const { PadDesc { name: "pad", offers: &BYTES } }; 4];
static SOURCE: ElementDesc = desc("source", &[], &PADS);
static THROUGH: ElementDesc = desc("through", PADS.split_at(1).0, PADS.split_at(1).0);
static JOIN: ElementDesc = desc("join", &PADS, &[]);

/// The lowest pad each pad shares a source with, as the last pass saw it.
type Kin = Arc<Mutex<Vec<u32>>>;

struct Node {
    desc: &'static ElementDesc,
    kin: Kin,
}

impl Element for Node {
    fn desc(&self) -> &'static ElementDesc {
        self.desc
    }

    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        if self.desc.sinks.is_empty() {
            for pad in (0..4).map(SrcPad) {
                let buf = ctx.alloc();
                ctx.out(pad).push(buf);
            }
            return Ok(Flow::Ok);
        }
        while let Some(buf) = inputs.pop() {
            if !self.desc.srcs.is_empty() {
                ctx.out(SrcPad(0)).push(buf);
            }
        }
        if self.desc.sinks.len() > 1 {
            for pad in (0..4).map(SinkPad) {
                drop(ctx.take_input_on(pad));
            }
            let lowest = |pad: u32| {
                (0..pad).find(|low| ctx.share_source(SinkPad(*low), SinkPad(pad))).unwrap_or(pad)
            };
            *self.kin.lock().unwrap() = (0..4).map(lowest).collect();
        }
        Ok(Flow::Ok)
    }
}

fn add(pipeline: &mut Pipeline, desc: &'static ElementDesc) -> (ElementId, Kin) {
    let kin = Kin::default();
    (pipeline.add(Node { desc, kin: Arc::clone(&kin) }), kin)
}

fn link(pipeline: &mut Pipeline, src: (ElementId, u32), sink: (ElementId, u32)) {
    pipeline.link(src.0.src(SrcPad(src.1)), sink.0.sink(SinkPad(sink.1))).expect("link");
}

fn passes(run: &mut profluens_core::sched::Stepped) {
    for _ in 0..200 {
        run.service();
        for group in 0..run.groups() {
            if run.ready(group) {
                run.pass(group).expect("pass");
            }
        }
    }
}

#[test]
fn pads_behind_one_element_share_it_whatever_is_between() {
    let mut pipeline = Pipeline::new();
    let [demux, camera] = [(); 2].map(|()| add(&mut pipeline, &SOURCE).0);
    let [decoder, encoder] = [(); 2].map(|()| add(&mut pipeline, &THROUGH).0);
    let (join, kin) = add(&mut pipeline, &JOIN);
    link(&mut pipeline, (camera, 0), (join, 0));
    link(&mut pipeline, (demux, 0), (decoder, 0));
    link(&mut pipeline, (decoder, 0), (encoder, 0));
    link(&mut pipeline, (encoder, 0), (join, 1));
    link(&mut pipeline, (camera, 1), (join, 2));
    link(&mut pipeline, (demux, 1), (join, 3));
    let mut run = pipeline.step(Arc::new(MockClock::new())).expect("step");
    passes(&mut run);
    assert_eq!(*kin.lock().unwrap(), [0, 1, 0, 1]);
}

#[test]
fn pads_of_sources_of_their_own_and_unlinked_ones_share_none() {
    let mut pipeline = Pipeline::new();
    let sources = [(); 3].map(|()| add(&mut pipeline, &SOURCE).0);
    let (join, kin) = add(&mut pipeline, &JOIN);
    for (pad, source) in sources.into_iter().enumerate() {
        link(&mut pipeline, (source, 0), (join, pad as u32));
    }
    let mut run = pipeline.step(Arc::new(MockClock::new())).expect("step");
    passes(&mut run);
    assert_eq!(*kin.lock().unwrap(), [0, 1, 2, 3]);
}

#[test]
fn a_pad_linked_while_running_is_known_to_share_the_source() {
    let mut pipeline = Pipeline::new();
    let [demux, camera] = [(); 2].map(|()| add(&mut pipeline, &SOURCE).0);
    let (join, kin) = add(&mut pipeline, &JOIN);
    link(&mut pipeline, (demux, 0), (join, 0));
    link(&mut pipeline, (camera, 0), (join, 1));
    let mut run = pipeline.step(Arc::new(MockClock::new())).expect("step");
    passes(&mut run);
    assert_eq!(*kin.lock().unwrap(), [0, 1, 2, 3]);
    let (encoder, _) = add(&mut pipeline, &THROUGH);
    link(&mut pipeline, (demux, 1), (encoder, 0));
    link(&mut pipeline, (encoder, 0), (join, 2));
    pipeline.commit().expect("commit");
    passes(&mut run);
    assert_eq!(*kin.lock().unwrap(), [0, 1, 0, 3]);
}
