//! The request port of a source's pad under the stepped driver.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use profluens_core::batch::Inputs;
use profluens_core::buffer::Buffer;
use profluens_core::clock::{Clock, MockClock};
use profluens_core::ctx::{Ctx, SeekTarget};
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::format::OfferDesc;
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::log::DebugSpec;
use profluens_core::pipeline::Pipeline;
use profluens_core::pull::{Ask, Fed, Feed, RangeError};
use profluens_core::sched::Outcome;
use profluens_core::time::Timestamp;

static BYTES: [OfferDesc; 1] = [OfferDesc::any("bytes")];
static ONE_IN: [PadDesc; 1] = [PadDesc { name: "sink", offers: &BYTES }];
static ONE_OUT: [PadDesc; 1] = [PadDesc { name: "src", offers: &BYTES }];

const fn desc(
    name: &'static str,
    sinks: &'static [PadDesc],
    srcs: &'static [PadDesc],
    sched: SchedHint,
) -> ElementDesc {
    ElementDesc {
        name,
        sinks,
        srcs,
        props: &[],
        sched,
        inputs: if sinks.is_empty() { InputPolicy::None } else { InputPolicy::Any },
        latency: LatencyDesc::NONE,
        make_default: None,
        io: false,
        couplings: &[],
    }
}

static SRC: ElementDesc = desc("rangesrc", &[], &ONE_OUT, SchedHint::Active);
static PULLER: ElementDesc = desc("puller", &ONE_IN, &[], SchedHint::Passive);
static A_PULLER: ElementDesc = desc("apuller", &ONE_IN, &[], SchedHint::Active);

const IN: SinkPad = SinkPad(0);
const OUT: SrcPad = SrcPad(0);

// SplitMix64.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

fn ramp(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 31 % 251) as u8).collect()
}

/// A source that serves ranges out of an array in a seeded order. Unpulled, it pushes the array.
struct RangeSrc {
    data: Arc<Vec<u8>>,
    offer: bool,
    withdraw: bool,
    held: Vec<(Ask, u64)>,
    rng: Rng,
    pos: usize,
    served: Arc<Mutex<u64>>,
}

