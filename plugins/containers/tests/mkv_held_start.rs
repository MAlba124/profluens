#![cfg(all(feature = "mkv_demux", feature = "mkv_mux"))]
// Test code and a test rig, not an element.
#![allow(clippy::disallowed_methods, clippy::disallowed_types, unused_imports, dead_code)]

use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};

use profluens_codec_parsers::rap::{NalSyntax, length_size, random_access};
use profluens_containers::mkv::ebml::{self, id};
use profluens_containers::mkv::index::PRE_ROLL_BYTES;
use profluens_containers::mkv::{
    Cues, MatroskaReader, MatroskaWriter, MkvDemux, Parsed, TrackConfig, parse_seek_head,
};
use profluens_core::batch::Inputs;
use profluens_core::buffer::BufferFlags;
use profluens_core::bus::BusMessage;
use profluens_core::clock::{Clock, MockClock};
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::format::OfferDesc;
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::log::DebugSpec;
use profluens_core::pipeline::Index;
use profluens_core::pipeline::{Pipeline, SeekMode};
use profluens_core::sched::Outcome;
use profluens_core::time::Timestamp;
use profluens_sim::prng::Prng;

const S: u64 = 1_000_000_000;
const MS: u64 = 1_000_000;

static BYTES: [OfferDesc; 1] = [OfferDesc::any("bytes")];
static ANY: [OfferDesc; 1] = [OfferDesc::wildcard()];
static SRC_PADS: [PadDesc; 1] = [PadDesc { name: "src", offers: &BYTES }];
static SINK_PADS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &ANY }];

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

static SRC: ElementDesc = desc("memsrc", &[], &SRC_PADS);
static SINK: ElementDesc = desc("recsink", &SINK_PADS, &[]);
const OUT: SrcPad = SrcPad(0);

/// The source's place in what was seen, its asks and flushes.
const SOURCE: usize = usize::MAX;

/// Serves each ask after up to `delay` passes, drawn by `prng`, in the order asked.
struct MemSrc {
    file: Arc<[u8]>,
    out: Arc<Mutex<Vec<(usize, Seen)>>>,
    delay: u8,
    prng: Prng,
    held: Vec<(profluens_core::pull::Ask, u8)>,
}

impl Element for MemSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        ctx.offer_ranges(OUT);
        ctx.publish_serves(profluens_core::pipeline::Serves::FILE);
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(ask) = ctx.next_ask(OUT) {
            self.out.lock().unwrap().push((SOURCE, Seen::Ask { offset: ask.offset, len: ask.len }));
            let wait = self.prng.below(u64::from(self.delay) + 1) as u8;
            self.held.push((ask, wait));
        }
        let mut i = 0;
        while i < self.held.len() {
            if self.held[i].1 > 0 {
                self.held[i].1 -= 1;
                i += 1;
                continue;
            }
            let (profluens_core::pull::Ask { offset, len, tag, mut buf }, _) = self.held.remove(i);
            let from = offset.min(self.file.len() as u64) as usize;
            let n = (len as usize).min(self.file.len() - from).min(buf.memory.capacity());
            buf.memory.as_mut_full()[..n].copy_from_slice(&self.file[from..from + n]);
            buf.memory.set_len(n);
            ctx.serve(OUT, tag, buf);
        }
        if !self.held.is_empty() {
            ctx.wake_within(std::time::Duration::ZERO);
            return Ok(Flow::Ok);
        }
        Ok(if ctx.asks_over(OUT) { Flow::Eos } else { Flow::Ok })
    }

    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if matches!(event, Event::FlushStart) {
            self.held.clear();
            self.out.lock().unwrap().push((SOURCE, Seen::Flush));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Seen {
    Frame { pts: Option<u64>, key: bool, len: usize },
    Flush,
    Eos,
    Ask { offset: u64, len: u32 },
}

struct RecSink {
    pad: usize,
    out: Arc<Mutex<Vec<(usize, Seen)>>>,
}

impl Element for RecSink {
    fn desc(&self) -> &'static ElementDesc {
        &SINK
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(buf) = inputs.pop() {
            if buf.flags.contains(BufferFlags::HEADER) {
                continue;
            }
            let key = buf.flags.contains(BufferFlags::KEYFRAME);
            let seen = Seen::Frame { pts: buf.pts.nanos(), key, len: buf.memory.len() };
            self.out.lock().unwrap().push((self.pad, seen));
        }
        Ok(Flow::Ok)
    }

    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        let seen = match event {
            Event::FlushStart => Seen::Flush,
            Event::Eos => Seen::Eos,
            _ => return Ok(()),
        };
        self.out.lock().unwrap().push((self.pad, seen));
        Ok(())
    }
}

