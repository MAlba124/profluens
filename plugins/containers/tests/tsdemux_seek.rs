//! Seeks in a film made here, pushed and pulled, and the index left behind them.

#![cfg(feature = "ts_demux")]
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // test fixtures and rig

#[path = "common/mpegts/mod.rs"]
mod common;

use std::sync::{Arc, Mutex};

use common::Ts;
use profluens_containers::tsdemux::TsDemux;
use profluens_core::batch::Inputs;
use profluens_core::buffer::BufferFlags;
use profluens_core::bus::BusMessage;
use profluens_core::clock::MockClock;
use profluens_core::command::{ALL, Control};
use profluens_core::ctx::{Ctx, SeekTarget};
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::format::{OfferDesc, Value};
use profluens_core::id::{ElementId, SinkPad, SrcPad};
use profluens_core::log::DebugSpec;
use profluens_core::pipeline::{Index, Pipeline, SeekMode, SeekPlan, Serves};
use profluens_core::sched::{Outcome, Stepped};
use profluens_core::time::Timestamp;

const S: u64 = 1_000_000_000;
const VIDEO: u16 = 0x100;
const PICTURES_PER_S: u64 = 5;

/// `secs` of MPEG-2 pictures from 1 s on the file's clock, a keyframe a second, the tables ahead
/// of the first keyframe of every `tables` seconds.
fn film(secs: u64, tables: u64) -> Vec<u8> {
    let rows = [(0x02, VIDEO, &[][..])];
    let mut ts = Ts::new();
    for at in 0..secs * PICTURES_PER_S {
        if at % (tables * PICTURES_PER_S) == 0 {
            ts.section(0, &common::pat_section(1, 0, &[(1, 0x1000)]));
            ts.section(0x1000, &common::pmt_section(1, 0, VIDEO, &[], &rows));
        }
        let mut picture = Vec::new();
        let coding = match at % PICTURES_PER_S {
            0 => {
                let sequence = [0, 0, 1, 0xB3, 0x06, 0x00, 0x60, 0x13, 0xFF, 0xFF, 0xE0, 0x18];
                picture.extend_from_slice(&sequence);
                picture.extend_from_slice(&[0, 0, 1, 0xB5, 0x14, 0x8A, 0, 1, 0, 0]);
                0x0F
            }
            _ => 0x17,
        };
        picture.extend_from_slice(&[0, 0, 1, 0, 0, coding, 0xFF]);
        picture.resize(picture.len() + 900, 0x5A);
        let stamp = 90_000 + at * 90_000 / PICTURES_PER_S;
        ts.pes(VIDEO, 0, &common::pes_bytes(0xE0, Some(stamp), None, &picture, false));
    }
    ts.out
}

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

/// Serves ranges when pulled, else pushes from where a seek's byte lands.
struct MemSrc {
    file: Vec<u8>,
    pull: bool,
    pos: usize,
}

impl Element for MemSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC
    }

    fn preroll(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        ctx.publish_serves(Serves::FILE);
        Ok(())
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        if self.pull {
            ctx.offer_ranges(SrcPad(0));
        }
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        if ctx.pulled(SrcPad(0)) {
            while let Some(ask) = ctx.next_ask(SrcPad(0)) {
                let mut buf = ask.buf;
                let from = (ask.offset as usize).min(self.file.len());
                let n = (ask.len as usize).min(self.file.len() - from).min(buf.memory.capacity());
                buf.memory.as_mut_full()[..n].copy_from_slice(&self.file[from..from + n]);
                buf.memory.set_len(n);
                ctx.serve(SrcPad(0), ask.tag, buf);
            }
            return Ok(if ctx.asks_over(SrcPad(0)) { Flow::Eos } else { Flow::Ok });
        }
        if self.pos >= self.file.len() {
            return Ok(Flow::Eos);
        }
        let Some(mut buf) = ctx.try_alloc() else { return Ok(Flow::Ok) };
        let n = 4096.min(buf.memory.capacity()).min(self.file.len() - self.pos);
        buf.memory.as_mut_full()[..n].copy_from_slice(&self.file[self.pos..self.pos + n]);
        buf.memory.set_len(n);
        ctx.out(SrcPad(0)).push(buf);
        self.pos += n;
        Ok(Flow::Ok)
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if matches!(event, Event::FlushStart) && !ctx.pulled(SrcPad(0)) {
            let t = ctx.seek_target().unwrap_or(SeekTarget { to_byte: 0, at: Timestamp::ZERO });
            self.pos = (t.to_byte as usize).min(self.file.len());
        }
        Ok(())
    }
}