impl Element for RangeSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        if self.offer {
            ctx.offer_ranges(OUT);
        }
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        if self.withdraw && ctx.pulled(OUT) {
            ctx.withdraw_ranges(OUT);
            self.withdraw = false;
            return Ok(Flow::Ok);
        }
        if !ctx.pulled(OUT) {
            while self.pos < self.data.len() {
                let Some(mut buf) = ctx.try_alloc() else {
                    return Ok(Flow::Ok);
                };
                let n = 1000.min(self.data.len() - self.pos);
                buf.memory.as_mut_full()[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                buf.memory.set_len(n);
                ctx.out(OUT).push(buf);
                self.pos += n;
            }
            return Ok(Flow::Eos);
        }
        while let Some(ask) = ctx.next_ask(OUT) {
            let wait = self.rng.below(3);
            self.held.push((ask, wait));
        }
        let mut i = 0;
        while i < self.held.len() {
            if self.held[i].1 > 0 {
                self.held[i].1 -= 1;
                i += 1;
                continue;
            }
            let pick = i + self.rng.below((self.held.len() - i) as u64) as usize;
            let (mut ask, _) = self.held.swap_remove(pick);
            let from = (ask.offset as usize).min(self.data.len());
            let n = (ask.len as usize).min(self.data.len() - from);
            ask.buf.memory.as_mut_full()[..n].copy_from_slice(&self.data[from..from + n]);
            ask.buf.memory.set_len(n);
            ctx.serve(OUT, ask.tag, ask.buf);
            *self.served.lock().unwrap() += 1;
        }
        if !self.held.is_empty() {
            ctx.wake_within(Duration::ZERO);
            return Ok(Flow::Ok);
        }
        Ok(if ctx.asks_over(OUT) { Flow::Eos } else { Flow::Ok })
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if matches!(event, Event::FlushStart) {
            self.held.clear();
            self.pos = ctx.seek_target().map_or(0, |t| t.to_byte as usize);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Got {
    Reset(u64),
    Range { offset: u64, want: u32, bytes: Vec<u8> },
    Pushed(Vec<u8>),
    Refused(RangeError),
}

/// A consumer that asks `chunk` bytes at a time to `end`, taking at most `take` ranges a pass.
struct Puller {
    desc: &'static ElementDesc,
    want: bool,
    chunk: u32,
    end: u64,
    take: usize,
    next: u64,
    epoch: u64,
    seq: u64,
    asked: HashMap<u64, (u64, u32)>,
    over: bool,
    got: Arc<Mutex<Vec<Got>>>,
    extra: bool,
}

impl Element for Puller {
    fn desc(&self) -> &'static ElementDesc {
        self.desc
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        if self.want {
            ctx.want_ranges(IN);
        }
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        if let Some(from) = ctx.pull_reset(IN) {
            (self.next, self.over) = (from.to_byte, false);
            self.epoch += 1;
            self.asked.clear();
            self.got.lock().unwrap().push(Got::Reset(from.to_byte));
        }
        if !ctx.pulls(IN) {
            while let Some(buf) = inputs.pop() {
                self.got.lock().unwrap().push(Got::Pushed(buf.memory.data().to_vec()));
            }
            return Ok(Flow::Ok);
        }
        let mut taken = 0;
        while taken < self.take {
            let Some((tag, buf)) = ctx.next_served(IN, &mut inputs) else {
                break;
            };
            taken += 1;
            assert_eq!(
                tag >> 32,
                self.epoch,
                "a range asked before the reset is never served after it"
            );
            let (offset, want) = self.asked.remove(&tag).expect("a served tag was asked");
            self.got.lock().unwrap().push(Got::Range {
                offset,
                want,
                bytes: buf.memory.data().to_vec(),
            });
        }
        while self.next < self.end && ctx.asks_left(IN) > 0 {
            let Ok(Some(buf)) = ctx.try_alloc_sized(self.chunk as usize) else {
                break;
            };
            let tag = (self.epoch << 32) | self.seq;
            self.seq += 1;
            self.asked.insert(tag, (self.next, self.chunk));
            ctx.ask(IN, Ask { offset: self.next, len: self.chunk, tag, buf })
                .expect("credits left");
            self.next += self.chunk as u64;
        }
        if self.extra && ctx.asks_left(IN) == 0 {
            self.extra = false;
            let buf = ctx.alloc_exact(8).expect("exact");
            let refused = ctx.ask(IN, Ask { offset: 0, len: 8, tag: u64::MAX, buf }).unwrap_err();
            self.got.lock().unwrap().push(Got::Refused(refused));
        }
        if self.next >= self.end && !self.over {
            self.over = true;
            ctx.end_asks(IN);
        }
        Ok(Flow::Ok)
    }
}

struct Run {
    got: Vec<Got>,
    served: u64,
}

struct Setup {
    len: usize,
    offer: bool,
    want: bool,
    withdraw: bool,
    active_consumer: bool,
    chunk: u32,
    end: u64,
    take: usize,
    seek_after: Option<(usize, u64)>,
    extra: bool,
}

const BASE: Setup = Setup {
    len: 10_000,
    offer: true,
    want: true,
    withdraw: false,
    active_consumer: false,
    chunk: 700,
    end: 10_300,
    take: usize::MAX,
    seek_after: None,
    extra: false,
};

fn run(setup: Setup, seed: u64) -> Run {
    let data = Arc::new(ramp(setup.len));
    let clock = MockClock::new();
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let mut p = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
    p.set_pool(4096, 16);
    let served = Arc::new(Mutex::new(0));
    let src = p.add(RangeSrc {
        data: Arc::clone(&data),
        offer: setup.offer,
        withdraw: setup.withdraw,
        held: Vec::new(),
        rng: Rng(seed),
        pos: 0,
        served: Arc::clone(&served),
    });
    let got = Arc::new(Mutex::new(Vec::new()));
    let consumer = p.add(Puller {
        desc: if setup.active_consumer { &A_PULLER } else { &PULLER },
        want: setup.want,
        chunk: setup.chunk,
        end: setup.end,
        take: setup.take,
        next: 0,
        epoch: 0,
        seq: 0,
        asked: HashMap::new(),
        over: false,
        got: Arc::clone(&got),
        extra: setup.extra,
    });
    p.set_element_credits(consumer, 4);
    p.link(src.src(OUT), consumer.sink(IN)).expect("link");
    let control = p.control();
    let mut rng = Rng(seed ^ 0x5eed);
    let mut sought = false;
    let mut run = p.step(Arc::clone(&shared)).expect("step");
    for _ in 0..100_000 {
        if let (Some((after, to)), false) = (setup.seek_after, sought) {
            let ranges =
                got.lock().unwrap().iter().filter(|g| matches!(g, Got::Range { .. })).count();
            if ranges >= after {
                let _ = control.seek_bytes(
                    Timestamp::ZERO,
                    &[(profluens_core::command::ALL, to, Timestamp::ZERO)],
                );
                sought = true;
            }
        }
        let ready: Vec<usize> = (0..run.groups()).filter(|g| run.ready(*g)).collect();
        if ready.is_empty() {
            match run.next_deadline() {
                Some(at) if at > clock.now() => clock.advance(Timestamp(at.0 - clock.now().0)),
                Some(_) => {}
                None => break,
            }
            continue;
        }
        let g = ready[rng.below(ready.len() as u64) as usize];
        if let Outcome::Exit = run.pass(g).expect("pass") {
            continue;
        }
    }
    let stalled = (0..run.groups()).any(|g| !matches!(run.outcome(g), Some(Outcome::Exit)));
    assert!(!stalled, "the run ended, seed {seed}");
    run.finish().expect("finish");
    let got = got.lock().unwrap().clone();
    let served = *served.lock().unwrap();
    Run { got, served }
}

fn ranges_after_reset(got: &[Got]) -> (u64, Vec<(u64, u32, Vec<u8>)>) {
    let at = got.iter().rposition(|g| matches!(g, Got::Reset(_))).expect("a reset");
    let Got::Reset(from) = got[at] else { unreachable!() };
    let mut ranges: Vec<_> = got[at + 1..]
        .iter()
        .filter_map(|g| match g {
            Got::Range { offset, want, bytes } => Some((*offset, *want, bytes.clone())),
            _ => None,
        })
        .collect();
    ranges.sort_by_key(|r| r.0);
    (from, ranges)
}

fn assert_whole(data: &[u8], from: u64, ranges: &[(u64, u32, Vec<u8>)], chunk: u32, end: u64) {
    let mut at = from;
    for (offset, want, bytes) in ranges {
        assert_eq!(*offset, at, "every range is served once, in its place");
        assert_eq!(*want, chunk);
        let lo = (*offset as usize).min(data.len());
        let hi = (*offset as usize + *want as usize).min(data.len());
        assert_eq!(&bytes[..], &data[lo..hi], "the bytes of the range at {offset}");
        at += *want as u64;
    }
    assert!(at >= end, "the ranges reach the end asked for");
}

#[test]
fn ranges_served_out_of_order_pair_with_their_tags() {
    for seed in 0..64 {
        let r = run(BASE, seed);
        let (from, ranges) = ranges_after_reset(&r.got);
        assert_eq!(from, 0);
        assert_whole(&ramp(BASE.len), from, &ranges, BASE.chunk, BASE.end);
        assert!(
            !r.got.iter().any(|g| matches!(g, Got::Pushed(_))),
            "nothing pushed on a pulled pad"
        );
    }
}

#[test]
fn a_range_past_the_end_of_the_file_comes_back_short() {
    let r = run(BASE, 7);
    let (_, ranges) = ranges_after_reset(&r.got);
    let short: Vec<_> =
        ranges.iter().filter(|(_, want, bytes)| bytes.len() < *want as usize).collect();
    // 10 000 bytes in ranges of 700 reach 10 300, so the fifteenth range holds 200 bytes.
    assert_eq!(short.len(), 1);
    assert_eq!((short[0].0, short[0].2.len()), (9_800, 200));
}

#[test]
fn a_seek_drops_what_was_asked_and_served_before_it() {
    for seed in 0..64 {
        let setup = Setup { take: 1, seek_after: Some((3, 4_200)), ..BASE };
        let r = run(setup, seed);
        let resets: Vec<u64> = r
            .got
            .iter()
            .filter_map(|g| if let Got::Reset(at) = g { Some(*at) } else { None })
            .collect();
        assert_eq!(resets, [0, 4_200], "seed {seed}");
        let (from, ranges) = ranges_after_reset(&r.got);
        assert_whole(&ramp(BASE.len), from, &ranges, BASE.chunk, BASE.end);
    }
}

#[test]
fn the_consumer_has_its_credits_of_ranges_out_and_no_more() {
    let r = run(Setup { extra: true, ..BASE }, 3);
    assert!(r.got.contains(&Got::Refused(RangeError::Full)));
}

#[test]
fn a_consumer_behind_a_source_that_only_pushes_takes_the_push() {
    for setup in [Setup { offer: false, ..BASE }, Setup { active_consumer: true, ..BASE }] {
        let r = run(setup, 1);
        let pushed: Vec<u8> = r
            .got
            .iter()
            .flat_map(|g| if let Got::Pushed(b) = g { b.clone() } else { Vec::new() })
            .collect();
        assert_eq!(pushed, ramp(BASE.len));
        assert!(!r.got.iter().any(|g| matches!(g, Got::Reset(_) | Got::Range { .. })));
        assert_eq!(r.served, 0);
    }
}

#[test]
fn a_source_whose_consumer_wants_no_ranges_pushes() {
    let r = run(Setup { want: false, ..BASE }, 2);
    let pushed: usize =
        r.got.iter().map(|g| if let Got::Pushed(b) = g { b.len() } else { 0 }).sum();
    assert_eq!(pushed, BASE.len);
}

#[test]
fn a_withdrawn_offer_turns_the_consumer_to_the_push() {
    let r = run(Setup { withdraw: true, ..BASE }, 4);
    assert_eq!(r.got.first(), Some(&Got::Reset(0)));
    assert!(!r.got.iter().any(|g| matches!(g, Got::Range { .. })));
    let pushed: Vec<u8> = r
        .got
        .iter()
        .flat_map(|g| if let Got::Pushed(b) = g { b.clone() } else { Vec::new() })
        .collect();
    assert_eq!(pushed, ramp(BASE.len));
    assert_eq!(r.served, 0);
}

#[test]
fn a_consumer_that_ends_its_asks_with_none_out_ends_the_run() {
    for seed in 0..16 {
        let r = run(Setup { end: 0, ..BASE }, seed);
        assert_eq!((r.got.as_slice(), r.served), ([Got::Reset(0)].as_slice(), 0), "seed {seed}");
        let r = run(Setup { take: 1, seek_after: Some((2, 20_000)), ..BASE }, seed);
        assert_eq!(r.got.last(), Some(&Got::Reset(20_000)), "seed {seed}");
    }
}

#[test]
fn a_seek_target_names_where_the_pull_restarts() {
    let target = SeekTarget { to_byte: 4_200, at: Timestamp::ZERO };
    let r = run(Setup { take: 1, seek_after: Some((1, target.to_byte)), ..BASE }, 11);
    assert_eq!(
        r.got.iter().rev().find_map(|g| if let Got::Reset(at) = g { Some(*at) } else { None }),
        Some(4_200)
    );
}

type Parsed = Arc<Mutex<Vec<(u64, Vec<u8>)>>>;

/// A consumer that parses what a [`Feed`] hands back and asks the last `aside` bytes beside it
/// once.
struct FeedPuller {
    feed: Feed,
    aside: Option<(u64, u32)>,
    windows: Parsed,
    asides: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl Element for FeedPuller {
    fn desc(&self) -> &'static ElementDesc {
        &PULLER
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        ctx.want_ranges(IN);
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        if let Some(from) = ctx.pull_reset(IN) {
            self.feed.restart(from.to_byte);
            self.windows.lock().unwrap().push((u64::MAX, Vec::new()));
        }
        while let Some(fed) = self.feed.take(ctx, IN, &mut inputs) {
            match fed {
                Fed::Window { at, buf } => {
                    self.windows.lock().unwrap().push((at, buf.memory.data().to_vec()))
                }
                Fed::Aside { tag, buf } => {
                    assert_eq!(tag, 7);
                    self.asides.lock().unwrap().push(buf.memory.data().to_vec());
                }
            }
        }
        if let Some((offset, len)) = self.aside
            && self.feed.aside(ctx, IN, offset, len, 7)
        {
            self.aside = None;
        }
        self.feed.ask(ctx, IN);
        Ok(Flow::Ok)
    }
}

fn run_feed(
    seed: u64,
    window: u32,
    seek_after: Option<(usize, u64)>,
) -> (u64, Vec<u8>, Vec<Vec<u8>>) {
    let data = Arc::new(ramp(BASE.len));
    let clock = MockClock::new();
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let mut p = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
    p.set_pool(4096, 16);
    let served = Arc::new(Mutex::new(0));
    let src = p.add(RangeSrc {
        data: Arc::clone(&data),
        offer: true,
        withdraw: false,
        held: Vec::new(),
        rng: Rng(seed),
        pos: 0,
        served,
    });
    let windows = Arc::new(Mutex::new(Vec::new()));
    let asides = Arc::new(Mutex::new(Vec::new()));
    let consumer = p.add(FeedPuller {
        feed: Feed::new(window, 3),
        aside: Some((BASE.len as u64 - 100, 100)),
        windows: Arc::clone(&windows),
        asides: Arc::clone(&asides),
    });
    p.set_element_credits(consumer, 4);
    p.link(src.src(OUT), consumer.sink(IN)).expect("link");
    let control = p.control();
    let mut rng = Rng(seed ^ 0xfeed);
    let mut sought = false;
    let mut run = p.step(Arc::clone(&shared)).expect("step");
    for _ in 0..100_000 {
        if let (Some((after, to)), false) = (seek_after, sought)
            && windows.lock().unwrap().len() > after
        {
            let _ = control.seek_bytes(
                Timestamp::ZERO,
                &[(profluens_core::command::ALL, to, Timestamp::ZERO)],
            );
            sought = true;
        }
        let ready: Vec<usize> = (0..run.groups()).filter(|g| run.ready(*g)).collect();
        if ready.is_empty() {
            match run.next_deadline() {
                Some(at) if at > clock.now() => clock.advance(Timestamp(at.0 - clock.now().0)),
                Some(_) => {}
                None => break,
            }
            continue;
        }
        let g = ready[rng.below(ready.len() as u64) as usize];
        let _ = run.pass(g).expect("pass");
    }
    let stalled = (0..run.groups()).any(|g| !matches!(run.outcome(g), Some(Outcome::Exit)));
    assert!(!stalled, "the run ended, seed {seed}");
    run.finish().expect("finish");
    let windows = windows.lock().unwrap().clone();
    let last = windows.iter().rposition(|(at, _)| *at == u64::MAX).expect("a reset");
    let after = &windows[last + 1..];
    let from = after.first().map_or(0, |(at, _)| *at);
    let mut at = from;
    let mut bytes = Vec::new();
    for (offset, b) in after {
        assert_eq!(*offset, at, "windows come back in file order, seed {seed}");
        at += b.len() as u64;
        bytes.extend_from_slice(b);
    }
    let asides = asides.lock().unwrap().clone();
    (from, bytes, asides)
}

#[test]
fn a_feed_hands_back_the_file_in_order_however_it_is_served() {
    let data = ramp(BASE.len);
    for seed in 0..64 {
        for window in [700, 1000] {
            let (from, bytes, asides) = run_feed(seed, window, None);
            assert_eq!(from, 0);
            assert_eq!(bytes, data, "seed {seed}, window {window}");
            assert_eq!(asides, [data[BASE.len - 100..].to_vec()], "the range asked aside");
        }
    }
}

#[test]
fn a_feed_starts_over_where_a_seek_restarts_the_pull() {
    let data = ramp(BASE.len);
    for seed in 0..64 {
        let (from, bytes, _) = run_feed(seed, 700, Some((2, 4_200)));
        assert_eq!(from, 4_200, "seed {seed}");
        assert_eq!(bytes, data[4_200..], "seed {seed}");
    }
}

/// A broken index may name any byte. Nothing lies there, so the run ends as it does for a seek
/// past the end of the file.
#[test]
fn a_feed_sought_to_any_byte_past_the_file_ends() {
    for to in [1 << 40, (1 << 56) - 1, 1 << 56, 3 << 56, 1 << 63, u64::MAX] {
        let (_, bytes, _) = run_feed(1, 700, Some((2, to)));
        assert!(bytes.is_empty(), "nothing at byte {to}");
    }
}

/// A source that keeps back the first range it holds while any other is held or newly asked, a
/// read stuck behind a slow disk while the ones after it land.
struct LaggingSrc {
    data: Arc<Vec<u8>>,
    held: Vec<Ask>,
}

impl Element for LaggingSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        ctx.offer_ranges(OUT);
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        let mut fresh = 0;
        while let Some(ask) = ctx.next_ask(OUT) {
            self.held.push(ask);
            fresh += 1;
        }
        self.held.sort_by_key(|ask| ask.offset);
        let keep = usize::from(self.held.len() > 1 || fresh > 0).min(self.held.len());
        for mut ask in self.held.drain(keep..).collect::<Vec<_>>() {
            let from = (ask.offset as usize).min(self.data.len());
            let count = (ask.len as usize).min(self.data.len() - from);
            ask.buf.memory.as_mut_full()[..count].copy_from_slice(&self.data[from..from + count]);
            ask.buf.memory.set_len(count);
            ctx.serve(OUT, ask.tag, ask.buf);
        }
        if !self.held.is_empty() {
            ctx.wake_within(Duration::ZERO);
            return Ok(Flow::Ok);
        }
        Ok(if ctx.asks_over(OUT) { Flow::Eos } else { Flow::Ok })
    }
}

