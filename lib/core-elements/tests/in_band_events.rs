//! In-band events cross each transport element in place among the buffers around them. A
//! muxer's Patch lost on the way leaves its output unplayable.

// Test setup, not an element hot path.
#![allow(clippy::disallowed_methods)]

use std::sync::{Arc, Mutex};

use profluens_core::batch::Inputs;
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::{Event, TagList};
use profluens_core::format::OfferDesc;
use profluens_core::harness::Harness;
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::pipeline::Pipeline;
use profluens_core::time::Timestamp;
use profluens_core_elements::flow::{KeyGate, PassThrough, Queue, Tee};

static OFFERS: [OfferDesc; 1] = [OfferDesc::any("bytes")];
static SRC_PADS: [PadDesc; 1] = [PadDesc { name: "src", offers: &OFFERS }];
static SINK_PADS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &OFFERS }];

static SRC_DESC: ElementDesc = ElementDesc {
    name: "eventsrc",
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

static SINK_DESC: ElementDesc = ElementDesc {
    name: "eventsink",
    sinks: &SINK_PADS,
    srcs: &[],
    props: &[],
    sched: SchedHint::Active,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: None,
    io: false,
    couplings: &[],
};

/// What the sink saw, in order.
#[derive(Debug, Clone, PartialEq)]
enum Seen {
    Buf(u8),
    Patch(u64, Vec<u8>),
    Segment,
    Tags(String),
    Gap(u64),
    Eos,
}

const MID_PATCH: (u64, [u8; 2]) = (4, [0xa0, 0xa1]);
const END_PATCH: (u64, [u8; 4]) = (0, [0xb0, 0xb1, 0xb2, 0xb3]);
const GAP_MS: u64 = 5;

/// Buffers with a Patch, a Segment, Tags and a Gap between them, then at EOS one more buffer and
/// a trailing Patch, as a muxer finishes.
struct EventSrc {
    sent: bool,
}

impl EventSrc {
    const OUT: SrcPad = SrcPad(0);

    fn buf(ctx: &mut Ctx, marker: u8) {
        let mut buf = ctx.alloc();
        buf.memory.as_mut_full()[..4].fill(marker);
        buf.memory.set_len(4);
        ctx.out(Self::OUT).push(buf);
    }

    fn patch(ctx: &mut Ctx, offset: u64, bytes: &[u8]) {
        let mut data = ctx.alloc().memory;
        data.as_mut_full()[..bytes.len()].copy_from_slice(bytes);
        data.set_len(bytes.len());
        ctx.push_event(Self::OUT, Event::Patch { offset, data });
    }
}

impl Element for EventSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC_DESC
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        if self.sent {
            return Ok(Flow::Eos);
        }
        self.sent = true;
        Self::buf(ctx, 0);
        Self::buf(ctx, 1);
        Self::patch(ctx, MID_PATCH.0, &MID_PATCH.1);
        Self::buf(ctx, 2);
        ctx.push_event(Self::OUT, Event::Segment { base: Timestamp::ZERO, rate: 1.0 });
        let mut tags = TagList::new();
        tags.add("TITLE", "t");
        ctx.push_event(Self::OUT, Event::Tags(tags));
        Self::buf(ctx, 3);
        ctx.push_event(Self::OUT, Event::Gap { until: Timestamp::from_millis(GAP_MS) });
        Self::buf(ctx, 4);
        Ok(Flow::Ok)
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if let Event::Eos = event {
            Self::buf(ctx, 5);
            Self::patch(ctx, END_PATCH.0, &END_PATCH.1);
        }
        Ok(())
    }
}

struct EventSink {
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl EventSink {
    const IN: SinkPad = SinkPad(0);

    fn new() -> (Self, Arc<Mutex<Vec<Seen>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        (EventSink { seen: Arc::clone(&seen) }, seen)
    }
}

impl Element for EventSink {
    fn desc(&self) -> &'static ElementDesc {
        &SINK_DESC
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let mut seen = self.seen.lock().expect("seen lock");
        while let Some(buf) = inputs.pop() {
            seen.push(Seen::Buf(buf.memory.data()[0]));
        }
        Ok(Flow::Ok)
    }

    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        let entry = match event {
            Event::Patch { offset, data } => Seen::Patch(*offset, data.data().to_vec()),
            Event::Segment { .. } => Seen::Segment,
            Event::Tags(tags) => Seen::Tags(tags.get("TITLE").unwrap_or("").into()),
            Event::Gap { until } => Seen::Gap(until.0),
            Event::Eos => Seen::Eos,
            _ => return Ok(()),
        };
        self.seen.lock().expect("seen lock").push(entry);
        Ok(())
    }
}