/// The stamps and flags since the last flush.
type Seen = Arc<Mutex<Vec<(Option<u64>, u32)>>>;

/// Takes any format and names no field of one.
struct RecSink(Seen);

impl Element for RecSink {
    fn desc(&self) -> &'static ElementDesc {
        &SINK
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(buf) = inputs.pop() {
            self.0.lock().unwrap().push((buf.pts.nanos(), buf.flags.0));
        }
        Ok(Flow::Ok)
    }

    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if matches!(event, Event::FlushStart) {
            self.0.lock().unwrap().clear();
        }
        Ok(())
    }
}

fn key(unit: &(Option<u64>, u32)) -> bool {
    unit.1 & BufferFlags::KEYFRAME.0 != 0
}

/// A run of `file`, its video into a sink that keeps what came since the last flush.
struct Play {
    pipeline: Pipeline,
    run: Stepped,
    demux: ElementId,
    control: Arc<Control>,
    seen: Seen,
}

impl Play {
    fn of(file: &[u8], demux: TsDemux, pull: bool) -> Play {
        let clock = Arc::new(MockClock::starting_at(Timestamp::from_secs(1)));
        let mut p = Pipeline::with(DebugSpec::default(), false, clock.clone());
        let src = p.add(MemSrc { file: file.to_vec(), pull, pos: 0 });
        let demux = p.add(demux);
        p.set_element_pool_bytes(demux, 64 << 10, 16, 4 << 20);
        p.link(src.src(SrcPad(0)), demux.sink(TsDemux::IN)).unwrap();
        p.set_select_all(false);
        p.preroll().unwrap();
        let pad = p.select(demux, 0).unwrap();
        let seen = Seen::default();
        let sink = p.add(RecSink(Arc::clone(&seen)));
        p.link(demux.src(pad), sink.sink(SinkPad(0))).unwrap();
        let run = p.step(clock).unwrap();
        Play { control: p.control(), pipeline: p, run, demux, seen }
    }

    /// One pass of each group that is ready, false when none was.
    fn pass(&mut self) -> bool {
        self.run.service();
        let ready: Vec<usize> = (0..self.run.groups()).filter(|g| self.run.ready(*g)).collect();
        for group in &ready {
            self.run.pass(*group).unwrap();
        }
        !ready.is_empty()
    }

    fn until(&mut self, units: usize) {
        while self.seen.lock().unwrap().len() < units {
            assert!(self.pass(), "the run ends ahead of {units} units");
        }
    }

    /// Plays on to the end, the index then and what came since the last flush.
    fn end(mut self) -> (Arc<Index>, Vec<(Option<u64>, u32)>) {
        while self.pass() {}
        assert!((0..self.run.groups()).all(|g| self.run.outcome(g) == Some(Outcome::Exit)));
        self.run.finish().unwrap();
        let seen = self.seen.lock().unwrap().clone();
        (self.pipeline.index(self.demux).expect("published"), seen)
    }
}

fn times(index: &Index) -> Vec<u64> {
    index.entries.iter().map(|e| e.time_ns / S).collect()
}

/// A jump leaves the stretch it skipped unread, where the keyframe is unknown and a seek
/// estimated, until reading comes on to its end.
#[test]
fn the_stretch_a_seek_skipped_is_unread_until_it_is_read() {
    let file = film(60, 1);
    for pull in [false, true] {
        let mut play = Play::of(&file, TsDemux::new(file.clone()), pull);
        play.until(12);
        let byte = file.len() as u64 * 2 / 3;
        play.control.seek_bytes(Timestamp(40 * S), &[(ALL, byte, Timestamp(40 * S))]).unwrap();
        let (index, _) = play.end();

        let times = times(&index);
        let landed = times.iter().position(|&t| t >= 39).expect("a keyframe behind the seek");
        assert!(times[landed - 1] < 30, "pulled {pull}, {times:?}");
        assert_eq!(index.unread, [index.entries[landed].time_ns], "pulled {pull}");
        assert!(!index.complete);
        let target = Timestamp(35 * S);
        assert_eq!(index.keyframe(target), None, "pulled {pull}");
        let (to, at) = index.resolve(target).unwrap();
        assert_eq!(at, target);
        assert!(to.abs_diff(file.len() as u64 * 35 / 60) < 5_000, "pulled {pull}, {to}");
    }
}