/// A [`Feed`] consumer that keeps the most buffers its pool had out after a pass.
struct PeakPuller {
    feed: Feed,
    bytes: Arc<Mutex<Vec<u8>>>,
    peak: Arc<Mutex<u64>>,
}

impl Element for PeakPuller {
    fn desc(&self) -> &'static ElementDesc {
        &PULLER
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        ctx.want_ranges(IN);
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        if let Some(from) = ctx.pull_reset(IN) {
            self.feed.restart(from.to_byte);
        }
        while let Some(fed) = self.feed.take(ctx, IN, &mut inputs) {
            if let Fed::Window { buf, .. } = fed {
                self.bytes.lock().unwrap().extend_from_slice(buf.memory.data());
            }
        }
        self.feed.ask(ctx, IN);
        let out = ctx.pool_stats().outstanding;
        let mut peak = self.peak.lock().unwrap();
        *peak = (*peak).max(out);
        Ok(Flow::Ok)
    }
}

#[test]
fn a_feed_waiting_on_its_first_window_holds_no_more_windows_than_its_depth() {
    const DEPTH: u32 = 3;
    let data = Arc::new(ramp(BASE.len));
    let clock = MockClock::new();
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let mut pipeline = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
    pipeline.set_pool(4096, 16);
    let src = pipeline.add(LaggingSrc { data: Arc::clone(&data), held: Vec::new() });
    let (bytes, peak) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(0)));
    let mut feed = Feed::new(700, DEPTH);
    feed.set_end(Some(BASE.len as u64));
    let consumer =
        pipeline.add(PeakPuller { feed, bytes: Arc::clone(&bytes), peak: Arc::clone(&peak) });
    pipeline.set_element_credits(consumer, 4);
    pipeline.link(src.src(OUT), consumer.sink(IN)).expect("link");
    let mut run = pipeline.step(Arc::clone(&shared)).expect("step");
    for _ in 0..100_000 {
        let Some(group) = (0..run.groups()).find(|group| run.ready(*group)) else {
            match run.next_deadline() {
                Some(at) if at > clock.now() => clock.advance(Timestamp(at.0 - clock.now().0)),
                Some(_) => {}
                None => break,
            }
            continue;
        };
        run.pass(group).expect("pass");
    }
    let stalled = (0..run.groups()).any(|group| !matches!(run.outcome(group), Some(Outcome::Exit)));
    assert!(!stalled, "the run ended");
    run.finish().expect("finish");
    assert_eq!(*bytes.lock().unwrap(), *data, "the file in order");
    // Windows served past the late first one wait in the feed, a pool's worth of them otherwise,
    // and the parser behind it has no slot left to put out what it cuts.
    let peak = *peak.lock().unwrap();
    assert!(peak <= u64::from(DEPTH), "{peak} buffers out for a depth of {DEPTH}");
}