fn sized(file: Vec<u8>) -> Vec<u8> {
    let at = file.windows(4).position(|w| w == id::SEGMENT).expect("a Segment") + 4;
    assert_eq!(file[at], 0xFF, "the writer leaves the size unknown");
    let size = (file.len() - at - 1) as u64;
    let mut out = file[..at].to_vec();
    out.push(0x01);
    out.extend_from_slice(&size.to_be_bytes()[1..]);
    out.extend_from_slice(&file[at + 1..]);
    out
}
fn head_of(file: &[u8]) -> Vec<u8> {
    let cl = file.windows(4).position(|w| w == id::CLUSTER).unwrap_or(file.len());
    file[..cl].to_vec()
}

use profluens_core::pipeline::SeekPlan;
use profluens_core::sched::Stepped;

const GOP: u64 = 400;

fn film(ms: u64, gop: u64, cues: bool) -> Vec<u8> {
    let mut w = MatroskaWriter::new(vec![TrackConfig::vp8(1, 320, 240)]);
    if cues {
        w.enable_cues();
    }
    w.set_duration_ns(ms * MS);
    let mut out = Vec::new();
    w.write_header(&mut out).unwrap();
    for t in (0..ms).step_by(40) {
        let key = t % gop == 0;
        w.write_frame(&mut out, 1, t * MS, &[u8::from(!key); 64], key).unwrap();
    }
    w.finalize(&mut out);
    sized(out)
}

struct Held {
    p: Pipeline,
    run: Stepped,
    out: Arc<Mutex<Vec<(usize, Seen)>>>,
    demux: profluens_core::id::ElementId,
    clock: MockClock,
    rng: Prng,
}

fn held(file: &[u8], el: MkvDemux, delay: u8, seed: u64, pool: (usize, u32, u64)) -> Held {
    let clock = MockClock::new();
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let p = Pipeline::with(DebugSpec::default(), false, shared);
    held_in(p, clock, file, el, delay, seed, pool)
}

fn held_in(
    mut p: Pipeline,
    clock: MockClock,
    file: &[u8],
    el: MkvDemux,
    delay: u8,
    seed: u64,
    pool: (usize, u32, u64),
) -> Held {
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let out = Arc::new(Mutex::new(Vec::new()));
    let src = p.add(MemSrc {
        file: Arc::from(file),
        out: Arc::clone(&out),
        delay,
        prng: Prng::new(seed),
        held: Vec::new(),
    });
    let demux = p.add(el);
    p.set_element_pool(src, 1 << 20, 8);
    p.set_element_pool_bytes(demux, pool.0, pool.1, pool.2);
    p.link(src.src(OUT), demux.sink(MkvDemux::IN)).unwrap();
    let added = p.preroll().unwrap();
    let sink = p.add(RecSink { pad: 0, out: Arc::clone(&out) });
    p.link(demux.src(added.srcs[0].pad), sink.sink(SinkPad(0))).unwrap();
    let run = p.step(shared).unwrap();
    Held { p, run, out, demux, clock, rng: Prng::new(seed ^ 77) }
}
const POOL: (usize, u32, u64) = (128 << 10, 256, 32 << 20);
impl Held {
    /// Runs up to  passes, whether it came to rest.
    fn drive(&mut self, most: u64) -> bool {
        for _ in 0..most {
            let ready: Vec<usize> = (0..self.run.groups()).filter(|g| self.run.ready(*g)).collect();
            if ready.is_empty() {
                match self.run.next_deadline() {
                    Some(at) if at > self.clock.now() => {
                        self.clock.advance(Timestamp(at.0 - self.clock.now().0));
                        continue;
                    }
                    Some(_) => continue,
                    None => return true,
                }
            }
            self.run.pass(ready[self.rng.below(ready.len() as u64) as usize]).expect("a pass");
        }
        false
    }
    fn asks(&self) -> Vec<(u64, u32)> {
        self.out
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(_, s)| match s {
                Seen::Ask { offset, len } => Some((*offset, *len)),
                _ => None,
            })
            .collect()
    }
    fn frames(&self) -> Vec<u64> {
        let o = self.out.lock().unwrap();
        let from = o.iter().rposition(|(p, s)| *p == 0 && *s == Seen::Flush).map_or(0, |i| i + 1);
        o[from..]
            .iter()
            .filter_map(|(p, s)| match (p, s) {
                (0, Seen::Frame { pts: Some(t), .. }) => Some(*t),
                _ => None,
            })
            .collect()
    }
    fn ready_plan(&self) -> Option<Result<SeekPlan, String>> {
        self.p
            .control()
            .seek_when_ready(Timestamp(2_000 * MS), SeekMode::Accurate)
            .map(|r| r.map_err(|e| format!("{e:?}")))
    }
    fn plays_from_the_seek(&mut self, name: &str) {
        let plan = self.ready_plan();
        assert!(matches!(plan, Some(Ok(SeekPlan::Seek { .. }))), "{name}: {plan:?}");
        assert!(self.drive(1_000_000), "{name}: comes to rest");
        let f = self.frames();
        assert!(
            f.first().is_some_and(|t| *t <= 2_000 * MS) && f.contains(&(3_960 * MS)),
            "{name}: {:?} {:?}",
            f.first(),
            f.last()
        );
    }
}
fn bare(file: &[u8]) -> Parsed {
    Parsed::of(&head_of(file)).unwrap()
}
fn at_of(file: &[u8]) -> u64 {
    bare(file).cues_pos().unwrap()
}
fn demuxer(p: Parsed) -> MkvDemux {
    MkvDemux::with_parsed(Arc::new(p)).with_held_start()
}