#[test]
fn a_seek_back_into_the_stretch_read_on_to_its_end_leaves_none_unread() {
    let file = film(20, 1);
    let mut play = Play::of(&file, TsDemux::new(file.clone()), false);
    play.until(12);
    for secs in [15, 1] {
        let at = Timestamp(secs * S);
        play.control.seek_bytes(at, &[(ALL, file.len() as u64 * secs / 20, at)]).unwrap();
        play.pass();
        play.until(12);
    }
    let (index, _) = play.end();
    assert_eq!((times(&index), index.unread.len()), ((0..20).collect(), 0));
}

/// The index is out once the run has started, a seek ahead of that is asked again.
#[test]
fn a_seek_ahead_of_the_run_waits_for_the_index_it_starts_with() {
    let file = film(20, 1);
    let known = TsDemux::new(file.clone()).with_len(file.len() as u64).with_duration(20 * S);
    for (demux, seekable) in [(known, true), (TsDemux::new(file.clone()), false)] {
        let clock = Arc::new(MockClock::starting_at(Timestamp::from_secs(1)));
        let mut p = Pipeline::with(DebugSpec::default(), false, clock.clone());
        let src = p.add(MemSrc { file: file.clone(), pull: false, pos: 0 });
        let demux = p.add(demux);
        p.link(src.src(SrcPad(0)), demux.sink(TsDemux::IN)).unwrap();
        let pad = p.preroll().unwrap().srcs[0].pad;
        let sink = p.add(RecSink(Seen::default()));
        p.link(demux.src(pad), sink.sink(SinkPad(0))).unwrap();
        let control = p.control();
        let ask = || control.seek_when_ready(Timestamp(15 * S), SeekMode::Accurate);
        assert_eq!(ask(), None, "known {seekable}");
        let run = p.step(clock).unwrap();
        match ask() {
            Some(Ok(SeekPlan::Seek { .. })) => assert!(seekable),
            other => assert_eq!((other, seekable), (Some(Ok(SeekPlan::Unseekable)), false)),
        }
        drop(run);
    }
}

/// A run made again for a seek reads nothing ahead of it, and the tables are at the head of the
/// file alone. The passes made first leave the demuxer unread, asked for windows, or read.
#[test]
fn a_seek_ahead_of_the_first_read_lands_on_its_keyframe() {
    for (secs, to_ms) in [(60, 40_500), (3, 500), (3, 1_100)] {
        let file = film(secs, secs);
        for (pull, passes) in [(true, 0), (true, 1), (true, 2), (false, 0), (false, 1)] {
            let demux = TsDemux::new(file.clone()).with_len(file.len() as u64);
            let mut play = Play::of(&file, demux.with_duration(secs * S), pull);
            for _ in 0..passes {
                play.pass();
            }
            let to = Timestamp(to_ms * 1_000_000);
            let plan = play.control.seek_when_ready(to, SeekMode::Accurate);
            assert!(matches!(plan, Some(Ok(SeekPlan::Seek { .. }))), "{plan:?}");
            let (_, seen) = play.end();

            let floor = to_ms / 1000 * S;
            let case = format!("{secs} s to {to_ms} ms, pulled {pull}, behind {passes} passes");
            let lead = *seen.first().unwrap_or_else(|| panic!("nothing, {case}"));
            assert!(key(&lead), "{case}");
            // A pulled one ahead of it by the longest group it looks back for, a pushed one near.
            let lands = if pull { floor.saturating_sub(4 * S)..=floor } else { floor..=floor + S };
            assert!(lands.contains(&lead.0.unwrap()), "{lead:?}, {case}");
            assert_eq!(seen.last().unwrap().0, Some(secs * S - S / PICTURES_PER_S), "{case}");
        }
    }
}