// The matrix below drives a Feed against a scripted source. The contract it holds Feed to, from
// its doc comments: windows come back in file order, each once. A window served shorter than
// asked marks the end of the file there, so it is the last handed and nothing past it is. A
// restart starts the windows over at its byte. Asking stops at `depth` windows out or held early,
// and short of the pool's last slot.

const SLOT: u32 = 1024;
const FILE_LEN: usize = 10 * SLOT as usize + 300;
const FRAME: usize = 384;
const CUTS_PER_PASS: u32 = 2;
const SEEK_TO: u64 = 3 * SLOT as u64 + 100;
const MAX_PASSES: u32 = 20_000;

static CUTTER: ElementDesc = desc("cutter", &ONE_IN, &ONE_OUT, SchedHint::Passive);
static TAKER: ElementDesc = desc("taker", &ONE_IN, &[], SchedHint::Passive);

/// How the scripted source serves the ranges it holds.
#[derive(Clone, Copy, Debug)]
enum Order {
    Ascending,
    /// Held while fresh asks come, then served last first.
    Reversed,
    /// The lowest held back while any other is held or newly asked.
    FirstLast,
    /// Odd windows held a pass longer than even ones.
    EveryOther,
    Seeded(u64),
}

const ORDERS: [Order; 7] = [
    Order::Ascending,
    Order::Reversed,
    Order::FirstLast,
    Order::EveryOther,
    Order::Seeded(1),
    Order::Seeded(2),
    Order::Seeded(3),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Restart {
    Never,
    /// A seek once two windows were handed, with windows out.
    WhileOut,
    /// A seek once two windows wait early behind a late one.
    WhileEarly,
    /// The consumer goes back by itself with windows out, once this byte was handed.
    Itself(u64),
}

#[derive(Clone, Copy, Debug)]
struct Case {
    slots: u32,
    depth: u32,
    order: Order,
    /// The range asked at this offset comes back this many bytes long.
    short: Option<(u64, u32)>,
    /// The feed is told the file's length, else it learns it from the short window at the end.
    told_end: bool,
    restart: Restart,
    parse: bool,
}

/// Counts both ends of a run keep, read by the driver.
#[derive(Default)]
struct Tally {
    served: AtomicU64,
    handed: AtomicU64,
    early: AtomicU64,
    pos: AtomicU64,
    made: AtomicU64,
    received: AtomicU64,
    worst: AtomicU64,
    left: AtomicU64,
    misplaced: AtomicU64,
    ended: AtomicU64,
    /// Windows served past a short one when it was handed.
    beyond: AtomicU64,
    bytes: Mutex<Vec<u8>>,
}

fn count(cell: &AtomicU64) -> u64 {
    cell.load(Ordering::Relaxed)
}

fn bump(cell: &AtomicU64) {
    cell.fetch_add(1, Ordering::Relaxed);
}

fn lcg(state: &mut u64) -> u64 {
    *state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
    *state >> 33
}

struct Held {
    ask: Ask,
    age: u64,
    wait: u64,
}

/// A source that serves ranges out of an array in a scripted order.
struct ScriptSrc {
    data: Arc<Vec<u8>>,
    order: Order,
    short: Option<(u64, u32)>,
    held: Vec<Held>,
    state: u64,
    tally: Arc<Tally>,
}

impl ScriptSrc {
    /// Indices of `held`, sorted by offset, to serve this pass in the order served.
    fn pick(&mut self, fresh: usize) -> Vec<usize> {
        let all = 0..self.held.len();
        match self.order {
            Order::Ascending => all.collect(),
            Order::Reversed if fresh > 0 => Vec::new(),
            Order::Reversed => all.rev().collect(),
            Order::FirstLast if self.held.len() > 1 || fresh > 0 => (1..self.held.len()).collect(),
            Order::FirstLast => all.collect(),
            Order::EveryOther => all
                .filter(|index| {
                    let held = &self.held[*index];
                    (held.ask.offset / u64::from(SLOT)).is_multiple_of(2) || held.age > 0
                })
                .collect(),
            Order::Seeded(_) => {
                let mut ready: Vec<usize> =
                    all.filter(|index| self.held[*index].age >= self.held[*index].wait).collect();
                for slot in (1..ready.len()).rev() {
                    let other = (lcg(&mut self.state) % (slot as u64 + 1)) as usize;
                    ready.swap(slot, other);
                }
                ready
            }
        }
    }

    fn fill(&self, ask: &mut Ask) {
        let from = (ask.offset as usize).min(self.data.len());
        let mut len = (ask.len as usize).min(self.data.len() - from);
        if let Some((at, got)) = self.short
            && at == ask.offset
        {
            len = len.min(got as usize);
        }
        ask.buf.memory.as_mut_full()[..len].copy_from_slice(&self.data[from..from + len]);
        ask.buf.memory.set_len(len);
    }
}

impl Element for ScriptSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        ctx.offer_ranges(OUT);
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        let mut fresh = 0;
        while let Some(ask) = ctx.next_ask(OUT) {
            let wait = match self.order {
                Order::Seeded(_) => lcg(&mut self.state) % 3,
                _ => 0,
            };
            self.held.push(Held { ask, age: 0, wait });
            fresh += 1;
        }
        self.held.sort_by_key(|held| held.ask.offset);
        let picked = self.pick(fresh);
        let mut taken: Vec<Option<Held>> = self.held.drain(..).map(Some).collect();
        for index in picked {
            let Some(mut held) = taken[index].take() else { continue };
            self.fill(&mut held.ask);
            ctx.serve(OUT, held.ask.tag, held.ask.buf);
            bump(&self.tally.served);
        }
        self.held
            .extend(taken.into_iter().flatten().map(|held| Held { age: held.age + 1, ..held }));
        if !self.held.is_empty() {
            ctx.wake_within(Duration::ZERO);
            return Ok(Flow::Ok);
        }
        Ok(if ctx.asks_over(OUT) { Flow::Eos } else { Flow::Ok })
    }

    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if matches!(event, Event::FlushStart) {
            self.held.clear();
            self.tally.served.store(0, Ordering::Relaxed);
        }
        Ok(())
    }
}