#[test]
fn a_held_start_asks_the_cues_once_and_nothing_else_until_its_seek() {
    let file = film(4_000, GOP, true);
    for seed in 0..20 {
        let mut h = held(&file, demuxer(bare(&file)).with_len(file.len() as u64), 5, seed, POOL);
        assert!(h.drive(5_000));
        assert_eq!(h.asks(), [(at_of(&file), 64 << 10)]);
        assert!(h.frames().is_empty());
        assert!(h.p.index(h.demux).unwrap().complete);
        h.plays_from_the_seek("plain");
    }
}

#[test]
fn a_held_start_asks_again_for_cues_longer_than_the_first_read() {
    let file = film(300_000, 40, true);
    let mut h = held(&file, demuxer(bare(&file)), 3, 1, POOL);
    assert!(h.drive(5_000));
    let asks = h.asks();
    assert_eq!(asks.len(), 2, "{asks:?}");
    assert_eq!(asks[0], (at_of(&file), 64 << 10));
    assert_eq!(asks[1].0, at_of(&file));
    let index = h.p.index(h.demux).unwrap();
    assert!(index.complete);
    assert_eq!(index.entries.len(), 7_500);
    h.plays_from_the_seek("large");
}

///  with a SeekHead behind it that names what  says as Cues.
fn hopped(file: &[u8], to: Option<u64>) -> (Vec<u8>, Parsed) {
    let mut p = bare(file);
    let start = p.segment_data_start();
    let mut entry = Vec::new();
    ebml::write_binary(&mut entry, id::SEEK_ID, if to.is_some() { id::CUES } else { id::TAGS });
    ebml::write_uint(&mut entry, id::SEEK_POSITION, to.unwrap_or(5));
    let mut seek = Vec::new();
    ebml::write_binary(&mut seek, id::SEEK, &entry);
    let mut out = file.to_vec();
    let at = out.len() as u64;
    ebml::write_binary(&mut out, id::SEEK_HEAD, &seek);
    let sh = p.seek_head.as_mut().unwrap();
    (sh.cues_pos, sh.next_head) = (None, Some(at - start));
    (out, p)
}

#[test]
fn a_held_start_follows_a_seek_head_to_the_cues() {
    let file = film(4_000, GOP, true);
    let start = bare(&file).segment_data_start();
    for (name, to, complete, asks) in [
        ("cues", Some(at_of(&file) - start), true, 2),
        ("none", None, false, 1),
        ("past", Some(1 << 30), false, 2),
        ("zero", Some(0), false, 2),
        ("far", Some(u64::MAX - 3), false, 2),
    ] {
        let (long, p) = hopped(&file, to);
        let mut h = held(&long, demuxer(p).with_len(file.len() as u64), 3, 9, POOL);
        assert!(h.drive(5_000), "{name}");
        assert_eq!(h.asks().len(), asks, "{name} {:?}", h.asks());
        assert_eq!(h.p.index(h.demux).unwrap().complete, complete, "{name}");
        h.plays_from_the_seek(name);
    }
}