/// The table, the other program's map and the program's own each a buffer apart, a seek behind
/// any of them.
#[test]
fn a_seek_ahead_of_the_map_of_its_program_takes_it_from_the_head() {
    let mut null = [0xFF; 188];
    null[..4].copy_from_slice(&[0x47, 0x1F, 0xFF, 0x10]);
    let mut ts = Ts::new();
    ts.section(0, &common::pat_section(1, 0, &[(2, 0x1001), (1, 0x1000)]));
    ts.out.extend_from_slice(&null.repeat(40));
    ts.section(0x1001, &common::pmt_section(2, 0, 0x200, &[], &[(0x02, 0x200, &[])]));
    ts.out.extend_from_slice(&null.repeat(40));
    ts.section(0x1000, &common::pmt_section(1, 0, VIDEO, &[], &[(0x02, VIDEO, &[])]));
    let mut file = ts.out;
    file.extend_from_slice(&film(20, 20)[2 * 188..]);
    for passes in 0..8 {
        let demux = TsDemux::new(file.clone()).with_len(file.len() as u64).program(1);
        let mut play = Play::of(&file, demux.with_duration(20 * S), false);
        for _ in 0..passes {
            play.pass();
        }
        let plan = play.control.seek_when_ready(Timestamp(10 * S), SeekMode::Accurate);
        assert!(matches!(plan, Some(Ok(SeekPlan::Seek { .. }))), "{plan:?}");
        let (_, seen) = play.end();
        let lead = seen.first().unwrap_or_else(|| panic!("nothing behind {passes} passes"));
        assert!(key(lead) && (9 * S..=11 * S).contains(&lead.0.unwrap()), "{lead:?}");
    }
}

type RateChannels = (Option<i64>, Option<i64>);

/// Keeps the rate and channels of each format it is told.
struct Formats(Arc<Mutex<Vec<RateChannels>>>);

impl Element for Formats {
    fn desc(&self) -> &'static ElementDesc {
        &SINK
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while inputs.pop().is_some() {}
        Ok(Flow::Ok)
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if let Event::FormatChange(format) = event {
            let int = |name: &str| match ctx.field_id(name).and_then(|id| format.get(id)) {
                Some(Value::Int(v)) => Some(v),
                _ => None,
            };
            self.0.lock().unwrap().push((int("rate"), int("channels")));
        }
        Ok(())
    }
}

/// The names of an ADTS format are the demuxer's own to offer, a sink of any format has none.
#[test]
fn a_sink_that_names_no_field_is_told_the_rate_and_channels_of_aac() {
    let mut ts = Ts::new();
    ts.section(0, &common::pat_section(1, 0, &[(1, 0x1000)]));
    ts.section(0x1000, &common::pmt_section(1, 0, 0x101, &[], &[(0x0F, 0x101, &[])]));
    // AAC LC at 48 kHz in stereo, 100 bytes a frame.
    let mut frame = [0x5A; 100];
    frame[..7].copy_from_slice(&[0xFF, 0xF1, 0x4C, 0x80, 0x0C, 0x9F, 0xFC]);
    for at in 0..50 {
        let stamp = Some(90_000 + at * 1_920);
        ts.pes(0x101, 0, &common::pes_bytes(0xC0, stamp, None, &frame, true));
    }
    let clock = Arc::new(MockClock::starting_at(Timestamp::from_secs(1)));
    let mut p = Pipeline::with(DebugSpec::default(), false, clock);
    let src = p.add(MemSrc { file: ts.out.clone(), pull: false, pos: 0 });
    let demux = p.add(TsDemux::new(ts.out));
    p.link(src.src(SrcPad(0)), demux.sink(TsDemux::IN)).unwrap();
    let pad = p.preroll().unwrap().srcs[0].pad;
    let formats = Arc::default();
    let sink = p.add(Formats(Arc::clone(&formats)));
    p.link(demux.src(pad), sink.sink(SinkPad(0))).unwrap();
    p.run().unwrap();
    while let Some(message) = p.bus().try_recv() {
        if let BusMessage::Warning { error, .. } = message {
            panic!("{error}");
        }
    }
    assert_eq!(formats.lock().unwrap().last(), Some(&(Some(48_000), Some(2))));
}