/// A [`Feed`] consumer. Plain, it copies each window out and drops it. Parsing, it holds a
/// window and cuts it into frames from its own pool, a few a pass, as a demuxer does.
struct Cutter {
    feed: Feed,
    parse: bool,
    hand: Option<(Buffer, usize)>,
    next: u64,
    /// Where it goes back by itself a pass later, the end held until then.
    back: Option<u64>,
    rested: bool,
    tally: Arc<Tally>,
}

enum Cut {
    Done,
    Yield,
}

impl Cutter {
    fn cut(&mut self, ctx: &mut Ctx, cuts: &mut u32) -> Cut {
        let Some((window, at)) = self.hand.as_mut() else { return Cut::Done };
        let data = window.memory.data();
        if !self.parse {
            self.tally.bytes.lock().unwrap().extend_from_slice(&data[*at..]);
            self.hand = None;
            return Cut::Done;
        }
        while *at < data.len() {
            if *cuts == CUTS_PER_PASS {
                return Cut::Yield;
            }
            let Some(mut frame) = ctx.try_alloc() else {
                ctx.await_recycle();
                return Cut::Yield;
            };
            let len = FRAME.min(data.len() - *at);
            frame.memory.as_mut_full()[..len].copy_from_slice(&data[*at..*at + len]);
            frame.memory.set_len(len);
            ctx.out(OUT).push(frame);
            bump(&self.tally.made);
            (*at, *cuts) = (*at + len, *cuts + 1);
        }
        self.hand = None;
        Cut::Done
    }

    fn note_pool(&self, ctx: &Ctx, drained: bool) {
        let out = ctx.pool_stats().outstanding;
        let frames = count(&self.tally.made) - count(&self.tally.received);
        let windows = out - u64::from(self.hand.is_some()) - frames;
        self.tally.worst.fetch_max(windows, Ordering::Relaxed);
        self.tally.pos.store(self.feed.pos(), Ordering::Relaxed);
        if drained {
            let early = count(&self.tally.served) - count(&self.tally.handed);
            self.tally.early.store(early, Ordering::Relaxed);
        }
    }
}