#[test]
fn a_held_start_with_cues_named_where_none_are_is_released_by_its_seek() {
    let file = film(4_000, GOP, true);
    for (name, pos) in [
        ("zero", 0),
        ("head", 40),
        ("cluster", bare(&file).first_cluster - bare(&file).segment_data_start()),
        ("past", 1 << 40),
        ("far", u64::MAX - 1),
    ] {
        let mut p = bare(&file);
        p.seek_head.as_mut().unwrap().cues_pos = Some(pos);
        let mut h = held(&file, demuxer(p).with_len(file.len() as u64), 3, 9, POOL);
        assert!(h.drive(5_000), "{name}");
        assert_eq!(h.asks().len(), 1, "{name}");
        h.plays_from_the_seek(name);
    }
}

#[test]
fn a_seek_at_any_pass_of_a_held_start_plays_from_it() {
    let file = film(4_000, GOP, true);
    let large = film(120_000, 40, true);
    let mut empty = Vec::new();
    for (file, end, step, seeds) in [(&file, 3_960, 1, 12), (&large, 119_960, 7, 3)] {
        for passes in (0..30).step_by(step) {
            for seed in 0..seeds {
                for second in [None, Some(0), Some(1), Some(4)] {
                    let mut h =
                        held(file, demuxer(bare(file)).with_len(file.len() as u64), 4, seed, POOL);
                    h.drive(passes);
                    let to = [2_000, 0, 1_200][seed as usize % 3];
                    let info = bare(file);
                    let byte = |t: u64| if t == 0 { 0 } else { info.first_cluster };
                    let all = profluens_core::command::ALL;
                    h.p.control()
                        .seek_bytes(Timestamp(to * MS), &[(all, byte(to), Timestamp(0))])
                        .unwrap();
                    let mut last = to;
                    if let Some(n) = second {
                        h.drive(n);
                        last = 800;
                        h.p.control()
                            .seek_bytes(Timestamp(last * MS), &[(all, byte(last), Timestamp(0))])
                            .unwrap();
                    }
                    assert!(
                        h.drive(3_000_000),
                        "passes {passes} seed {seed} second {second:?} rests"
                    );
                    let f = h.frames();
                    if f.is_empty() {
                        empty.push((to, passes, seed, second));
                        continue;
                    }
                    assert!(
                        f.first().is_some_and(|t| *t <= last * MS) && f.last() == Some(&(end * MS)),
                        "passes {passes} seed {seed} second {second:?} {:?} {:?}",
                        f.first(),
                        f.last()
                    );
                    assert!(h.p.index(h.demux).unwrap().complete);
                    let cues = h.asks().iter().filter(|a| a.0 == at_of(file)).count();
                    assert!(cues <= 4 + 2, "{cues}");
                }
            }
        }
    }
    assert!(empty.is_empty(), "nothing played: {} {empty:?}", empty.len());
}

#[test]
fn a_seek_to_the_start_ahead_of_the_first_pass_releases_a_held_start() {
    let mut bad = Vec::new();
    for (name, cues, given) in
        [("cues read", true, false), ("cues given", true, true), ("no cues", false, false)]
    {
        for passes in 0..4 {
            for how in ["seek", "when_ready"] {
                let file = film(4_000, GOP, cues);
                let p = if given { parsed(&file) } else { bare(&file) };
                let mut h = held(&file, demuxer(p).with_len(file.len() as u64), 0, 1, POOL);
                h.drive(passes);
                let c = h.p.control();
                let took = match how {
                    "seek" => c.seek(Timestamp::ZERO, SeekMode::Accurate).is_ok(),
                    _ => c
                        .seek_when_ready(Timestamp::ZERO, SeekMode::Accurate)
                        .is_some_and(|r| r.is_ok()),
                };
                h.drive(100_000);
                if took && h.frames().is_empty() {
                    bad.push((name, passes, how));
                }
            }
        }
    }
    assert!(bad.is_empty(), "nothing plays: {bad:?}");
}

#[test]
fn a_held_start_in_a_run_after_one_that_took_a_seek_reads_nothing_ahead_of_its_own() {
    let file = film(4_000, GOP, true);
    let whole = || demuxer(parsed(&file)).with_len(file.len() as u64);
    let mut first = held(&file, whole(), 0, 1, POOL);
    first.p.control().seek(Timestamp(2_000 * MS), SeekMode::Accurate).unwrap();
    assert!(first.drive(100_000));
    assert!(!first.frames().is_empty());
    first.p.control().stop();
    assert!(first.drive(10_000));
    let Held { mut p, run, demux, clock, .. } = first;
    run.finish().unwrap();
    for id in [demux.0 - 1, demux.0, demux.0 + 1] {
        p.remove(profluens_core::id::ElementId(id), profluens_core::topology::Leave::Cut).unwrap();
    }

    let mut second = held_in(p, clock, &file, whole(), 0, 1, POOL);
    assert!(second.drive(5_000));

    assert_eq!((second.asks(), second.frames()), (vec![], vec![]));
}