fn expected() -> Vec<Seen> {
    vec![
        Seen::Buf(0),
        Seen::Buf(1),
        Seen::Patch(MID_PATCH.0, MID_PATCH.1.to_vec()),
        Seen::Buf(2),
        Seen::Segment,
        Seen::Tags("t".into()),
        Seen::Buf(3),
        Seen::Gap(Timestamp::from_millis(GAP_MS).0),
        Seen::Buf(4),
        Seen::Buf(5),
        Seen::Patch(END_PATCH.0, END_PATCH.1.to_vec()),
        Seen::Eos,
    ]
}

fn seen(log: &Arc<Mutex<Vec<Seen>>>) -> Vec<Seen> {
    log.lock().expect("seen lock").clone()
}

/// `src ! element ! sink` with a one-in one-out transport.
fn through(element: impl Element + 'static, sink_pad: SinkPad, src_pad: SrcPad) -> Vec<Seen> {
    let (sink, log) = EventSink::new();
    let mut p = Pipeline::new();
    let src = p.add(EventSrc { sent: false });
    let mid = p.add(element);
    let dst = p.add(sink);
    p.link(src.src(EventSrc::OUT), mid.sink(sink_pad)).expect("src links");
    p.link(mid.src(src_pad), dst.sink(EventSink::IN)).expect("sink links");
    p.run().expect("runs to the end");
    seen(&log)
}

#[test]
fn the_rig_sees_each_event_in_place_without_a_transport() {
    let (sink, log) = EventSink::new();
    let mut p = Pipeline::new();
    let src = p.add(EventSrc { sent: false });
    let dst = p.add(sink);
    p.link(src.src(EventSrc::OUT), dst.sink(EventSink::IN)).expect("links");
    p.run().expect("runs to the end");
    assert_eq!(seen(&log), expected());
}

#[test]
fn a_patch_crosses_a_queue_in_place() {
    assert_eq!(through(Queue::new(), Queue::IN, Queue::OUT), expected());
}

#[test]
fn a_patch_crosses_a_passthrough_in_place() {
    assert_eq!(through(PassThrough::new(), PassThrough::IN, PassThrough::OUT), expected());
}

#[test]
fn a_patch_crosses_a_keygate_in_place() {
    let gate = KeyGate::new(&[0, 0, 0, 1, 0x48, 0x01], 0);
    assert_eq!(through(gate, KeyGate::IN, KeyGate::OUT), expected());
}

/// Each branch carries the whole byte stream, so each gets every patch to it.
#[test]
fn a_patch_reaches_every_tee_branch_in_place() {
    let (sink_a, log_a) = EventSink::new();
    let (sink_b, log_b) = EventSink::new();
    let mut p = Pipeline::new();
    let src = p.add(EventSrc { sent: false });
    let tee = p.add(Tee::new(2));
    let a = p.add(sink_a);
    let b = p.add(sink_b);
    p.link(src.src(EventSrc::OUT), tee.sink(Tee::IN)).expect("src links");
    p.link(tee.src(Tee::OUTS[0]), a.sink(EventSink::IN)).expect("branch 0 links");
    p.link(tee.src(Tee::OUTS[1]), b.sink(EventSink::IN)).expect("branch 1 links");
    p.run().expect("runs to the end");
    assert_eq!(seen(&log_a), expected(), "branch 0");
    assert_eq!(seen(&log_b), expected(), "branch 1");
}

#[test]
fn a_format_change_crosses_a_passthrough() {
    let mut h = Harness::new(PassThrough::new());
    h.change_sink_format(PassThrough::IN, "bytes", &[]).expect("format change");
    h.crank().expect("crank");
    assert_eq!(h.format_changes(), 1);
}