impl Element for Cutter {
    fn desc(&self) -> &'static ElementDesc {
        &CUTTER
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        ctx.want_ranges(IN);
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        if let Some(from) = ctx.pull_reset(IN) {
            self.feed.restart(from.to_byte);
            (self.hand, self.next) = (None, from.to_byte);
            self.tally.handed.store(0, Ordering::Relaxed);
        }
        let mut cuts = 0;
        let mut drained = false;
        loop {
            if let Cut::Yield = self.cut(ctx, &mut cuts) {
                ctx.hold_end();
                break;
            }
            if self.back.is_some_and(|at| self.next >= at) {
                if !std::mem::replace(&mut self.rested, true) {
                    ctx.wake_within(Duration::ZERO);
                    return Ok(Flow::Ok);
                }
                (self.back, self.next) = (None, SEEK_TO);
                self.feed.restart(SEEK_TO);
                self.feed.hold_end(false);
                self.tally.bytes.lock().unwrap().clear();
            }
            match self.feed.take(ctx, IN, &mut inputs) {
                Some(Fed::Window { at, buf }) => {
                    bump(&self.tally.handed);
                    if at != self.next {
                        bump(&self.tally.misplaced);
                    }
                    if buf.memory.len() < SLOT as usize {
                        let beyond = count(&self.tally.served) - count(&self.tally.handed);
                        self.tally.beyond.fetch_max(beyond, Ordering::Relaxed);
                    }
                    self.next = at + buf.memory.len() as u64;
                    self.hand = Some((buf, 0));
                }
                Some(Fed::Aside { .. }) => bump(&self.tally.misplaced),
                None => {
                    drained = true;
                    break;
                }
            }
        }
        self.feed.ask(ctx, IN);
        self.note_pool(ctx, drained);
        Ok(Flow::Ok)
    }

    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if matches!(event, Event::FlushStart) {
            // frames in the link are dropped with the flush
            self.hand = None;
            self.tally.made.store(count(&self.tally.received), Ordering::Relaxed);
            self.tally.bytes.lock().unwrap().clear();
        }
        Ok(())
    }

    fn stop(&mut self, ctx: &mut Ctx) {
        self.tally.left.store(ctx.pool_stats().outstanding, Ordering::Relaxed);
        self.tally.ended.store(u64::from(self.feed.ended()), Ordering::Relaxed);
    }
}

/// Takes the frames a [`Cutter`] puts out and drops them.
struct Taker {
    tally: Arc<Tally>,
}

impl Element for Taker {
    fn desc(&self) -> &'static ElementDesc {
        &TAKER
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(frame) = inputs.pop() {
            self.tally.bytes.lock().unwrap().extend_from_slice(frame.memory.data());
            bump(&self.tally.received);
        }
        Ok(Flow::Ok)
    }
}

struct Ran {
    passes: u32,
    sought: bool,
    ended: bool,
    tally: Arc<Tally>,
}

fn run_case(case: Case) -> Ran {
    let clock = MockClock::new();
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let mut pipeline = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
    pipeline.set_pool(SLOT as usize, 4);
    let tally = Arc::new(Tally::default());
    let seed = match case.order {
        Order::Seeded(seed) => seed,
        _ => 0,
    };
    let src = pipeline.add(ScriptSrc {
        data: Arc::new(ramp(FILE_LEN)),
        order: case.order,
        short: case.short,
        held: Vec::new(),
        state: seed,
        tally: Arc::clone(&tally),
    });
    let mut feed = Feed::new(SLOT, case.depth);
    feed.set_end(case.told_end.then_some(FILE_LEN as u64));
    let back = match case.restart {
        Restart::Itself(at) => Some(at),
        _ => None,
    };
    feed.hold_end(back.is_some());
    let cutter = pipeline.add(Cutter {
        feed,
        parse: case.parse,
        hand: None,
        next: 0,
        back,
        rested: false,
        tally: Arc::clone(&tally),
    });
    let taker = pipeline.add(Taker { tally: Arc::clone(&tally) });
    pipeline.set_element_pool(cutter, SLOT as usize, case.slots);
    pipeline.set_element_credits(cutter, 32);
    pipeline.link(src.src(OUT), cutter.sink(IN)).expect("link");
    pipeline.link(cutter.src(OUT), taker.sink(IN)).expect("link");
    let control = pipeline.control();
    let mut run = pipeline.step(Arc::clone(&shared)).expect("step");
    let (mut passes, mut sought) = (0, false);
    while passes < MAX_PASSES {
        let due = match case.restart {
            Restart::Never | Restart::Itself(_) => false,
            Restart::WhileOut => count(&tally.pos) >= 2 * u64::from(SLOT),
            Restart::WhileEarly => count(&tally.early) >= 2,
        };
        if due && !sought {
            let to = [(profluens_core::command::ALL, SEEK_TO, Timestamp::ZERO)];
            control.seek_bytes(Timestamp::ZERO, &to).expect("seek");
            sought = true;
        }
        let Some(group) = (0..run.groups()).find(|group| run.ready(*group)) else {
            match run.next_deadline() {
                Some(at) if at > clock.now() => clock.advance(Timestamp(at.0 - clock.now().0)),
                Some(_) => {}
                None => break,
            }
            continue;
        };
        run.pass(group).expect("pass");
        passes += 1;
    }
    let ended = (0..run.groups()).all(|group| matches!(run.outcome(group), Some(Outcome::Exit)));
    run.finish().expect("finish");
    Ran { passes, sought, ended, tally }
}

/// What a run broke of the contract, empty when it held.
fn check(case: Case) -> (Ran, Vec<String>) {
    let ran = run_case(case);
    let mut broke = Vec::new();
    if !ran.ended {
        broke.push(format!("stalled after {} passes", ran.passes));
    }
    let data = ramp(FILE_LEN);
    let tally = &ran.tally;
    let itself = matches!(case.restart, Restart::Itself(_));
    let from = if ran.sought || itself { SEEK_TO as usize } else { 0 };
    let upto = case.short.map_or(FILE_LEN, |(at, got)| at as usize + got as usize);
    let bytes = tally.bytes.lock().unwrap().clone();
    if count(&tally.misplaced) > 0 {
        broke.push(format!("{} windows out of file order", count(&tally.misplaced)));
    }
    if ran.ended && bytes[..] != data[from..upto] {
        broke.push(format!("{} bytes for the {} from {from}", bytes.len(), upto - from));
    }
    let bound = u64::from(case.depth.min(case.slots - 1));
    let worst = count(&tally.worst);
    // The windows dropped are out until they come.
    if worst > bound && !itself {
        broke.push(format!("{worst} windows of the pool for a bound of {bound}"));
    }
    if ran.ended && count(&tally.ended) != 1 {
        broke.push("the feed did not end".into());
    }
    if ran.ended && count(&tally.left) != 0 {
        broke.push(format!("{} buffers out of the pool at the stop", count(&tally.left)));
    }
    (ran, broke)
}

/// Runs every case, failing with each one that broke. The runs where a short window was handed
/// after windows past it were served come back.
fn sweep(cases: impl Iterator<Item = Case>) -> u32 {
    let mut failed = Vec::new();
    let (mut runs, mut beyond) = (0, 0);
    for case in cases {
        runs += 1;
        let (ran, broke) = check(case);
        let sure = case.restart == Restart::WhileOut
            || (case.restart == Restart::WhileEarly
                && matches!(case.order, Order::FirstLast)
                && case.depth >= 3);
        let mut broke = broke;
        if sure && ran.ended && !ran.sought {
            broke.push("the restart never came".into());
        }
        beyond += u32::from(count(&ran.tally.beyond) > 0);
        if !broke.is_empty() {
            failed.push(format!("{case:?}: {}", broke.join(", ")));
        }
    }
    assert!(failed.is_empty(), "{} of {runs} runs broke\n{}", failed.len(), failed.join("\n"));
    beyond
}