#[test]
fn a_held_start_stopped_at_any_pass_gives_its_buffers_back() {
    let file = film(4_000, GOP, true);
    for passes in 0..30 {
        for seed in 0..8 {
            let mut h = held(&file, demuxer(bare(&file)), 6, seed, POOL);
            h.drive(passes);
            h.p.control().stop();
            assert!(h.drive(1_000), "rests");
            let Held { p, run, .. } = h;
            let tap = p.tap_handle();
            run.finish().unwrap();
            assert_eq!(tap.pool().outstanding, 0);
        }
    }
}

#[test]
fn a_held_start_leaves_attachments_and_chapters_until_its_seek() {
    let mut file = film(4_000, GOP, true);
    let mut attached = Vec::new();
    ebml::write_string(&mut attached, id::FILE_NAME, "a.ttf");
    ebml::write_binary(&mut attached, id::FILE_DATA, &vec![7; 90 << 10]);
    let mut body = Vec::new();
    ebml::write_binary(&mut body, id::ATTACHED_FILE, &attached);
    let at = file.len() as u64;
    ebml::write_binary(&mut file, id::ATTACHMENTS, &body);
    for with_cues in [false, true] {
        let mut p = bare(&file);
        p.index.as_mut().unwrap().attachments = Some(at);
        let mut el = demuxer(p);
        if with_cues {
            let i = parse_seek_head(&head_of(&file)).unwrap();
            el = el.with_cues(
                Cues::parse(
                    &file[at_of(&file) as usize..],
                    i.segment_data_start,
                    i.timestamp_scale,
                ),
                Some(at_of(&file)),
            );
        }
        let extras = el.extras();
        let mut h = held(&file, el, 3, 4, POOL);
        assert!(h.drive(5_000));
        assert_eq!(h.asks().len(), usize::from(!with_cues), "{:?}", h.asks());
        assert!(!extras.settled());
        h.plays_from_the_seek("extras");
        assert!(extras.settled());
        assert_eq!(extras.attachments().len(), 1);
    }
}

#[test]
fn a_held_start_with_a_pool_too_small_for_its_cues_is_released_by_its_seek() {
    let file = film(4_000, GOP, true);
    let large = film(300_000, 40, true);
    for (name, file, pool) in [
        ("one slot", &file, (64 << 10, 1, 64 << 10)),
        ("small", &file, (4 << 10, 8, 32 << 10)),
        ("large one", &large, (64 << 10, 2, 128 << 10)),
        ("tiny", &file, (1 << 10, 1, 1 << 10)),
    ] {
        let mut h = held(file, demuxer(bare(file)).with_len(file.len() as u64), 3, 9, pool);
        assert!(h.drive(5_000), "{name}");
        let plan = h.ready_plan();
        eprintln!(
            "{name}: asks {:?} complete {:?} plan {plan:?}",
            h.asks(),
            h.p.index(h.demux).map(|i| i.complete)
        );
        assert!(plan.is_some(), "{name}: the seek waits forever");
    }
}

/// A pad linked while the start is held, by a commit that restarts the source.
#[test]
fn a_held_start_whose_source_gives_nothing_ends_its_run_on_a_stop() {
    let file = film(4_000, GOP, true);
    let mut h = held(&file, demuxer(bare(&file)), 200, 3, POOL);
    h.drive(20);
    assert_eq!(h.ready_plan().is_none(), !h.p.index(h.demux).is_some_and(|i| i.complete));
    h.p.control().stop();
    assert!(h.drive(1_000));
    h.run.finish().unwrap();
}

fn parsed(file: &[u8]) -> Parsed {
    let head = head_of(file);
    let mut p = Parsed::of(&head).expect("a head");
    let info = parse_seek_head(&head).expect("a Segment");
    if let Some(at) = info.cues_pos.map(|c| c + info.segment_data_start) {
        let cues = Cues::parse(&file[at as usize..], info.segment_data_start, info.timestamp_scale);
        p.cues = Arc::new(cues);
        p.cued_at = Some(at);
    }
    p
}