/// Pool slots from the fewest a byte consumer pulls with, depths from 1 to past the slots.
fn pools() -> Vec<(u32, u32)> {
    let mut pairs = Vec::new();
    for slots in [4, 6, 8, 16] {
        let mut depths = vec![1, 2, slots / 4, slots - 2, slots - 1, slots, slots + 2];
        depths.sort_unstable();
        depths.dedup();
        pairs.extend(depths.into_iter().map(|depth| (slots, depth)));
    }
    pairs
}

const WHOLE: Case = Case {
    slots: 4,
    depth: 1,
    order: Order::Ascending,
    short: None,
    told_end: true,
    restart: Restart::Never,
    parse: false,
};

fn each(parses: &[bool], each: impl Fn(u32, u32, Order, bool) -> Vec<Case>) -> Vec<Case> {
    let mut cases = Vec::new();
    for (slots, depth) in pools() {
        for order in ORDERS {
            for parse in parses {
                cases.extend(each(slots, depth, order, *parse));
            }
        }
    }
    cases
}

#[test]
fn a_feed_hands_back_the_file_in_order_for_any_pool_depth_and_serve_order() {
    let cases = each(&[false, true], |slots, depth, order, parse| {
        let case = Case { slots, depth, order, parse, ..WHOLE };
        vec![case, Case { told_end: false, ..case }]
    });
    let _ = sweep(cases.into_iter());
}

#[test]
fn a_short_window_is_the_last_a_feed_hands_back() {
    let mid = 4 * u64::from(SLOT);
    let cases = each(&[false, true], |slots, depth, order, parse| {
        let case = Case { slots, depth, order, parse, ..WHOLE };
        vec![Case { short: Some((mid, 100)), ..case }, Case { short: Some((mid, 0)), ..case }]
    });
    let beyond = sweep(cases.into_iter());
    assert!(beyond >= 100, "{beyond} runs handed a short window with windows past it served");
}

#[test]
fn a_restart_drops_the_windows_out_and_held_early() {
    let cases = each(&[false, true], |slots, depth, order, parse| {
        let case = Case { slots, depth, order, parse, ..WHOLE };
        vec![
            Case { restart: Restart::WhileOut, ..case },
            Case { restart: Restart::WhileEarly, ..case },
        ]
    });
    let _ = sweep(cases.into_iter());
}

#[test]
fn a_consumer_goes_back_by_itself_with_windows_out_and_from_the_end() {
    let cases = each(&[false], |slots, depth, order, parse| {
        let case = Case { slots, depth, order, parse, ..WHOLE };
        let back = |at: u64| Case { restart: Restart::Itself(at), ..case };
        vec![back(4 * u64::from(SLOT)), back(8 * u64::from(SLOT)), back(FILE_LEN as u64)]
    });
    let _ = sweep(cases.into_iter());
}

// An aside asked once the windows reach the end, the index or tail a demuxer reads last, holds the
// end of the run until it is answered. The consumer here never calls `hold_end`.

const LAST_WINDOW: u64 = FILE_LEN as u64 / SLOT as u64 * SLOT as u64;
/// Ranges asked aside, at offsets no window starts at, tagged by their place here plus one.
const ASIDES: [(u64, u32); 2] = [(FILE_LEN as u64 - 100, 100), (1000, 200)];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum When {
    /// In the pass the last window is handed, the one the source says Eos in when it serves at
    /// once.
    AtEnd,
    /// The pass after the last window is handed.
    PassAfter,
    /// Once the windows before the last are handed, the last still out.
    InFlight,
}

#[derive(Clone, Copy, Debug)]
struct AsideCase {
    when: When,
    count: usize,
    /// Each aside asked once the one before it is answered.
    chained: bool,
}

#[derive(Default)]
struct Answers {
    bytes: Mutex<Vec<u8>>,
    asides: Mutex<Vec<(u32, Vec<u8>)>>,
    asked: AtomicU64,
    eos: AtomicU64,
    /// Asides answered after the consumer was told Eos.
    late: AtomicU64,
    left: AtomicU64,
}

struct AsideTaker {
    feed: Feed,
    case: AsideCase,
    asked: usize,
    answered: usize,
    ended_passes: u32,
    answers: Arc<Answers>,
}

impl Element for AsideTaker {
    fn desc(&self) -> &'static ElementDesc {
        &PULLER
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        ctx.want_ranges(IN);
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        if let Some(from) = ctx.pull_reset(IN) {
            self.feed.restart(from.to_byte);
            (self.asked, self.answered, self.ended_passes) = (0, 0, 0);
            self.answers.bytes.lock().unwrap().clear();
            self.answers.asides.lock().unwrap().clear();
        }
        while let Some(fed) = self.feed.take(ctx, IN, &mut inputs) {
            match fed {
                Fed::Window { buf, .. } => {
                    self.answers.bytes.lock().unwrap().extend_from_slice(buf.memory.data())
                }
                Fed::Aside { tag, buf } => {
                    self.answered += 1;
                    if count(&self.answers.eos) > 0 {
                        bump(&self.answers.late);
                    }
                    self.answers.asides.lock().unwrap().push((tag, buf.memory.data().to_vec()));
                }
            }
        }
        let due = match self.case.when {
            When::AtEnd => self.feed.ended(),
            When::PassAfter => self.feed.ended() && self.ended_passes > 0,
            When::InFlight => self.feed.pos() >= LAST_WINDOW,
        };
        self.ended_passes += u32::from(self.feed.ended());
        while due
            && self.asked < self.case.count
            && (!self.case.chained || self.answered == self.asked)
        {
            let (offset, len) = ASIDES[self.asked];
            if !self.feed.aside(ctx, IN, offset, len, self.asked as u32 + 1) {
                break;
            }
            self.asked += 1;
            bump(&self.answers.asked);
        }
        self.feed.ask(ctx, IN);
        Ok(Flow::Ok)
    }

    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if matches!(event, Event::Eos) {
            bump(&self.answers.eos);
        }
        Ok(())
    }

    fn stop(&mut self, ctx: &mut Ctx) {
        self.answers.left.store(ctx.pool_stats().outstanding, Ordering::Relaxed);
    }
}

/// Serves windows at once and holds every aside while deaf, until a flush when `until_flush`.
struct DeafSrc {
    data: Arc<Vec<u8>>,
    deaf: bool,
    until_flush: bool,
    held: Vec<Ask>,
}

impl Element for DeafSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        ctx.offer_ranges(OUT);
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(mut ask) = ctx.next_ask(OUT) {
            if self.deaf && ask.offset % u64::from(SLOT) != 0 {
                self.held.push(ask);
                continue;
            }
            let from = (ask.offset as usize).min(self.data.len());
            let len = (ask.len as usize).min(self.data.len() - from);
            ask.buf.memory.as_mut_full()[..len].copy_from_slice(&self.data[from..from + len]);
            ask.buf.memory.set_len(len);
            ctx.serve(OUT, ask.tag, ask.buf);
        }
        if !self.held.is_empty() {
            return Ok(Flow::Ok);
        }
        Ok(if ctx.asks_over(OUT) { Flow::Eos } else { Flow::Ok })
    }

    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if matches!(event, Event::FlushStart) {
            self.held.clear();
            self.deaf &= !self.until_flush;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Act {
    Run,
    /// A seek once the first aside is asked.
    SeekOnAsk,
    /// A stop once the run rests with an aside asked.
    StopOnStall,
}

struct AsideRan {
    ended: bool,
    /// The seek or stop came with an aside out.
    acted: bool,
    passes: u32,
    answers: Arc<Answers>,
}

fn run_asides(case: AsideCase, src: impl Element + 'static, act: Act) -> AsideRan {
    let clock = MockClock::new();
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let mut pipeline = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
    pipeline.set_pool(SLOT as usize, 4);
    let answers = Arc::new(Answers::default());
    let src = pipeline.add(src);
    let mut feed = Feed::new(SLOT, 2);
    feed.set_end(Some(FILE_LEN as u64));
    let taker = pipeline.add(AsideTaker {
        feed,
        case,
        asked: 0,
        answered: 0,
        ended_passes: 0,
        answers: Arc::clone(&answers),
    });
    pipeline.set_element_pool(taker, SLOT as usize, 6);
    pipeline.set_element_credits(taker, 8);
    pipeline.link(src.src(OUT), taker.sink(IN)).expect("link");
    let control = pipeline.control();
    let mut run = pipeline.step(Arc::clone(&shared)).expect("step");
    let (mut passes, mut acted) = (0, false);
    while passes < MAX_PASSES {
        let asked = count(&answers.asked) > 0;
        if act == Act::SeekOnAsk && asked && !acted {
            let to = [(profluens_core::command::ALL, SEEK_TO, Timestamp::ZERO)];
            control.seek_bytes(Timestamp::ZERO, &to).expect("seek");
            acted = true;
        }
        let Some(group) = (0..run.groups()).find(|group| run.ready(*group)) else {
            match run.next_deadline() {
                Some(at) if at > clock.now() => clock.advance(Timestamp(at.0 - clock.now().0)),
                Some(_) => {}
                None if act == Act::StopOnStall && asked && !acted => {
                    control.stop();
                    acted = true;
                    for group in 0..run.groups() {
                        run.pass(group).expect("pass");
                        passes += 1;
                    }
                }
                None => break,
            }
            continue;
        };
        run.pass(group).expect("pass");
        passes += 1;
    }
    let ended = (0..run.groups()).all(|group| matches!(run.outcome(group), Some(Outcome::Exit)));
    run.finish().expect("finish");
    AsideRan { ended, acted, passes, answers }
}

/// What a run of `case` broke, the windows read from `from`, empty when it held.
fn check_asides(case: AsideCase, ran: &AsideRan, from: usize) -> Vec<String> {
    let data = ramp(FILE_LEN);
    let answers = &ran.answers;
    let mut broke = Vec::new();
    if !ran.ended {
        broke.push(format!("stalled after {} passes", ran.passes));
    }
    let bytes = answers.bytes.lock().unwrap().clone();
    if bytes[..] != data[from..] {
        broke.push(format!(
            "{} bytes of windows for the {} from {from}",
            bytes.len(),
            FILE_LEN - from
        ));
    }
    let mut asides = answers.asides.lock().unwrap().clone();
    asides.sort_by_key(|(tag, _)| *tag);
    let want: Vec<(u32, Vec<u8>)> = ASIDES[..case.count]
        .iter()
        .enumerate()
        .map(|(index, (offset, len))| {
            let at = *offset as usize;
            (index as u32 + 1, data[at..at + *len as usize].to_vec())
        })
        .collect();
    if asides != want {
        let tags: Vec<(u32, usize)> = asides.iter().map(|(tag, b)| (*tag, b.len())).collect();
        broke.push(format!("asides answered {tags:?} of {} asked", count(&answers.asked)));
    }
    if count(&answers.late) > 0 {
        broke.push(format!("{} asides answered after the Eos", count(&answers.late)));
    }
    if count(&answers.left) != 0 {
        broke.push(format!("{} buffers out of the pool at the stop", count(&answers.left)));
    }
    broke
}

#[test]
fn an_aside_asked_as_the_windows_end_is_answered_before_the_run_ends() {
    let mut failed = Vec::new();
    let mut runs = 0;
    for order in ORDERS {
        for when in [When::AtEnd, When::PassAfter, When::InFlight] {
            for (count, chained) in [(1, false), (2, false), (2, true)] {
                let case = AsideCase { when, count, chained };
                let seed = match order {
                    Order::Seeded(seed) => seed,
                    _ => 0,
                };
                let src = ScriptSrc {
                    data: Arc::new(ramp(FILE_LEN)),
                    order,
                    short: None,
                    held: Vec::new(),
                    state: seed,
                    tally: Arc::new(Tally::default()),
                };
                let ran = run_asides(case, src, Act::Run);
                let broke = check_asides(case, &ran, 0);
                runs += 1;
                if !broke.is_empty() {
                    failed.push(format!("{order:?} {case:?}: {}", broke.join(", ")));
                }
            }
        }
    }
    assert!(failed.is_empty(), "{} of {runs} runs broke\n{}", failed.len(), failed.join("\n"));
}

#[test]
fn a_seek_with_an_aside_outstanding_ends_the_run() {
    let case = AsideCase { when: When::InFlight, count: 1, chained: false };
    let src =
        DeafSrc { data: Arc::new(ramp(FILE_LEN)), deaf: true, until_flush: true, held: Vec::new() };
    let ran = run_asides(case, src, Act::SeekOnAsk);
    let broke = check_asides(case, &ran, SEEK_TO as usize);
    assert!(broke.is_empty(), "{}", broke.join(", "));
    assert!(ran.acted, "the seek came with the aside out");
    assert!(count(&ran.answers.asked) >= 2, "the aside is asked again after the seek");
}

#[test]
fn a_stop_with_an_aside_never_served_ends_the_run() {
    let case = AsideCase { when: When::AtEnd, count: 1, chained: false };
    let src = DeafSrc {
        data: Arc::new(ramp(FILE_LEN)),
        deaf: true,
        until_flush: false,
        held: Vec::new(),
    };
    let ran = run_asides(case, src, Act::StopOnStall);
    assert!(ran.ended, "stalled after {} passes", ran.passes);
    assert!(ran.acted, "the run rests on the aside until the stop");
    assert!(ran.passes < 1_000, "{} passes", ran.passes);
    assert_eq!(count(&ran.answers.asked), 1);
    assert!(ran.answers.asides.lock().unwrap().is_empty(), "a deaf source answers nothing");
}
