//! Seeks in a film made here, pushed and pulled, and the index left behind them.

#![cfg(feature = "ts_demux")]
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // test fixtures and rig

#[path = "common/mpegts/mod.rs"]
mod common;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use common::{Fill, Ts};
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
use profluens_core::topology::Leave;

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
    read: Arc<AtomicU64>,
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
                self.read.fetch_add(n as u64, Ordering::Relaxed);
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
type Units = Vec<(Option<u64>, u32)>;
type Seen = Arc<Mutex<Units>>;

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
    src: ElementId,
    demux: ElementId,
    /// The sink of the track joined last.
    joined: Option<ElementId>,
    control: Arc<Control>,
    seen: Seen,
    read: Arc<AtomicU64>,
}

impl Play {
    fn of(file: &[u8], demux: TsDemux, pull: bool) -> Play {
        Play::with(file, demux, pull, 0, 16)
    }

    /// `stream` alone, handed on through a pool of `slots`.
    fn with(file: &[u8], demux: TsDemux, pull: bool, stream: u32, slots: u32) -> Play {
        let clock = Arc::new(MockClock::starting_at(Timestamp::from_secs(1)));
        let mut p = Pipeline::with(DebugSpec::default(), false, clock.clone());
        let read = Arc::default();
        let src = p.add(MemSrc { file: file.to_vec(), pull, pos: 0, read: Arc::clone(&read) });
        let demux = p.add(demux);
        p.set_element_pool_bytes(demux, 64 << 10, slots, 4 << 20);
        p.link(src.src(SrcPad(0)), demux.sink(TsDemux::IN)).unwrap();
        p.set_select_all(false);
        p.preroll().unwrap();
        let pad = p.select(demux, stream).unwrap();
        let seen = Seen::default();
        let sink = p.add(RecSink(Arc::clone(&seen)));
        p.link(demux.src(pad), sink.sink(SinkPad(0))).unwrap();
        let run = p.step(clock).unwrap();
        Play { control: p.control(), pipeline: p, run, src, demux, joined: None, seen, read }
    }

    /// Links `stream` with a restart at byte `planned.0`, that of `planned.1`, once the change
    /// before is through.
    fn join(&mut self, stream: u32, at: Timestamp, planned: (u64, Timestamp)) -> Seen {
        let [seen] = self.join_all([stream], at, planned);
        seen
    }

    fn join_all<const JOINED: usize>(
        &mut self,
        streams: [u32; JOINED],
        at: Timestamp,
        planned: (u64, Timestamp),
    ) -> [Seen; JOINED] {
        let (byte, time) = planned;
        while self.pipeline.changing() {
            self.pass();
        }
        let seen = streams.map(|stream| {
            let pad = self.pipeline.select(self.demux, stream).unwrap();
            let seen = Seen::default();
            let sink = self.pipeline.add(RecSink(Arc::clone(&seen)));
            self.pipeline.link(self.demux.src(pad), sink.sink(SinkPad(0))).unwrap();
            self.joined = Some(sink);
            seen
        });
        let targets = [(self.src, byte, time), (self.demux, byte, time)];
        self.pipeline.commit_at(at, &targets).unwrap();
        seen
    }

    /// Takes the track joined last out again.
    fn leave(&mut self) {
        while self.pipeline.changing() {
            self.pass();
        }
        self.pipeline.remove(self.joined.take().unwrap(), Leave::Cut).unwrap();
        self.pipeline.commit().unwrap();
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
    fn end(mut self) -> (Arc<Index>, Units) {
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
        let src = p.add(MemSrc { file: file.clone(), pull: false, pos: 0, read: Arc::default() });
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

/// A picture and a sound five times a second, a keyframe a second, in the units `at` with their
/// raw stamps. `None` puts the tables there.
fn stamped(units: impl Iterator<Item = Option<(u64, [u64; 2])>>) -> Vec<u8> {
    let rows = [(0x02, VIDEO, &[][..]), (0x03, SOUND, &[][..])];
    let mut ts = Ts::new();
    for unit in units {
        let Some((at, [shown, heard])) = unit else {
            ts.section(0, &common::pat_section(1, 0, &[(1, 0x1000)]));
            ts.section(0x1000, &common::pmt_section(1, 0, VIDEO, &[], &rows));
            continue;
        };
        let coding = if at % PICTURES_PER_S == 0 { 0x0F } else { 0x17 };
        let mut picture = vec![0, 0, 1, 0, 0, coding, 0xFF];
        picture.resize(900, 0x5A);
        ts.pes(VIDEO, 0, &common::pes_bytes(0xE0, Some(shown), None, &picture, false));
        ts.pes(SOUND, 0, &common::pes_bytes(0xC0, Some(heard), None, &[0x5A; 100], false));
    }
    ts.out
}

/// What a run of `file` puts out behind a seek to byte 0 or else to a time, made once `units`
/// pictures came.
fn behind(file: &[u8], pull: bool, units: usize, to: Option<Timestamp>) -> [Vec<f64>; 2] {
    let mut play = Play::of(file, known(file), pull);
    let sound = play.join(1, Timestamp::ZERO, (0, Timestamp::ZERO));
    play.until(units);
    match to {
        Some(to) => {
            let plan = play.control.seek_when_ready(to, SeekMode::Accurate);
            assert!(matches!(plan, Some(Ok(SeekPlan::Seek { .. }))), "{plan:?}");
        }
        None => {
            let start = [(ALL, 0, Timestamp::ZERO)];
            play.control.seek_bytes(Timestamp::ZERO, &start).unwrap();
        }
    }
    play.seen.lock().unwrap().clear();
    sound.lock().unwrap().clear();
    let (_, video) = play.end();
    let sound = seconds(&sound.lock().unwrap());
    [seconds(&video), sound]
}

/// The units of a film cut from a longer one lie ahead of its first tables. The head told their
/// streams, so the first read and one behind a seek give them all, the first of them at zero.
#[test]
fn units_ahead_of_the_map_come_in_the_first_read_and_behind_a_seek_to_the_start() {
    let at = |at: u64| Some((at, [900_000 + at * 18_000; 2]));
    let film = |tables| stamped((0..tables).map(at).chain([None]).chain((tables..80).map(at)));
    let whole: Vec<f64> = (0..80).map(|at| f64::from(at) / 5.0).collect();
    let file = film(2);
    for pull in [false, true] {
        let read = played_of(&file, pull);
        assert_eq!(read, [whole.clone(), whole.clone()], "read, pulled {pull}");
        for units in [1, 30] {
            assert_eq!(behind(&file, pull, units, None), read, "{units} read, pulled {pull}");
        }
        let late = film(80);
        let (_, video) = Play::of(&late, TsDemux::new(late.clone()), pull).end();
        assert_eq!(seconds(&video), whole, "tables at the end, pulled {pull}");
    }
    let (got, _) = sought(&file, Timestamp(3 * S));
    assert_eq!(got.map(|units| seconds(&units)), [whole.clone(), whole], "none read");
}

/// The first table leaves the program out, so what lies ahead on its PIDs is another's.
#[test]
fn units_of_a_program_gone_ahead_of_the_map_stay_out() {
    let at = |at: u64| Some((at, [900_000 + at * 18_000; 2]));
    let mut file = stamped((0..2).map(at).chain([None]).chain((2..80).map(at)));
    let mut other = Ts::new();
    other.section(0, &common::pat_section(1, 1, &[(2, 0x1001)]));
    other.out[3] |= 0x0F; // the counter ahead of the next table's
    file.splice(7 * 188..7 * 188, other.out);
    let whole: Vec<f64> = (0..78).map(|at| f64::from(at) / 5.0).collect();
    for pull in [false, true] {
        let read = played_of(&file, pull);
        assert_eq!(read, [whole[3..].to_vec(), whole.clone()], "pulled {pull}");
    }
}

/// A muxer took the mean of two stamps around the wrap for one between them, as in FFmpeg's
/// ticket 3179. The other track goes on, so the clock did not start over there.
#[test]
fn stray_stamps_of_one_track_leave_the_clock_as_it_was() {
    let wrap = 1u64 << 33;
    for (stray, late) in [([1 << 32, (1 << 32) - 6_051], 0), ([900_000_000; 2], 9_000)] {
        for (track, from) in [(0, 52), (0, 50), (1, 52)] {
            let at = |at: u64| {
                let mut raw = [0, late].map(|late| (wrap - 900_000 + at * 18_000 + late) % wrap);
                if let Some(&odd) = at.checked_sub(from).and_then(|odd| stray.get(odd as usize)) {
                    raw[track] = odd;
                }
                Some((at, raw))
            };
            let file = stamped([None].into_iter().chain((0..100).map(at)));
            for pull in [false, true] {
                let read = played_of(&file, pull);
                for (of, seen) in read.iter().enumerate() {
                    let off = if of == 1 { late as f64 / 90_000.0 } else { 0.0 };
                    let wrong = seen.iter().enumerate().find(|&(nth, seen)| {
                        let odd = of == track && (from as usize..from as usize + 2).contains(&nth);
                        !odd && (seen - nth as f64 / 5.0 - off).abs() > 1e-6
                    });
                    let case =
                        format!("{stray:?} on {track} from {from}, pulled {pull}, track {of}");
                    assert_eq!((seen.len(), wrong), (100, None), "{case}");
                }
                for units in [5, 95] {
                    let to = Some(Timestamp(16 * S));
                    let [video, sound] = behind(&file, pull, units, to);
                    let case =
                        format!("{stray:?} on {track} from {from}, pulled {pull}, {units} read");
                    assert!(read[0].ends_with(&video) && video[0] <= 16.0, "{case}, {video:?}");
                    assert!(read[1].ends_with(&sound), "{case}, {sound:?}");
                }
            }
        }
    }
}

/// The clock starts over with no mark, the sound lies half a second behind its pictures and comes
/// to it later, two units a picture. Read again it is on the time base it was on the first time.
#[test]
fn a_sound_that_comes_to_a_break_behind_the_pictures_keeps_its_time_when_read_again() {
    let rows = [(0x02, VIDEO, &[][..]), (0x03, SOUND, &[][..])];
    for (from, over) in [(1, 1_000), (1_000, 1)] {
        let raw =
            |tenth: u64| Some((if tenth < 300 { from } else { over }) * 90_000 + tenth * 9_000);
        let mut ts = common::start(&rows, VIDEO);
        for at in 3..400 {
            let coding = if at % PICTURES_PER_S == 0 { 0x0F } else { 0x17 };
            let mut picture = vec![0, 0, 1, 0, 0, coding, 0xFF];
            picture.resize(900, 0x5A);
            ts.pes(VIDEO, 0, &common::pes_bytes(0xE0, raw(at * 2), None, &picture, false));
            for heard in [raw(at * 2 - 5), raw(at * 2 - 4)] {
                ts.pes(SOUND, 0, &common::pes_bytes(0xC0, heard, None, &[0x5A; 100], false));
            }
        }
        for pull in [false, true] {
            let read = played_of(&ts.out, pull);
            for to in [5, 25] {
                let got = behind(&ts.out, pull, 200, Some(Timestamp(to * S)));
                for (track, (read, got)) in read.iter().zip(&got).enumerate() {
                    let ends = &read[read.len() - got.len()..];
                    let off = ends.iter().zip(got).map(|(read, got)| (read - got).abs());
                    let most = off.fold(0.0, f64::max);
                    let case = format!("clock {from} then {over}, pulled {pull}, to {to} s");
                    // the pictures up to where the sound comes to it may lie some tenths off
                    assert!(most < 1.0, "{case}, track {track} is {most} s off");
                }
            }
        }
    }
}

/// A film of 90 s in three parts whose clocks start at `parts` seconds, 5 pictures and 10 sounds a
/// second.
struct Apart {
    /// Where the parts begin, in hundredths of a second.
    begins: [i64; 3],
    parts: [u64; 3],
    /// How far a sound lies ahead of the picture of its time, in hundredths of a second.
    lead: i64,
    /// Whether the units of the pictures and of the sound say how long they are.
    lengths: [bool; 2],
    /// A PCR ahead of the first unit of each part marks the break.
    flagged: bool,
}

/// Where three parts of 30 s begin.
const THIRDS: [i64; 3] = [0, 3_000, 6_000];

impl Apart {
    fn film(&self) -> Vec<u8> {
        let rows = [(0x02, VIDEO, &[][..]), (0x03, SOUND, &[][..])];
        let mut ts = common::start(&rows, VIDEO);
        let mut part = 0;
        for place in (0..9_000).step_by(5) {
            let heard = place + self.lead;
            let shown = Some(place).filter(|at| at % 20 == 0);
            let heard = Some(heard).filter(|at| at % 10 == 0 && (0..9_000).contains(at));
            for (track, at) in [(0, shown), (1, heard)] {
                let Some(at) = at else { continue };
                let on = self.begins.iter().rposition(|begin| at >= *begin).unwrap();
                let raw = self.parts[on] * 90_000 + (at - self.begins[on]) as u64 * 900;
                if on > part {
                    part = on;
                    let pcr = Some((raw - 45_000) * 300);
                    let mark =
                        common::build_packet(VIDEO, false, 0, 0x80, pcr, &[], Fill::Adaptation);
                    ts.out.extend(if self.flagged { &mark[..] } else { &[] });
                }
                let (pid, id, size) = [(VIDEO, 0xE0, 900), (SOUND, 0xC0, 100)][track];
                let mut data = vec![0x5A; size];
                if track == 0 {
                    let coding = if at % 200 == 0 { 0x0F } else { 0x17 };
                    data[..7].copy_from_slice(&[0, 0, 1, 0, 0, coding, 0xFF]);
                }
                let long = self.lengths[track];
                ts.pes(pid, 0, &common::pes_bytes(id, Some(raw), None, &data, long));
            }
        }
        ts.out
    }

    /// How far a seek to `to_ms` made once `read` pictures came lies off the read from the start,
    /// at most, in seconds.
    fn off(&self, read: usize, to_ms: u64) -> f64 {
        let file = self.film();
        let whole = played_of(&file, true);
        let got = behind(&file, true, read, Some(Timestamp(to_ms * 1_000_000)));
        let mut most = 0.0;
        for (whole, got) in whole.iter().zip(&got) {
            assert!(!got.is_empty() && got.len() <= whole.len(), "{} units", got.len());
            let ends = &whole[whole.len() - got.len()..];
            most =
                ends.iter().zip(got).map(|(whole, got)| (whole - got).abs()).fold(most, f64::max);
        }
        most
    }
}

/// A sound begins right behind the mark of a break and is still on the clock before, a picture that
/// began ahead of it comes out later. What follows is on the clock of the picture.
#[test]
fn a_unit_behind_the_mark_of_a_break_and_ahead_of_it_leaves_no_time_base() {
    for parts in [[1, 1_000, 5_000], [5_000, 1_000, 1]] {
        let film = Apart { begins: THIRDS, parts, lead: -15, lengths: [false; 2], flagged: true };
        for to_ms in [45_300, 80_300] {
            for read in [2, 200, 440] {
                let off = film.off(read, to_ms);
                assert!(off < 0.5, "clocks {parts:?}, {read} read, to {to_ms} ms, {off} s off");
            }
        }
    }
}

/// The sound comes to each marked break half a second ahead of the pictures. A seek behind one not
/// read yet looks for its landing past the last pictures of the clock before.
#[test]
fn a_seek_past_a_break_the_pictures_come_to_late_keeps_the_time_behind_it() {
    for parts in [[1, 1_000, 5_000], [5_000, 1_000, 1]] {
        for sound in [false, true] {
            let film =
                Apart { begins: THIRDS, parts, lead: 50, lengths: [false, sound], flagged: true };
            for to_ms in [33_300, 51_200, 80_300] {
                let off = film.off(2, to_ms);
                assert!(off < 0.01, "clocks {parts:?}, {sound}, to {to_ms} ms, {off} s off");
            }
        }
    }
}

/// The same with half a second of another film between two parts of one, over before the pictures
/// come to it.
#[test]
fn a_seek_over_a_short_part_the_pictures_come_to_late_keeps_the_time_behind_it() {
    let begins = [0, 2_000, 2_050];
    for sound in [false, true] {
        let lengths = [false, sound];
        let film = Apart { begins, parts: [1, 900, 21], lead: 50, lengths, flagged: false };
        for to_ms in [19_900, 21_300] {
            let off = film.off(120, to_ms);
            assert!(off < 1.0, "{sound}, to {to_ms} ms, {off} s off");
        }
    }
}

/// The seek lands ahead of a break and once more further back for a keyframe. The pictures read
/// again are on the clock before the break, the sound went on to the one behind it.
#[test]
fn pictures_read_again_up_to_a_break_the_sound_is_past_stay_on_their_clock() {
    for parts in [[1, 1_000, 5_000], [5_000, 1_000, 1]] {
        let film = Apart { begins: THIRDS, parts, lead: 70, lengths: [false; 2], flagged: false };
        let off = film.off(200, 61_100);
        assert!(off < 1.0, "clocks {parts:?}, {off} s off");
    }
}

/// The sound comes to a break with no mark ahead of the pictures, so it jumps and is taken back by
/// each picture until they come to it. Read behind a seek or from the start it is as far ahead.
#[test]
fn a_track_ahead_of_the_others_at_a_break_keeps_its_time_behind_a_seek() {
    for parts in [[1, 1_000, 5_000], [5_000, 1_000, 1]] {
        for sound in [false, true] {
            let film =
                Apart { begins: THIRDS, parts, lead: 50, lengths: [false, sound], flagged: false };
            for (read, to_ms) in [(2, 33_300), (2, 80_300), (200, 80_300)] {
                let off = film.off(read, to_ms);
                let case = format!("clocks {parts:?}, {sound}, {read} read, to {to_ms} ms");
                // a sound more or less at the landing
                assert!(off < 0.11, "{case}, {off} s off");
            }
        }
    }
}

/// Units of a sound that come out where they end are stamped astray. The next is as it should be
/// and the pictures never left, so the clock ends as it was.
#[test]
fn stray_stamps_of_a_sound_with_a_length_leave_the_clock_as_it_was() {
    for (odd, astray) in [(1, 900), (2, 900), (5, 900), (1, 47_000)] {
        for lengths in [[false; 2], [false, true], [true; 2]] {
            let rows = [(0x02, VIDEO, &[][..]), (0x03, SOUND, &[][..])];
            let mut ts = common::start(&rows, VIDEO);
            for at in 0..400 {
                let raw = 1_000 * 90_000 + at * 9_000;
                if at % 2 == 0 {
                    let coding = if at % 10 == 0 { 0x0F } else { 0x17 };
                    let mut picture = vec![0, 0, 1, 0, 0, coding, 0xFF];
                    picture.resize(900, 0x5A);
                    let pes = common::pes_bytes(0xE0, Some(raw), None, &picture, lengths[0]);
                    ts.pes(VIDEO, 0, &pes);
                }
                let stray = (at % 100).checked_sub(50).filter(|nth| at > 100 && *nth < odd);
                let raw = stray.map_or(raw, |nth| astray * 90_000 + nth * 9_000);
                let pes = common::pes_bytes(0xC0, Some(raw), None, &[0x5A; 100], lengths[1]);
                ts.pes(SOUND, 0, &pes);
            }
            for pull in [false, true] {
                let case = format!("{odd} at {astray} s, lengths {lengths:?}, pulled {pull}");
                let read = played_of(&ts.out, pull);
                for (seen, every) in read.iter().zip([0.2, 0.1]) {
                    let off = |nth: usize| (seen[nth] - nth as f64 * every).abs();
                    assert!(off(seen.len() - 1) < 1e-6, "{case}, {} s off", off(seen.len() - 1));
                    let most = (0..seen.len()).map(off).fold(0.0, f64::max);
                    // beside the odd ones
                    assert!(most < 0.35, "{case}, {most} s off");
                }
                let [video, sound] = behind(&ts.out, pull, 190, Some(Timestamp(30 * S)));
                assert!(read[0].ends_with(&video) && read[1].ends_with(&sound), "{case}, sought");
            }
        }
    }
}

/// The last picture stamped as the first is no place to start for a time close to the start.
#[test]
fn a_seek_near_the_start_starts_at_the_keyframe_of_pictures_that_share_its_stamp() {
    let at = |at: u64| Some((at, [90_000 + at.saturating_sub(4) * 18_000; 2]));
    let file = stamped([None].into_iter().chain((0..100).map(at)));
    let read = played_of(&file, true);
    for tenths in [1, 5, 30] {
        let (got, _) = sought(&file, Timestamp(tenths * S / 10));
        assert_eq!(got.map(|units| seconds(&units)), read, "to {tenths} tenths");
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
    let src = p.add(MemSrc { file: ts.out.clone(), pull: false, pos: 0, read: Arc::default() });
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

const SOUND: u16 = 0x101;
const SECOND: u16 = 0x102;
const CAPTIONS: u16 = 0x103;

/// Pictures from 1 s on the file's clock, a unit of each sound behind every one.
struct Cut {
    pictures: u64,
    /// Seconds between keyframes.
    group: u64,
    /// The bytes of a picture.
    size: usize,
    /// The keyframes have a stamp.
    stamped: bool,
    /// The pictures the second sound lies behind.
    second: std::ops::Range<u64>,
    /// How many pictures a unit of sound lies ahead of the one it plays with.
    lead: u64,
    /// The picture the clock starts over at.
    restarts: Option<u64>,
    /// The PCR there says so.
    flagged: bool,
}

const MINUTE: Cut = Cut {
    pictures: 300,
    group: 1,
    size: 900,
    stamped: true,
    second: 0..300,
    lead: 0,
    restarts: None,
    flagged: false,
};

/// The streams are the video, a sound, a second one and captions with a unit at the start.
fn cut(cut: &Cut) -> Vec<u8> {
    let dvb = [0x59, 0x08, b'e', b'n', b'g', 0x10, 0x00, 0x01, 0x00, 0x01];
    let (sound, second) = ((0x03, SOUND, &[][..]), (0x03, SECOND, &[][..]));
    let rows = [(0x02, VIDEO, &[][..]), sound, second, (0x06, CAPTIONS, &dvb[..])];
    let mut ts = Ts::new();
    ts.section(0, &common::pat_section(1, 0, &[(1, 0x1000)]));
    ts.section(0x1000, &common::pmt_section(1, 0, VIDEO, &[], &rows));
    for at in 0..cut.pictures {
        if cut.flagged && Some(at) == cut.restarts {
            let pcr = Some(45_000 * 300);
            ts.out.extend(common::build_packet(VIDEO, false, 0, 0x80, pcr, &[], Fill::Adaptation));
        }
        let first = at % (cut.group * PICTURES_PER_S) == 0;
        let coding = if first { 0x0F } else { 0x17 };
        let mut picture = vec![0, 0, 1, 0, 0, coding, 0xFF];
        picture.resize(cut.size, 0x5A);
        let clocked = |at: u64| at - cut.restarts.filter(|from| at >= *from).unwrap_or(0);
        let stamp = Some(90_000 + clocked(at) * 90_000 / PICTURES_PER_S);
        let shown = stamp.filter(|_| cut.stamped || !first);
        ts.pes(VIDEO, 0, &common::pes_bytes(0xE0, shown, None, &picture, false));
        // A sound stored ahead is 50 ms off the pictures too.
        let off = if cut.lead > 0 { 4_500 } else { 0 };
        let heard = Some(90_000 + clocked(at + cut.lead) * 90_000 / PICTURES_PER_S + off);
        ts.pes(SOUND, 0, &common::pes_bytes(0xC0, heard, None, &[0x5A; 100], false));
        if cut.second.contains(&at) {
            ts.pes(SECOND, 0, &common::pes_bytes(0xC1, stamp, None, &[0x5A; 100], false));
        }
        if at == 0 {
            let caption = [0x20, 0x00, 0x0F, 0x10, 0x00, 0x01, 0x00, 0x00, 0xFF];
            ts.pes(CAPTIONS, 0, &common::pes_bytes(0xBD, stamp, None, &caption, true));
        }
    }
    ts.out
}

fn grouped_film(pictures: u64, group: u64) -> Vec<u8> {
    cut(&Cut { pictures, group, ..MINUTE })
}

/// The pictures and the sounds of a run of `file` sought ahead of its first read, and the bytes
/// read for them.
fn sought(file: &[u8], to: Timestamp) -> ([Units; 2], u64) {
    let demux = TsDemux::new(file[..4096].to_vec()).with_len(file.len() as u64);
    let mut play = Play::of(file, demux.with_duration(60 * S), true);
    let pad = play.pipeline.select(play.demux, 1).unwrap();
    let sound = Seen::default();
    let sink = play.pipeline.add(RecSink(Arc::clone(&sound)));
    play.pipeline.link(play.demux.src(pad), sink.sink(SinkPad(0))).unwrap();
    play.pipeline.commit().unwrap();
    play.pass();
    let plan = play.control.seek_when_ready(to, SeekMode::Accurate);
    assert!(matches!(plan, Some(Ok(SeekPlan::Seek { .. }))), "{plan:?}");
    let read = Arc::clone(&play.read);
    let (_, video) = play.end();
    let sound = sound.lock().unwrap().clone();
    ([video, sound], read.load(Ordering::Relaxed))
}

/// The random access flag is optional, a segmenter left it out on the IDRs inside its parts.
#[test]
fn an_idr_without_the_random_access_flag_goes_out_as_a_keyframe() {
    let mut ts = Ts::new();
    ts.section(0, &common::pat_section(1, 0, &[(1, 0x1000)]));
    ts.section(0x1000, &common::pmt_section(1, 0, VIDEO, &[], &[(0x1B, VIDEO, &[][..])]));
    for at in 0..50 {
        let mut picture = vec![0, 0, 0, 1, if at % 10 == 0 { 0x65 } else { 0x41 }, 0x88];
        picture.resize(900, 0x5A);
        let stamp = 90_000 + at * 90_000 / PICTURES_PER_S;
        ts.pes(VIDEO, 0, &common::pes_bytes(0xE0, Some(stamp), None, &picture, false));
    }
    let (_, video) = Play::of(&ts.out, TsDemux::new(ts.out.clone()), true).end();
    let keys: Vec<usize> = (0..video.len()).filter(|&at| key(&video[at])).collect();
    assert_eq!((video.len(), keys), (50, vec![0, 10, 20, 30, 40]));
}

/// Parts of `group` seconds one behind the other, the clock goes on and every counter starts over,
/// as a joined HLS download has them.
fn joined_parts(pictures: u64, group: u64) -> Vec<u8> {
    let mut file = grouped_film(pictures, group);
    let mut counters = [0u8; 1 << 13];
    let mut starts = 0;
    for packet in file.as_chunks_mut::<188>().0 {
        let pid = usize::from(packet[1] & 0x1F) << 8 | usize::from(packet[2]);
        let picture = packet[1] & 0x40 != 0 && pid == usize::from(VIDEO);
        if picture && starts % (group * PICTURES_PER_S) == 0 {
            counters = [0; 1 << 13];
        }
        starts += u64::from(picture);
        packet[3] = packet[3] & 0xF0 | counters[pid];
        counters[pid] = (counters[pid] + 1) & 0x0F;
    }
    file
}

/// The keyframe a seek waits for opens a part, so it brings a break beside the one owed for the
/// units dropped ahead of it. Charged twice, the pictures behind it went too.
#[test]
fn a_seek_in_parts_whose_counters_start_over_plays_every_picture_behind_the_keyframe() {
    for group in [1, 4, 8] {
        let file = joined_parts(300, group);
        for to_ms in [3_900, 9_800, 29_800, 45_100, 58_900] {
            let ([video, _], _) = sought(&file, Timestamp(to_ms * 1_000_000));
            let case = format!("{group} s a part to {to_ms} ms");
            let pictures = unbroken(&video).unwrap_or_else(|| panic!("a hole, {case}, {video:?}"));
            assert!(key(&video[0]) && *pictures.start() <= to_ms / 200, "{pictures:?}, {case}");
            assert_eq!(*pictures.end(), 299, "{case}");
        }
    }
}

/// The stamps in steps of a picture, `None` where one is missing, twice or out of order.
fn unbroken(units: &[(Option<u64>, u32)]) -> Option<std::ops::RangeInclusive<u64>> {
    let steps: Option<Vec<u64>> = units.iter().map(|u| Some(u.0? * PICTURES_PER_S / S)).collect();
    let steps = steps?;
    let whole = steps.windows(2).all(|pair| pair[1] == pair[0] + 1);
    whole.then_some(*steps.first()?..=*steps.last()?)
}

#[test]
fn a_seek_starts_at_a_keyframe_at_or_before_its_target_however_far_apart_they_are() {
    for group in [1, 4, 8, 15, 30] {
        let file = grouped_film(300, group);
        for to_ms in [0, 200, 3_900, 4_900, 7_800, 14_800, 29_800, 30_000, 45_100, 59_000, 59_900] {
            let ([video, sound], _) = sought(&file, Timestamp(to_ms * 1_000_000));
            let case = format!("{group} s apart to {to_ms} ms");
            let floor = to_ms / 1000 / group * group * PICTURES_PER_S;
            let pictures = unbroken(&video).unwrap_or_else(|| panic!("a hole, {case}, {video:?}"));
            assert!(key(&video[0]) && *pictures.start() <= floor, "{pictures:?}, {case}");
            assert_eq!(*pictures.end(), 299, "{case}");
            let sounds = unbroken(&sound).unwrap_or_else(|| panic!("a hole, {case}, {sound:?}"));
            assert!(*sounds.start() <= to_ms / 200 && *sounds.end() == 299, "{sounds:?}, {case}");
        }
    }
}

/// An opener that found no duration leaves none to estimate by.
#[test]
fn a_seek_back_in_a_film_of_unknown_length_starts_at_a_keyframe_read_before_it() {
    let file = grouped_film(300, 4);
    for (pull, to_ms) in [false, true].into_iter().flat_map(|p| [0, 5_300, 13_000].map(|t| (p, t)))
    {
        let demux = TsDemux::new(file[..4096].to_vec()).with_len(file.len() as u64);
        let mut play = Play::of(&file, demux, pull);
        play.until(to_ms as usize / 200 + 5);
        let plan = play.control.seek_when_ready(Timestamp(to_ms * 1_000_000), SeekMode::Accurate);
        let case = format!("pulled {pull} to {to_ms} ms");
        assert!(matches!(plan, Some(Ok(SeekPlan::Seek { .. }))), "{plan:?}, {case}");
        play.pass();
        let (_, video) = play.end();
        let pictures = unbroken(&video).unwrap_or_else(|| panic!("a hole, {case}, {video:?}"));
        assert!(key(&video[0]) && *pictures.start() <= to_ms / 200, "{pictures:?}, {case}");
        assert_eq!(*pictures.end(), 299, "{case}");
    }
}

#[test]
fn a_keyframe_that_is_the_last_picture_is_where_a_seek_to_it_starts() {
    let file = grouped_film(301, 15);
    let ([video, sound], _) = sought(&file, Timestamp(60 * S));
    assert_eq!(video.len(), 1);
    assert_eq!((video[0].0, key(&video[0])), (Some(60 * S), true));
    assert_eq!(sound.last().unwrap().0, Some(60 * S));
}

#[test]
fn a_seek_starts_at_a_keyframe_without_a_stamp_once() {
    let file = cut(&Cut { group: 4, stamped: false, ..MINUTE });
    let ([video, _], _) = sought(&file, Timestamp(30 * S));
    assert!(key(&video[0]));
    let stamps: Vec<u64> = video.iter().filter_map(|unit| unit.0).collect();
    assert_eq!(stamps[0], 28 * S + S / PICTURES_PER_S);
    assert!(stamps.is_sorted() && stamps.last() == Some(&(299 * S / PICTURES_PER_S)));
}

#[test]
fn a_seek_in_sound_alone_reads_on_from_its_landing_to_the_end_once() {
    let file = grouped_film(300, 1);
    let demux = TsDemux::new(file[..4096].to_vec()).with_len(file.len() as u64);
    let mut play = Play::with(&file, demux.with_duration(60 * S), true, 1, 16);
    play.pass();
    let plan = play.control.seek_when_ready(Timestamp(59 * S + S / 2), SeekMode::Accurate);
    assert!(matches!(plan, Some(Ok(SeekPlan::Seek { .. }))), "{plan:?}");
    let (_, sound) = play.end();
    assert_eq!(unbroken(&sound), Some(272..=299));
}

#[test]
fn a_film_with_no_keyframe_ahead_of_the_target_is_not_read_back_to_its_start() {
    let file = grouped_film(1200 * PICTURES_PER_S, 1200);
    let ([video, sound], read) = sought(&file, Timestamp(1100 * S));
    assert_eq!(video, []);
    assert_eq!(unbroken(&sound), Some(1095 * PICTURES_PER_S..=1200 * PICTURES_PER_S - 1));
    assert!(read < file.len() as u64 / 2, "{read} of {} bytes", file.len());
}

fn known(file: &[u8]) -> TsDemux {
    TsDemux::new(file[..4096].to_vec()).with_len(file.len() as u64).with_duration(60 * S)
}

/// A pulled run of `file` sought to `to`, `passes` later a sound joined with a restart at the byte
/// the seek was planned on. The video and the sound from the seek on, `None` where the video was
/// over before.
fn joined_behind_a_seek(file: &[u8], to: Timestamp, passes: usize) -> Option<[Units; 2]> {
    let mut play = Play::with(file, known(file), true, 0, 2);
    play.pass();
    let plan = play.control.seek_when_ready(to, SeekMode::Accurate);
    let Some(Ok(SeekPlan::Seek { to_byte, key, .. })) = plan else { panic!("{plan:?}") };
    play.seen.lock().unwrap().clear();
    for _ in 0..passes {
        play.pass();
    }
    let last = play.seen.lock().unwrap().last().and_then(|unit| unit.0);
    if last == Some(60 * S - S / PICTURES_PER_S) {
        return None;
    }
    let sound = play.join(1, to, (to_byte, key));
    let (_, video) = play.end();
    let sound = sound.lock().unwrap().clone();
    Some([video, sound])
}

#[test]
fn a_track_joined_behind_a_seek_leaves_it_its_keyframe_and_no_hole_in_the_pictures() {
    for (group, to_ms) in [(1, 40_500), (15, 44_800), (30, 59_800)] {
        let file = grouped_film(300, group);
        let to = Timestamp(to_ms * 1_000_000);
        let mut joined = 0;
        while let Some([video, sound]) = joined_behind_a_seek(&file, to, joined) {
            let case = format!("{group} s apart, joined behind {joined} passes");
            let pictures = unbroken(&video).unwrap_or_else(|| panic!("a hole, {case}, {video:?}"));
            let floor = to_ms / 1000 / group * group * PICTURES_PER_S;
            assert!(key(&video[0]) && *pictures.start() <= floor, "{pictures:?}, {case}");
            assert_eq!(*pictures.end(), 299, "{case}");
            let sounds = unbroken(&sound).unwrap_or_else(|| panic!("a hole, {case}, {sound:?}"));
            assert!(*sounds.start() <= to_ms / 200 && *sounds.end() == 299, "{sounds:?}, {case}");
            joined += 1;
        }
        assert!(joined > 20, "{joined} passes, {group} s apart");
    }
}

#[test]
fn a_seek_right_behind_a_joined_track_starts_at_its_own_keyframe() {
    let file = grouped_film(300, 8);
    for passes in 0..6 {
        let mut play = Play::with(&file, known(&file), true, 0, 2);
        play.until(20);
        let sound = play.join(1, Timestamp(3 * S), (0, Timestamp::ZERO));
        for _ in 0..passes {
            play.pass();
        }
        let plan = loop {
            match play.control.seek_when_ready(Timestamp(47 * S), SeekMode::Accurate) {
                Some(plan) => break plan,
                None => assert!(play.pass(), "no seek behind {passes} passes"),
            }
        };
        assert!(matches!(plan, Ok(SeekPlan::Seek { .. })), "{plan:?}");
        let (_, video) = play.end();
        let pictures = unbroken(&video).unwrap_or_else(|| panic!("a hole, {passes}, {video:?}"));
        assert!(key(&video[0]) && (100..=200).contains(pictures.start()), "{pictures:?}, {passes}");
        let sounds = unbroken(&sound.lock().unwrap()).expect("no hole");
        assert!((100..=235).contains(sounds.start()), "{sounds:?}, {passes}");
        assert_eq!((*pictures.end(), *sounds.end()), (299, 299), "{passes}");
    }
}

#[test]
fn a_video_that_joins_a_sound_starts_at_the_keyframe_before_the_position() {
    for (group, at_ms) in [(1, 12_500), (8, 23_800), (15, 59_800)] {
        let file = grouped_film(300, group);
        let mut play = Play::with(&file, known(&file), true, 1, 2);
        play.until(at_ms as usize / 200);
        let at = Timestamp(at_ms * 1_000_000);
        let index = play.pipeline.index(play.demux).expect("an index");
        let restart = index.resolve(at).expect("a restart");
        let [video, second] = play.join_all([0, 2], at, restart);
        let (_, sound) = play.end();
        let video = video.lock().unwrap().clone();
        let case = format!("{group} s apart at {at_ms} ms");
        let second = unbroken(&second.lock().unwrap()).expect("no hole");
        assert!(*second.start() <= at_ms / 200 && *second.end() == 299, "{second:?}, {case}");
        assert_eq!(unbroken(&sound), Some(0..=299), "{case}");
        let pictures = unbroken(&video).unwrap_or_else(|| panic!("a hole, {case}, {video:?}"));
        let floor = at_ms / 1000 / group * group * PICTURES_PER_S;
        assert!(key(&video[0]) && *pictures.start() <= floor, "{pictures:?}, {case}");
        assert_eq!(*pictures.end(), 299, "{case}");
    }
}

/// The byte and the time of the keyframe at `secs` in the index a run left.
fn entry(index: &Index, secs: u64) -> (u64, Timestamp) {
    let entry = index.keyframe(Timestamp(secs * S)).expect("a keyframe");
    assert_eq!(entry.time_ns, secs * S);
    (entry.byte, Timestamp(entry.time_ns))
}

fn index_of(file: &[u8]) -> Arc<Index> {
    Play::of(file, known(file), true).end().0
}

#[test]
fn two_tracks_joined_in_a_row_each_start_where_they_were_planned() {
    let file = grouped_film(300, 1);
    let index = index_of(&file);
    // An estimate may lie behind what it is for.
    let plan = |secs: u64, late: u64| match entry(&index, secs) {
        (byte, _) if late > 0 => (byte + late, Timestamp(secs * S + 1)),
        known => known,
    };
    let cases = [(3, 9, [0, 0]), (9, 3, [0, 0]), (3, 9, [30_000; 2]), (9, 3, [30_000; 2])];
    for (first, second, late) in cases.into_iter().chain([(3, 9, [30_000, 0])]) {
        for passes in 0..12 {
            let mut play = Play::with(&file, known(&file), true, 0, 2);
            play.until(60);
            let one = play.join(1, Timestamp(first * S), plan(first, late[0]));
            (0..passes).for_each(|_| _ = play.pass());
            let two = play.join(2, Timestamp(second * S), plan(second, late[1]));
            let (_, video) = play.end();
            let case = format!("{first} s, {passes} passes later {second} s, {late:?} late");
            assert_eq!(unbroken(&video), Some(0..=299), "{case}");
            for (seen, planned) in [(one, first), (two, second)] {
                let sounds = unbroken(&seen.lock().unwrap());
                let sounds = sounds.unwrap_or_else(|| panic!("a hole, {case}"));
                assert!(*sounds.start() <= planned * PICTURES_PER_S, "{sounds:?}, {case}");
                assert_eq!(*sounds.end(), 299, "{case}");
            }
        }
    }
}

#[test]
fn two_tracks_joined_behind_a_seek_leave_it_its_keyframe() {
    let file = grouped_film(300, 15);
    let to = Timestamp(44 * S + S / 2);
    for passes in 0..40 {
        let mut play = Play::with(&file, known(&file), true, 0, 2);
        play.pass();
        let plan = play.control.seek_when_ready(to, SeekMode::Accurate);
        let Some(Ok(SeekPlan::Seek { to_byte, key: at, .. })) = plan else { panic!("{plan:?}") };
        let sounds = if passes == 0 {
            play.join_all([1, 2], to, (to_byte, at))
        } else {
            [1, 2].map(|stream| {
                let seen = play.join(stream, to, (to_byte, at));
                (0..passes).for_each(|_| _ = play.pass());
                seen
            })
        };
        let (_, video) = play.end();
        let pictures = unbroken(&video).unwrap_or_else(|| panic!("a hole, {passes} passes"));
        assert!(key(&video[0]), "{passes} passes");
        assert_eq!(pictures, 150..=299, "{passes} passes");
        for seen in sounds {
            let sounds = unbroken(&seen.lock().unwrap()).expect("no hole");
            assert!(*sounds.start() <= 222 && *sounds.end() == 299, "{sounds:?}, {passes} passes");
        }
    }
}

#[test]
fn a_track_joined_ahead_of_a_known_seeks_first_unit_starts_no_later_than_the_seek() {
    let file = grouped_film(300, 1);
    let index = index_of(&file);
    for passes in 0..6 {
        let mut play = Play::with(&file, known(&file), true, 0, 2);
        play.until(100);
        let (byte, at) = entry(&index, 8);
        play.control.seek_bytes(at, &[(ALL, byte, at)]).unwrap();
        (0..passes).for_each(|_| _ = play.pass());
        let sound = play.join(1, Timestamp(12 * S), entry(&index, 12));
        let (_, video) = play.end();
        let pictures = unbroken(&video).unwrap_or_else(|| panic!("a hole, {passes} passes"));
        assert!(*pictures.start() <= 40 && *pictures.end() == 299, "{pictures:?}, {passes}");
        let sounds = unbroken(&sound.lock().unwrap()).expect("no hole");
        assert!(*sounds.start() <= 60 && *sounds.end() == 299, "{sounds:?}, {passes}");
    }
}

/// Where the sounds joined at 50 s start, planned at the keyframe there, with the video read to 52
/// s and stream `beside` linked, and the bytes the run reads over the file.
fn joined_beside(film: &Cut, beside: u32) -> (u64, u64) {
    let file = cut(film);
    let planned = entry(&index_of(&file), 50);
    let mut play = Play::with(&file, known(&file), true, 0, 2);
    let other = play.join(beside, Timestamp::ZERO, (0, Timestamp::ZERO));
    play.until(260);
    assert!(!other.lock().unwrap().is_empty());
    let at = Timestamp(50 * S);
    let joined: Vec<u32> = [1, 2].into_iter().filter(|stream| *stream != beside).collect();
    let sound = match joined[..] {
        [one, two] => play.join_all([one, two], at, planned)[0].clone(),
        _ => play.join(joined[0], at, planned),
    };
    let read = Arc::clone(&play.read);
    let _ = play.end();
    let sounds = unbroken(&sound.lock().unwrap()).expect("no hole");
    assert_eq!(*sounds.end(), 299);
    (*sounds.start(), read.load(Ordering::Relaxed) - file.len() as u64)
}

#[test]
fn a_track_that_gave_nothing_for_long_costs_a_joined_one_no_long_way_back() {
    let film = Cut { size: 60_000, ..MINUTE };
    let (from, over) = joined_beside(&film, 3);
    assert!(from == 250 && over < 1 << 20, "captions, {from}, {over} bytes");
    let (from, over) = joined_beside(&Cut { second: 0..10, ..film }, 2);
    assert!(from > 100 && over < 9 << 20, "a sound that ended, {from}, {over} bytes");
}

#[test]
fn a_sound_stored_ahead_of_its_pictures_joins_no_later_than_planned() {
    let file = cut(&Cut { lead: 3, ..MINUTE });
    let (byte, _) = entry(&index_of(&file), 9);
    let mut play = Play::with(&file, known(&file), true, 0, 2);
    play.until(60);
    let at = Timestamp(9 * S + 1);
    let sound = play.join(1, at, (byte, at));
    let (_, video) = play.end();
    assert_eq!(unbroken(&video), Some(0..=299));
    let sounds = unbroken(&sound.lock().unwrap()).expect("no hole");
    assert!(*sounds.start() <= 45 && *sounds.end() == 302, "{sounds:?}");
}

fn stamps(units: &Units) -> Vec<Option<u64>> {
    units.iter().map(|unit| unit.0).collect()
}

/// A sound joined far behind the pictures and taken out before the reader is back where they are,
/// or left in, moves none of their stamps, also where the clock starts over on the way.
#[test]
fn a_sound_joined_far_back_leaves_the_pictures_their_stamps() {
    let clocks = [None, Some(75), Some(120), Some(201), Some(202), Some(210)];
    for (restarts, flagged) in clocks.into_iter().flat_map(|at| [(at, false), (at, true)]) {
        let file = cut(&Cut { restarts, flagged, lead: 3, ..MINUTE });
        let (index, whole) = Play::of(&file, known(&file), true).end();
        let planned = entry(&index, 10);
        for passes in [None, Some(0), Some(1), Some(3), Some(6), Some(12)] {
            let case =
                format!("clock over at {restarts:?} {flagged}, taken out behind {passes:?} passes");
            let mut play = Play::with(&file, known(&file), true, 0, 2);
            play.until(200);
            let mut sound = play.join(1, Timestamp(10 * S), planned);
            if let Some(passes) = passes {
                (0..passes).for_each(|_| _ = play.pass());
                play.leave();
                // Again, with the reader far behind the pictures.
                sound = play.join(1, Timestamp(10 * S), planned);
                (0..passes).for_each(|_| _ = play.pass());
                play.leave();
            } else if restarts.is_some_and(|at| at > 200) {
                // The two read on together, the sound comes to the new clock first.
                continue;
            }
            let (_, video) = play.end();
            assert_eq!(stamps(&video), stamps(&whole), "{case}");
            let sounds = stamps(&sound.lock().unwrap());
            let ends = sounds.last() >= Some(&Some(60 * S));
            // The picture before a flagged start is timed on from the one before it.
            assert!(flagged || sounds.is_sorted(), "{sounds:?}, {case}");
            assert_eq!(ends, passes.is_none(), "{sounds:?}, {case}");
        }
    }
}

/// A keyframe at each of `shown` seconds and sound five times a second up to `heard`, each stored
/// where its time comes.
#[derive(Clone, Copy)]
struct Slides<'a> {
    shown: &'a [u64],
    heard: u64,
    /// The file's clock at the start.
    base: u64,
    /// The second the clock of its pictures and that of its sound jump at, and where to.
    jumps: [Option<(u64, u64)>; 2],
    /// The PCR says so where the pictures jump.
    flagged: bool,
}

const ONE_PICTURE: Slides<'_> =
    Slides { shown: &[0], heard: 45, base: 90_000, jumps: [None; 2], flagged: false };

fn slides(film: &Slides<'_>) -> Vec<u8> {
    let rows = [(0x02, VIDEO, &[][..]), (0x03, SOUND, &[][..])];
    let mut ts = common::start(&rows, VIDEO);
    for at in 0..=film.heard * PICTURES_PER_S {
        let [shown, heard] = film.jumps.map(|jump| {
            let jump = jump.filter(|(from, _)| at >= from * PICTURES_PER_S);
            let at =
                jump.map_or(at, |(from, to)| at - (from * PICTURES_PER_S) + to * PICTURES_PER_S);
            Some((film.base + at * 90_000 / PICTURES_PER_S) % (1 << 33))
        });
        if film.flagged && film.jumps[0].is_some_and(|(from, _)| at == from * PICTURES_PER_S) {
            let pcr = Some(45_000 * 300);
            ts.out.extend(common::build_packet(VIDEO, false, 0, 0x80, pcr, &[], Fill::Adaptation));
        }
        if at % PICTURES_PER_S == 0 && film.shown.contains(&(at / PICTURES_PER_S)) {
            let mut picture = vec![0, 0, 1, 0, 0, 0x0F, 0xFF];
            picture.resize(900, 0x5A);
            ts.pes(VIDEO, 0, &common::pes_bytes(0xE0, shown, None, &picture, false));
        }
        ts.pes(SOUND, 0, &common::pes_bytes(0xC0, heard, None, &[0x5A; 100], true));
    }
    ts.out
}

fn seconds(units: &Units) -> Vec<f64> {
    units.iter().map(|unit| unit.0.expect("stamped") as f64 / S as f64).collect()
}

/// The seconds the pictures and the sounds of a run of `film` are at.
fn played(film: &Slides<'_>, pull: bool) -> [Vec<f64>; 2] {
    played_of(&slides(film), pull)
}

fn played_of(file: &[u8], pull: bool) -> [Vec<f64>; 2] {
    let mut play = Play::of(file, known(file), pull);
    let sound = play.join(1, Timestamp::ZERO, (0, Timestamp::ZERO));
    let (_, video) = play.end();
    let sound = seconds(&sound.lock().unwrap());
    [seconds(&video), sound]
}

/// The last picture is handed out at the end of the file.
#[test]
fn a_picture_keeps_its_time_however_long_the_sound_goes_on_behind_it() {
    let wraps = (1 << 33) - 20 * 90_000;
    for (base, pull) in [(90_000, false), (90_000, true), (wraps, true)] {
        let film = |shown, heard| played(&Slides { shown, heard, base, ..ONE_PICTURE }, pull);
        let case = format!("clock from {base}, pulled {pull}");
        assert_eq!(film(&[0], 45)[0], [0.0], "{case}");
        assert_eq!(film(&[0, 1, 2, 3], 12)[0], [0.0, 1.0, 2.0, 3.0], "{case}");
        assert_eq!(film(&[0, 1, 2, 3], 14)[0], [0.0, 1.0, 2.0, 3.0], "{case}");
        assert_eq!(film(&[0, 1, 2, 3], 60)[0], [0.0, 1.0, 2.0, 3.0], "{case}");
        let [video, sound] = film(&[0, 12, 24, 36, 48, 60], 72);
        assert_eq!(video, [0.0, 12.0, 24.0, 36.0, 48.0, 60.0], "{case}");
        assert_eq!(sound, (0..=360).map(|at| at as f64 / 5.0).collect::<Vec<_>>(), "{case}");
    }
}

#[test]
fn a_seek_behind_the_last_picture_goes_back_to_it_and_leaves_it_its_time() {
    let film = |shown, heard| slides(&Slides { shown, heard, ..ONE_PICTURE });
    for (file, to, starts) in [
        (film(&[0, 1, 2, 3], 14), 13, 3),
        (film(&[0, 1, 2, 3], 60), 42, 3),
        (film(&[0, 12, 24, 36, 48, 60], 72), 71, 60),
        (film(&[0, 12, 24, 36, 48, 60], 72), 47, 36),
        // It lands 15 s ahead of the picture in the end.
        (film(&[0, 60], 100), 85, 60),
    ] {
        let ([video, sound], _) = sought(&file, Timestamp(to * S));
        assert_eq!(video[0].0, Some(starts * S), "sought to {to} s");
        assert!(unbroken(&sound).is_some(), "sought to {to} s, {sound:?}");
    }
}

/// The sound of `file` alone sought to 60 s.
fn sound_from_a_minute(file: &[u8]) -> Play {
    let demux = TsDemux::new(file[..4096].to_vec()).with_len(file.len() as u64);
    let mut play = Play::with(file, demux.with_duration(72 * S), true, 1, 2);
    play.pass();
    let plan = play.control.seek_when_ready(Timestamp(60 * S), SeekMode::Accurate);
    assert!(matches!(plan, Some(Ok(SeekPlan::Seek { .. }))), "{plan:?}");
    play
}

#[test]
fn a_picture_read_after_the_sound_far_behind_it_keeps_its_time() {
    let file = slides(&Slides { shown: &[0, 12, 24, 36, 48, 60], heard: 72, ..ONE_PICTURE });
    let mut play = sound_from_a_minute(&file);
    play.until(10);
    let video = play.join(0, Timestamp(14 * S), (file.len() as u64 / 5, Timestamp(14 * S)));
    play.end();
    assert_eq!(seconds(&video.lock().unwrap()), [0.0, 12.0, 24.0, 36.0, 48.0, 60.0], "joined");

    let mut play = sound_from_a_minute(&file);
    let video = play.join(0, Timestamp(60 * S), (file.len() as u64 / 6 * 5, Timestamp(60 * S)));
    play.until(10);
    let plan = play.control.seek_when_ready(Timestamp(14 * S), SeekMode::Accurate);
    assert!(matches!(plan, Some(Ok(SeekPlan::Seek { .. }))), "{plan:?}");
    play.end();
    assert_eq!(seconds(&video.lock().unwrap()), [0.0, 12.0, 24.0, 36.0, 48.0, 60.0], "sought");
}

/// The video joins the sound behind a clock that started over, read again from there or not.
#[test]
fn a_video_that_joins_behind_a_clock_break_is_on_the_clock_of_the_sound_there() {
    let shown: Vec<u64> = (0..40).step_by(4).collect();
    let jumps = [Some((20, 0)); 2];
    let file = slides(&Slides { shown: &shown, heard: 40, jumps, ..ONE_PICTURE });
    let joined: [(bool, &[f64]); 2] =
        [(false, &[27.8, 31.8, 35.8]), (true, &[23.8, 27.8, 31.8, 35.8])];
    for (again, at_seconds) in joined {
        let mut play = Play::with(&file, TsDemux::new(file[..4096].to_vec()), true, 1, 2);
        play.until(110);
        let (at, byte) = (Timestamp(22 * S), file.len() as u64 * 22 / 40);
        let video = match again {
            true => play.join(0, at, (byte, at)),
            false => {
                let pad = play.pipeline.select(play.demux, 0).unwrap();
                let video = Seen::default();
                let sink = play.pipeline.add(RecSink(Arc::clone(&video)));
                play.pipeline.link(play.demux.src(pad), sink.sink(SinkPad(0))).unwrap();
                play.pipeline.commit().unwrap();
                video
            }
        };
        play.end();
        let video = seconds(&video.lock().unwrap());
        assert_eq!(video, at_seconds, "read again {again}");
    }
}

/// A minute of pictures and a sound that pauses in between, its last unit from ahead of the pause
/// stored at the end of it, as ffmpeg does.
fn sound_held_over_a_pause([from, to]: [u64; 2]) -> Vec<u8> {
    let rows = [(0x02, VIDEO, &[][..]), (0x03, SOUND, &[][..])];
    let mut ts = common::start(&rows, VIDEO);
    let [from, to] = [from * PICTURES_PER_S, to * PICTURES_PER_S];
    for at in 0..60 * PICTURES_PER_S {
        let stamp = |at: u64| Some(90_000 + at * 90_000 / PICTURES_PER_S);
        let mut picture = vec![0, 0, 1, 0, 0, if at % 5 == 0 { 0x0F } else { 0x17 }, 0xFF];
        picture.resize(900, 0x5A);
        ts.pes(VIDEO, 0, &common::pes_bytes(0xE0, stamp(at), None, &picture, false));
        let mut sound =
            |at| ts.pes(SOUND, 0, &common::pes_bytes(0xC0, stamp(at), None, &[0x5A; 100], true));
        if at == to {
            sound(from - 1);
        }
        if at + 1 < from || at >= to {
            sound(at);
        }
    }
    ts.out
}

/// More than a step behind the pictures, on the clock all the same.
#[test]
fn a_sound_stored_at_the_end_of_a_long_pause_keeps_its_time() {
    let ticks = |span: std::ops::Range<u64>| span.map(|at| at as f64 / 5.0).collect::<Vec<_>>();
    for pause in [[5, 17], [5, 40]] {
        let file = sound_held_over_a_pause(pause);
        let sounds = [ticks(0..pause[0] * 5), ticks(pause[1] * 5..300)].concat();
        for pull in [false, true] {
            let mut play = Play::of(&file, known(&file), pull);
            let sound = play.join(1, Timestamp::ZERO, (0, Timestamp::ZERO));
            let (_, video) = play.end();
            assert_eq!(seconds(&video), ticks(0..300), "{pause:?}, pulled {pull}");
            assert_eq!(seconds(&sound.lock().unwrap()), sounds, "{pause:?}, pulled {pull}");
        }
        // into the pause, not read yet or read before
        for (read, to) in [(20, 12), (20, 15), (290, 12), (290, 15), (290, 2)] {
            let mut play = Play::with(&file, known(&file), true, 0, 2);
            let sound = play.join(1, Timestamp::ZERO, (0, Timestamp::ZERO));
            play.until(read);
            let plan = play.control.seek_when_ready(Timestamp(to * S), SeekMode::Accurate);
            assert!(matches!(plan, Some(Ok(SeekPlan::Seek { .. }))), "{plan:?}");
            play.seen.lock().unwrap().clear();
            sound.lock().unwrap().clear();
            let (_, video) = play.end();
            let case = format!("{pause:?}, sought to {to} behind {read}");
            let video = seconds(&video);
            assert!(video[0] <= to as f64, "{case}, from {}", video[0]);
            assert_eq!(video, ticks((video[0] * 5.0).round() as u64..300), "{case}");
            let sound = seconds(&sound.lock().unwrap());
            assert!(sounds.ends_with(&sound), "{case}, {:?}", &sound[..3]);
            assert!(sound.contains(&(pause[1] as f64)), "{case}");
        }
    }
}

/// The seconds pictures are stored at, the sound's end, the jumps, whether they are flagged and
/// where the pictures are played.
type Broken<'a> = (&'a [u64], u64, [(u64, u64); 2], bool, &'a [f64]);

/// A picture still held where the clock jumps was stored ahead of that.
#[test]
fn a_picture_held_across_a_clock_break_stays_on_the_clock_it_was_stored_by() {
    let slow: &[u64] = &[0, 12, 24, 36];
    let quick: &[u64] = &[0, 1, 2, 3, 4, 5, 6];
    let films: [Broken<'_>; 9] = [
        (&[0], 45, [(20, 0); 2], false, &[0.0]),
        (slow, 48, [(18, 0); 2], false, &[0.0, 12.0, 23.8, 35.8]),
        (slow, 48, [(12, 0); 2], false, &[0.0, 11.8, 23.8, 35.8]),
        (quick, 7, [(3, 90); 2], false, &[0.0, 1.0, 2.0, 2.8, 3.8, 4.8, 5.8]),
        (quick, 7, [(3, 0); 2], false, &[0.0, 1.0, 2.0, 2.8, 3.8, 4.8, 5.8]),
        (quick, 7, [(4, 91), (3, 90)], false, &[0.0, 1.0, 2.0, 3.0, 3.8, 4.8, 5.8]),
        (quick, 7, [(3, 90); 2], true, &[0.0, 1.0, 2.0, 2.8, 3.8, 4.8, 5.8]),
        (quick, 7, [(3, 0); 2], true, &[0.0, 1.0, 2.0, 2.8, 3.8, 4.8, 5.8]),
        (quick, 7, [(3, 8); 2], true, &[0.0, 1.0, 2.0, 2.8, 3.8, 4.8, 5.8]),
    ];
    for (shown, heard, jumps, flagged, at) in films {
        let film = Slides { shown, heard, jumps: jumps.map(Some), flagged, ..ONE_PICTURE };
        let [video, sound] = played(&film, true);
        assert_eq!(video, at, "{shown:?} with {jumps:?}, flagged {flagged}");
        assert!(sound.is_sorted(), "{sound:?} with {jumps:?}, flagged {flagged}");
        assert_eq!(sound.last(), Some(&(heard as f64 - 0.2)), "{jumps:?}, flagged {flagged}");
    }
}

/// The video leaves between the landing of its seek and the keyframe.
#[test]
fn a_video_that_leaves_ahead_of_its_keyframe_leaves_the_sound_to_play_once() {
    let file = grouped_film(300, 60);
    for passes in 0..45 {
        let mut play = Play::with(&file, known(&file), true, 1, 2);
        play.pass();
        let _video = play.join(0, Timestamp::ZERO, (0, Timestamp::ZERO));
        while play.pipeline.changing() {
            play.pass();
        }
        play.until(5);
        let plan = play.control.seek_when_ready(Timestamp(30 * S), SeekMode::Accurate);
        assert!(matches!(plan, Some(Ok(SeekPlan::Seek { .. }))), "{plan:?}");
        (0..passes).for_each(|_| _ = play.pass());
        play.leave();
        let (_, sound) = play.end();
        assert!(unbroken(&sound).is_some(), "{passes} passes, {:?}", stamps(&sound));
    }
}

/// No keyframe lies ahead of the target, so the video starts at the next one.
#[test]
fn a_seek_ahead_of_a_video_that_starts_late_starts_it_at_its_first_keyframe() {
    for to in [10, 30, 41, 50, 59] {
        let mut file = grouped_film(700, 4);
        let mut pictures = 0;
        for packet in file.chunks_mut(188) {
            if (u16::from(packet[1] & 0x1F) << 8 | u16::from(packet[2])) == VIDEO {
                pictures += u64::from(packet[1] & 0x40 != 0);
                if pictures <= 300 {
                    (packet[1], packet[2]) = (0x1F, 0xFF);
                }
            }
        }
        let ([video, sound], _) = sought(&file, Timestamp(to * S));
        assert!(unbroken(&sound).is_some(), "sought to {to} s");
        assert_eq!((video[0].0, key(&video[0])), (Some(60 * S), true), "sought to {to} s");
    }
}

/// A second seek while the first still looks for its keyframe, a sound joined right behind it.
#[test]
fn a_track_joined_behind_a_second_seek_starts_over_for_that_one() {
    let file = grouped_film(300, 8);
    let mut wrong = Vec::new();
    for (first, second) in [(55, 22), (22, 55)] {
        for (passes, between) in (0..20).flat_map(|passes| [0, 1, 2].map(|gap| (passes, gap))) {
            let mut play = Play::with(&file, known(&file), true, 0, 2);
            play.pass();
            let mut planned = (0, Timestamp::ZERO);
            for (to, behind) in [(first, passes), (second, between)] {
                let plan = play.control.seek_when_ready(Timestamp(to * S), SeekMode::Accurate);
                let Some(Ok(SeekPlan::Seek { to_byte, key, .. })) = plan else {
                    panic!("{plan:?}")
                };
                planned = (to_byte, key);
                (0..behind).for_each(|_| _ = play.pass());
            }
            let sound = play.join(1, Timestamp(second * S), planned);
            let (_, video) = play.end();
            let start = unbroken(&video).map(|pictures| *pictures.start());
            let floor = second / 8 * 8 * PICTURES_PER_S;
            // Two groups ahead at most, as far as it looks for one.
            if !start.is_some_and(|at| at <= floor && at + 80 >= floor) {
                let sounds = unbroken(&sound.lock().unwrap());
                wrong.push((first, second, passes, between, start, sounds));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}

/// Two videos in one program, the second joined where the first plays.
#[test]
fn a_second_video_that_joins_leaves_the_first_its_pictures_once() {
    let rows = [(0x02, VIDEO, &[][..]), (0x02, SECOND, &[][..])];
    let mut ts = Ts::new();
    ts.section(0, &common::pat_section(1, 0, &[(1, 0x1000)]));
    ts.section(0x1000, &common::pmt_section(1, 0, VIDEO, &[], &rows));
    for at in 0..300 {
        let coding = if at % (4 * PICTURES_PER_S) == 0 { 0x0F } else { 0x17 };
        let mut picture = vec![0, 0, 1, 0, 0, coding, 0xFF];
        picture.resize(900, 0x5A);
        let stamp = Some(90_000 + at * 90_000 / PICTURES_PER_S);
        for (pid, id) in [(VIDEO, 0xE0), (SECOND, 0xE1)] {
            ts.pes(pid, 0, &common::pes_bytes(id, stamp, None, &picture, false));
        }
    }
    let mut play = Play::with(&ts.out, known(&ts.out), true, 0, 2);
    play.until(113);
    let at = Timestamp(22_600 * 1_000_000);
    let planned =
        play.pipeline.index(play.demux).expect("an index").resolve(at).expect("a restart");
    let second = play.join(1, at, planned);
    let (_, first) = play.end();
    let second = second.lock().unwrap().clone();
    println!("second starts at {:?}", second[0]);
    assert_eq!(unbroken(&first), Some(0..=299), "{:?}", stamps(&first));
}

/// The map names a video no packet has, or one that is scrambled beside a sound in the clear.
#[test]
fn a_seek_beside_a_video_without_a_unit_reads_the_file_once_more_at_most() {
    for scrambled in [false, true] {
        let mut file = grouped_film(1500, 1);
        for packet in file.chunks_mut(188) {
            if (u16::from(packet[1] & 0x1F) << 8 | u16::from(packet[2])) == VIDEO {
                match scrambled {
                    true => packet[3] |= 0x80,
                    false => (packet[1], packet[2]) = (0x1F, 0xFF),
                }
            }
        }
        let ([video, sound], read) = sought(&file, Timestamp(30 * S));
        assert!(video.is_empty() && unbroken(&sound).is_some());
        // The bisection of one that has no packet reads the file too.
        let most = file.len() as u64 * 5 / 2;
        assert!(read < most, "{read} of {} bytes, scrambled {scrambled}", file.len());
    }
}

/// The sound of `file` played with its video linked beside it, the sink of that and what it saw.
fn beside(file: &[u8], secs: u64) -> (Play, Seen, ElementId) {
    let demux = TsDemux::new(file[..4096].to_vec()).with_len(file.len() as u64);
    let mut play = Play::with(file, demux.with_duration(secs * S), true, 1, 2);
    let pad = play.pipeline.select(play.demux, 0).unwrap();
    let video = Seen::default();
    let sink = play.pipeline.add(RecSink(Arc::clone(&video)));
    play.pipeline.link(play.demux.src(pad), sink.sink(SinkPad(0))).unwrap();
    play.pipeline.commit().unwrap();
    play.pass();
    (play, video, sink)
}

/// Sound from 0, pictures from 50 s on with a keyframe every 2 s.
#[test]
fn a_seek_more_than_40_s_in_and_ahead_of_the_first_picture_keeps_its_keyframe_and_the_sound() {
    let rows = [(0x02, VIDEO, &[][..]), (0x03, SOUND, &[][..])];
    let mut ts = common::start(&rows, VIDEO);
    for at in 0..100 * PICTURES_PER_S {
        let stamp = Some(90_000 + at * 90_000 / PICTURES_PER_S);
        if at >= 50 * PICTURES_PER_S {
            let mut picture = vec![0, 0, 1, 0, 0, if at % 10 == 0 { 0x0F } else { 0x17 }, 0xFF];
            picture.resize(900, 0x5A);
            ts.pes(VIDEO, 0, &common::pes_bytes(0xE0, stamp, None, &picture, false));
        }
        ts.pes(SOUND, 0, &common::pes_bytes(0xC0, stamp, None, &[0x5A; 100], true));
    }
    for to in [38, 45] {
        let (play, video, _) = beside(&ts.out, 100);
        let plan = play.control.seek_when_ready(Timestamp(to * S), SeekMode::Accurate);
        assert!(matches!(plan, Some(Ok(SeekPlan::Seek { .. }))), "{plan:?}");
        let (_, sound) = play.end();
        let video = video.lock().unwrap().clone();
        let got = (unbroken(&video), key(&video[0]), unbroken(&sound));
        assert_eq!(got, (Some(250..=499), true, Some(0..=499)), "to {to} s");
    }
}

/// Behind a seek still looking for its keyframe, one to a keyframe read before and a sound joined
/// in one go. The reader starts for the second seek.
#[test]
fn a_track_joined_behind_a_second_seek_starts_for_that_one() {
    let file = grouped_film(300, 2);
    let to = |ms: u64| Timestamp(ms * 1_000_000);
    for passes in 1..8 {
        let mut play = Play::with(&file, known(&file), true, 0, 2);
        play.pass();
        assert!(play.control.seek_when_ready(to(40_500), SeekMode::Accurate).unwrap().is_ok());
        play.pass();
        play.seen.lock().unwrap().clear();
        play.until(40);
        for (ms, passes) in [(10_500, passes), (42_500, 0)] {
            let plan = play.control.seek_when_ready(to(ms), SeekMode::Accurate);
            let Some(Ok(SeekPlan::Seek { to_byte, key, .. })) = plan else { panic!("{plan:?}") };
            (0..passes).for_each(|_| _ = play.pass());
            if ms == 42_500 {
                let _ = play.join(1, to(ms), (to_byte, key));
            }
        }
        let (_, video) = play.end();
        let pictures = unbroken(&video).expect("no hole");
        assert!((150..=210).contains(pictures.start()), "{pictures:?}, {passes} passes");
    }
}

#[test]
fn a_track_joined_behind_a_second_seek_leaves_it_its_own_keyframe() {
    for (group, first, then) in [(2, 53_800, 13_800), (30, 59_600, 29_800), (30, 5_000, 40_000)] {
        let file = grouped_film(300, group);
        let mut play = Play::with(&file, known(&file), true, 0, 2);
        play.pass();
        let mut planned = None;
        for (to, passes) in [(first, 3), (then, 0)] {
            let plan = play.control.seek_when_ready(Timestamp(to * 1_000_000), SeekMode::Accurate);
            let Some(Ok(SeekPlan::Seek { to_byte, key, .. })) = plan else { panic!("{plan:?}") };
            planned = Some((to_byte, key));
            (0..passes).for_each(|_| _ = play.pass());
        }
        let _ = play.join(1, Timestamp(then * 1_000_000), planned.unwrap());
        let (_, video) = play.end();
        let floor = then / 1000 / group * group * PICTURES_PER_S;
        let pictures = unbroken(&video).expect("no hole");
        let case = format!("{pictures:?} for {floor}, {group} s apart, {first} then {then} ms");
        let near = floor.saturating_sub(10 * PICTURES_PER_S)..=floor;
        assert!(near.contains(pictures.start()), "{case}");
    }
}

/// Neighbours no picture apart, a doubled stamp at a clock break aside.
fn holes(units: &[(Option<u64>, u32)]) -> Vec<(u64, u64)> {
    let at_ms: Vec<u64> = units.iter().map(|unit| unit.0.unwrap() / 1_000_000).collect();
    let whole = |pair: &[u64]| pair[1] == pair[0] || (198..=202).contains(&(pair[1] - pair[0]));
    let odd = |pair: &&[u64]| pair[1] < pair[0] || !whole(pair);
    at_ms.windows(2).filter(odd).map(|pair| (pair[0], pair[1])).collect()
}

/// The holes of a video, behind a break it waits for its next keyframe.
fn late(video: &[(Option<u64>, u32)], breaks: u64) -> Vec<(u64, u64)> {
    holes(video).into_iter().filter(|hole| hole.0 != breaks * 200 - 200).collect()
}

/// Two films one behind the other, the clock starts over in between.
fn two_films(first: u64, second: u64, group: u64) -> Vec<u8> {
    let mut file = grouped_film(first, group);
    file.extend(grouped_film(second, group));
    file
}

#[test]
fn a_seek_in_a_film_of_two_time_bases_plays_on_to_its_end_without_a_hole() {
    for (first, second) in [(400, 400), (150, 150), (100, 700)] {
        for group in [1, 4, 15] {
            let file = two_films(first, second, group);
            let secs = (first + second) / PICTURES_PER_S;
            // One further behind a break not read yet lands by the clock of the second part.
            for at in (0..secs.min((first + 150) / PICTURES_PER_S)).step_by(7) {
                let (play, video, _) = beside(&file, secs);
                let to = Timestamp(at * S + 700_000_000);
                let plan = play.control.seek_when_ready(to, SeekMode::Accurate);
                assert!(matches!(plan, Some(Ok(SeekPlan::Seek { .. }))), "{plan:?}");
                play.seen.lock().unwrap().clear();
                video.lock().unwrap().clear();
                let (_, sound) = play.end();
                let video = video.lock().unwrap().clone();
                let case = format!("{group} s apart, {first} and {second} pictures, to {at}.7");
                assert_eq!(holes(&sound), [], "{case}");
                assert_eq!(late(&video, first), [], "{case}");
                let ends = [&video, &sound].map(|units| units.last().and_then(|unit| unit.0));
                assert_eq!(ends[0], ends[1], "{case}");
            }
        }
    }
}

#[test]
fn a_video_that_joins_in_a_film_of_two_time_bases_starts_at_or_before_the_sound() {
    for (first, second) in [(150, 150), (100, 300)] {
        for group in [1, 8, 15] {
            let (file, count) = (two_films(first, second, group), first + second);
            for units in (20..count - 20).step_by(27) {
                let demux = TsDemux::new(file[..4096].to_vec()).with_len(file.len() as u64);
                let demux = demux.with_duration(count / PICTURES_PER_S * S);
                let mut play = Play::with(&file, demux, true, 1, 2);
                play.until(units as usize);
                let at = Timestamp(units * S / PICTURES_PER_S);
                let index = play.pipeline.index(play.demux).expect("an index");
                let video = play.join(0, at, index.resolve(at).expect("a restart"));
                let (_, sound) = play.end();
                let video = video.lock().unwrap().clone();
                let case = format!("{group} s apart, {first} and {second} pictures, at {units}");
                assert_eq!((sound.len() as u64, holes(&sound)), (count, vec![]), "{case}");
                assert_eq!(late(&video, first), [], "{case}");
                assert!(video[0].0.unwrap() <= at.0, "{:?}, {case}", video[0]);
            }
        }
    }
}

/// Two videos and a sound 5 units a second, the clock starts over at `raw` behind `parts[0]`
/// units, the second video's keyframes `off` units behind those of the first, no picture from
/// `shown` on. The sound has a length, so it is handed out ahead of the picture before it.
fn three(parts: [u64; 2], raw: u64, group: u64, off: u64, shown: u64) -> Vec<u8> {
    let rows = [(0x02, VIDEO, &[][..]), (0x02, SECOND, &[][..]), (0x03, SOUND, &[][..])];
    let mut ts = common::start(&rows, VIDEO);
    for at in 0..parts[0] + parts[1] {
        let clocked = if at < parts[0] { at } else { at - parts[0] + raw };
        let stamp = Some(90_000 + clocked * 90_000 / PICTURES_PER_S);
        for (pid, id, off) in [(VIDEO, 0xE0, 0), (SECOND, 0xE1, off)] {
            if at < shown {
                let first = at == 0 || at % group == off;
                let mut picture = vec![0, 0, 1, 0, 0, if first { 0x0F } else { 0x17 }, 0xFF];
                picture.resize(900, 0x5A);
                ts.pes(pid, 0, &common::pes_bytes(id, stamp, None, &picture, false));
            }
        }
        ts.pes(SOUND, 0, &common::pes_bytes(0xC0, stamp, None, &[0x5A; 100], true));
    }
    ts.out
}

fn of_length(file: &[u8], units: u64) -> TsDemux {
    let demux = TsDemux::new(file[..4096].to_vec()).with_len(file.len() as u64);
    demux.with_duration(units * S / PICTURES_PER_S)
}

/// The video joins where its last picture lies far behind.
#[test]
fn a_video_that_joins_behind_its_last_picture_leaves_the_sound_to_play_once() {
    let mut wrong = Vec::new();
    for (parts, group) in [([600, 0], 5), ([600, 0], 40), ([310, 290], 5), ([310, 290], 40)] {
        let file = three(parts, 0, group, 2, 323);
        let whole = Play::with(&file, of_length(&file, 600), true, 2, 16).end().1;
        for (units, slots) in [360, 420, 500, 540].into_iter().flat_map(|n| [(n, 2), (n, 16)]) {
            let mut play = Play::with(&file, of_length(&file, 600), true, 2, slots);
            // A flush publishes the index up to there.
            play.until(590);
            let back = play.control.seek_when_ready(Timestamp(58 * S), SeekMode::Accurate);
            assert!(matches!(back, Some(Ok(SeekPlan::Seek { .. }))), "{back:?}");
            play.pass();
            play.until(units - 290);
            let at = Timestamp(units as u64 * S / PICTURES_PER_S);
            let index = play.pipeline.index(play.demux).expect("an index");
            let video = play.join(0, at, index.resolve(at).expect("a restart"));
            let (_, sound) = play.end();
            let video = video.lock().unwrap().iter().filter_map(|u| u.0).max().map(|n| n / S);
            if !stamps(&whole).ends_with(&stamps(&sound)) {
                let last = sound.last().unwrap().0.unwrap() / S;
                wrong.push((parts, group, units, sound.len(), last, video));
            }
        }
    }
    assert!(wrong.is_empty(), "parts, group, joined at, sounds, last, picture: {wrong:?}");
}

/// As the film of two time bases above, its sound with a length as muxers write it.
#[test]
fn a_seek_behind_a_break_not_read_yet_plays_on_where_the_sound_has_a_length() {
    let mut wrong = Vec::new();
    for (first, second) in [(400, 400), (150, 150), (100, 700)] {
        for group in [5, 20, 75] {
            let count = first + second;
            let file = three([first, second], 0, group, 0, count);
            for at in (0..(count / 5).min((first + 150) / 5)).step_by(3) {
                let mut play = Play::with(&file, of_length(&file, count), true, 2, 2);
                let pad = play.pipeline.select(play.demux, 0).unwrap();
                let video = Seen::default();
                let sink = play.pipeline.add(RecSink(Arc::clone(&video)));
                play.pipeline.link(play.demux.src(pad), sink.sink(SinkPad(0))).unwrap();
                play.pipeline.commit().unwrap();
                play.pass();
                let to = Timestamp(at * S + 700_000_000);
                let plan = play.control.seek_when_ready(to, SeekMode::Accurate);
                assert!(matches!(plan, Some(Ok(SeekPlan::Seek { .. }))), "{plan:?}");
                play.seen.lock().unwrap().clear();
                video.lock().unwrap().clear();
                let (_, sound) = play.end();
                let video = video.lock().unwrap().clone();
                let ends = [&video, &sound].map(|u| u.last().and_then(|u| u.0).map(|n| n / S));
                let odd = (holes(&sound), holes(&video));
                if odd != (vec![], vec![]) || ends[0] != ends[1] {
                    wrong.push((first, second, group, at, odd, ends));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{} {wrong:?}", wrong.len());
}

/// A film of two parts, the clock of the second starts at `over` seconds, its pictures and sound
/// 5 a second, the first `heavy` s of the first with pictures of `size` bytes, the others of 900.
fn uneven_parts(secs: [u64; 2], over: u64, heavy: u64, size: usize) -> Vec<u8> {
    let rows = [(0x02, VIDEO, &[][..]), (0x03, SOUND, &[][..])];
    let mut ts = common::start(&rows, VIDEO);
    for (part, secs) in secs.into_iter().enumerate() {
        for at in 0..secs * PICTURES_PER_S {
            let raw = if part == 0 { at } else { at + over * PICTURES_PER_S };
            let stamp = Some(90_000 + raw * 90_000 / PICTURES_PER_S);
            let mut picture = vec![0, 0, 1, 0, 0, if at % 5 == 0 { 0x0F } else { 0x17 }, 0xFF];
            picture.resize(if part == 0 && at < heavy * PICTURES_PER_S { size } else { 900 }, 0x5A);
            ts.pes(VIDEO, 0, &common::pes_bytes(0xE0, stamp, None, &picture, false));
            ts.pes(SOUND, 0, &common::pes_bytes(0xC0, stamp, None, &[0x5A; 100], true));
        }
    }
    ts.out
}

/// The bytes of a part say little about the time where its rate varies.
#[test]
fn a_seek_back_ahead_of_a_clock_break_keeps_the_stamps_where_the_rate_varies() {
    let mut wrong = Vec::new();
    for (secs, over, heavy, size) in [
        ([60, 60], 30, 30, 2700),
        ([60, 60], 45, 45, 4000),
        ([60, 60], 0, 10, 20_000),
        ([15, 60], 0, 5, 6000),
        ([300, 60], 285, 270, 4000),
    ] {
        let file = uneven_parts(secs, over, heavy, size);
        let total = secs[0] + secs[1];
        let demux = || {
            let demux = TsDemux::new(file[..4096].to_vec()).with_len(file.len() as u64);
            demux.with_duration(total * S)
        };
        let (_, whole) = Play::of(&file, demux(), true).end();
        for to in (1..secs[0]).step_by(4) {
            let mut play = Play::with(&file, demux(), true, 0, 2);
            play.until(((secs[0] + 20) * PICTURES_PER_S) as usize);
            let plan = play.control.seek_when_ready(Timestamp(to * S), SeekMode::Accurate);
            assert!(matches!(plan, Some(Ok(SeekPlan::Seek { .. }))), "{plan:?}");
            play.pass();
            let (_, video) = play.end();
            let (video, whole) = (stamps(&video), stamps(&whole));
            if !whole.ends_with(&video) || video[0].unwrap() > to * S {
                let ends = (video[0].unwrap() / S, video.last().unwrap().unwrap() / S);
                wrong.push((secs, over, to, ends, video.len()));
            }
        }
    }
    assert!(wrong.is_empty(), "{} {wrong:?}", wrong.len());
}

/// The second video joins the first and is taken out before the reader went back for it.
#[test]
fn a_second_video_joined_and_taken_out_leaves_the_first_its_pictures_once() {
    let file = three([600, 0], 0, 20, 15, 600);
    let mut wrong = Vec::new();
    for units in [40, 47, 113, 230] {
        for (passes, then) in (0..4).flat_map(|n| [(n, false), (n, true)]) {
            let mut play = Play::with(&file, of_length(&file, 600), true, 0, 2);
            play.until(units);
            let at = Timestamp((units as u64 - 5) * S / PICTURES_PER_S);
            let index = play.pipeline.index(play.demux).expect("an index");
            let _second = play.join(1, at, index.resolve(at).expect("a restart"));
            (0..passes).for_each(|_| _ = play.pass());
            play.leave();
            if then {
                let index = play.pipeline.index(play.demux).expect("an index");
                let _sound = play.join(2, at, index.resolve(at).expect("a restart"));
            }
            let (_, first) = play.end();
            if unbroken(&first) != Some(0..=599) {
                wrong.push((units, passes, then, first.len()));
            }
        }
    }
    assert!(wrong.is_empty(), "units, passes, sound behind it, pictures: {wrong:?}");
}

/// Two videos of one program whose keyframes lie apart, both linked, sought.
#[test]
fn a_seek_of_two_videos_starts_the_second_at_the_keyframe_read_for_it() {
    let rows = [(0x02, VIDEO, &[][..]), (0x02, SECOND, &[][..])];
    let mut wrong = Vec::new();
    for (group, off) in [(15, 1), (15, 2), (8, 1)] {
        let mut ts = common::start(&rows, VIDEO);
        for at in 0..400 {
            let stamp = Some(90_000 + at * 90_000 / PICTURES_PER_S);
            for (pid, id, off) in [(VIDEO, 0xE0, 0), (SECOND, 0xE1, off)] {
                let first = at == 0 || at % (group * PICTURES_PER_S) == off * PICTURES_PER_S;
                let mut picture = vec![0, 0, 1, 0, 0, if first { 0x0F } else { 0x17 }, 0xFF];
                picture.resize(900, 0x5A);
                ts.pes(pid, 0, &common::pes_bytes(id, stamp, None, &picture, false));
            }
        }
        for to in [39, 43, 58] {
            let demux = TsDemux::new(ts.out[..4096].to_vec()).with_len(ts.out.len() as u64);
            let mut play = Play::with(&ts.out, demux.with_duration(80 * S), true, 0, 16);
            let pad = play.pipeline.select(play.demux, 1).unwrap();
            let second = Seen::default();
            let sink = play.pipeline.add(RecSink(Arc::clone(&second)));
            play.pipeline.link(play.demux.src(pad), sink.sink(SinkPad(0))).unwrap();
            play.pipeline.commit().unwrap();
            play.pass();
            let plan = play.control.seek_when_ready(Timestamp(to * S), SeekMode::Accurate);
            assert!(matches!(plan, Some(Ok(SeekPlan::Seek { .. }))), "{plan:?}");
            let (_, first) = play.end();
            let second = second.lock().unwrap().clone();
            let got = [&first, &second].map(|units| units.first().and_then(|u| u.0).map(|n| n / S));
            // A keyframe of the second at or before the target lies behind the landing.
            if got[1].is_none_or(|at| at > to) {
                wrong.push((group, off, to, got));
            }
        }
    }
    assert!(wrong.is_empty(), "group, offset, target, starts: {wrong:?}");
}

/// The sound played over a clock that jumps back, then the video linked and sought to just behind
/// that. The keyframe lies ahead of the break, its raw stamp near those read at the landing before.
#[test]
fn a_keyframe_found_further_back_ahead_of_a_clock_break_keeps_its_time() {
    let mut wrong = Vec::new();
    for raw in [0, 27, 50, 70] {
        let file = three([92, 284], raw, 75, 3, 376);
        let (_, whole) = Play::of(&file, of_length(&file, 376), true).end();
        for to_ms in (24_000..26_600).step_by(100) {
            let mut play = Play::with(&file, of_length(&file, 376), true, 2, 2);
            play.until(300);
            let at = Timestamp(55 * S);
            let index = play.pipeline.index(play.demux).expect("an index");
            let video = play.join(0, at, index.resolve(at).expect("a restart"));
            while play.pipeline.changing() {
                play.pass();
            }
            let to = Timestamp(to_ms * 1_000_000);
            let plan = play.control.seek_when_ready(to, SeekMode::Accurate);
            assert!(matches!(plan, Some(Ok(SeekPlan::Seek { .. }))), "{plan:?}");
            play.end();
            let video = video.lock().unwrap().clone();
            if !stamps(&whole).ends_with(&stamps(&video)) {
                wrong.push((raw, to_ms, seconds(&video)[..3].to_vec()));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}

/// The clock steps back by less than 10 s where it starts over, a seek lands behind that.
#[test]
fn a_seek_behind_a_small_step_back_of_the_clock_not_read_yet_never_goes_back() {
    let mut wrong = Vec::new();
    for back in [10, 15, 30, 45] {
        let file = three([104, 291], 104 - back, 150, 0, 395);
        for to_ms in (22_000..50_000).step_by(1_700) {
            let mut play = Play::with(&file, of_length(&file, 395), true, 0, 2);
            play.pass();
            let to = Timestamp(to_ms * 1_000_000);
            let plan = play.control.seek_when_ready(to, SeekMode::Accurate);
            assert!(matches!(plan, Some(Ok(SeekPlan::Seek { .. }))), "{plan:?}");
            play.pass();
            let (_, video) = play.end();
            let at = seconds(&video);
            if let Some(pair) = at.windows(2).find(|pair| pair[1] < pair[0]) {
                wrong.push((back, to_ms, pair.to_vec()));
            }
        }
    }
    assert!(wrong.is_empty(), "units back, target, step: {} {wrong:?}", wrong.len());
}

/// As the clock steps back by less than 10 s, a video joins with the reader right ahead of that.
#[test]
fn a_track_joined_right_ahead_of_a_small_step_back_of_the_clock_moves_no_stamp() {
    let mut wrong = Vec::new();
    for back in [20, 43] {
        let file = three([85, 115], 85 - back, 20, 0, 200);
        let whole = Play::with(&file, of_length(&file, 200), true, 2, 16).end().1;
        for (units, passes) in (60..90).flat_map(|units| [(units, 0), (units, 1)]) {
            let mut play = Play::with(&file, of_length(&file, 200), true, 2, 2);
            play.until(units);
            (0..passes).for_each(|_| _ = play.pass());
            let at = Timestamp((units as u64 - 10) * S / PICTURES_PER_S);
            let index = play.pipeline.index(play.demux).expect("an index");
            let _video = play.join(0, at, index.resolve(at).expect("a restart"));
            let (_, sound) = play.end();
            if stamps(&sound) != stamps(&whole) {
                let at = seconds(&sound);
                let step = at.windows(2).find(|pair| pair[1] < pair[0]).map(<[f64]>::to_vec);
                wrong.push((back, units, passes, step));
            }
        }
    }
    assert!(wrong.is_empty(), "units back, joined at, passes, step: {} {wrong:?}", wrong.len());
}

/// The last picture lies ahead of a clock break, the video joins behind that.
#[test]
fn the_last_picture_ahead_of_a_clock_break_keeps_its_time_where_the_video_joins_behind_it() {
    let mut wrong = Vec::new();
    for back in [0, 15, 60] {
        let (shown, first) = (251, 292);
        let file = three([first, 154], first - back, 5, 0, shown);
        let whole = Play::of(&file, of_length(&file, 446), true).end().1;
        for units in [300, 305, 315, 330] {
            let mut play = Play::with(&file, of_length(&file, 446), true, 2, 2);
            play.until(430);
            let to = Timestamp(49 * S);
            let plan = play.control.seek_when_ready(to, SeekMode::Accurate);
            assert!(matches!(plan, Some(Ok(SeekPlan::Seek { .. }))), "{plan:?}");
            play.pass();
            play.until(units - 245);
            let at = Timestamp(units as u64 * S / PICTURES_PER_S);
            let index = play.pipeline.index(play.demux).expect("an index");
            let video = play.join(0, at, index.resolve(at).expect("a restart"));
            play.end();
            let video = video.lock().unwrap().clone();
            if !stamps(&whole).ends_with(&stamps(&video)) {
                wrong.push((back, units, seconds(&video)));
            }
        }
    }
    assert!(wrong.is_empty(), "units back, joined at, pictures: {wrong:?}");
}

/// Removing a PID from the PMT or reassigning it to another stream type detaches the old track.
#[test]
fn a_pmt_pid_removal_or_codec_change_detaches_the_old_track() {
    let audio_pid = 0x101;
    let moved_video = 0x102;
    let mut picture = vec![0, 0, 1, 0xB3, 0x06, 0x00, 0x60, 0x13, 0xFF, 0xFF, 0xE0, 0x18];
    picture.extend_from_slice(&[0, 0, 1, 0xB5, 0x14, 0x8A, 0, 1, 0, 0]);
    picture.extend_from_slice(&[0, 0, 1, 0, 0, 0x0F, 0xFF]);
    picture.resize(picture.len() + 900, 0x5A);

    for direct_retype in [false, true] {
        let rows = [(0x02, VIDEO, &[][..]), (0x03, audio_pid, &[][..])];
        let mut stream = common::start(&rows, VIDEO);
        stream.pes(VIDEO, 0, &common::pes_bytes(0xE0, Some(90_000), None, &picture, false));
        stream.pes(audio_pid, 0, &common::pes_bytes(0xC0, Some(90_000), None, &[0x5A; 100], true));

        // Move video to a new PID to confirm later PMTs are applied.
        stream.section(
            0x1000,
            &common::pmt_section(
                1,
                1,
                moved_video,
                &[],
                &[(0x02, moved_video, &[]), (0x03, audio_pid, &[])],
            ),
        );
        for _ in 0..40 {
            stream.null();
        }
        stream.pes(moved_video, 0, &common::pes_bytes(0xE0, Some(180_000), None, &picture, false));

        if !direct_retype {
            stream.section(
                0x1000,
                &common::pmt_section(1, 2, moved_video, &[], &[(0x02, moved_video, &[])]),
            );
            for _ in 0..40 {
                stream.null();
            }
        }

        // Reuse the old audio PID as video.
        let version = if direct_retype { 2 } else { 3 };
        stream.section(
            0x1000,
            &common::pmt_section(
                1,
                version,
                moved_video,
                &[],
                &[(0x02, moved_video, &[]), (0x02, audio_pid, &[])],
            ),
        );
        for _ in 0..40 {
            stream.null();
        }
        stream.pes(audio_pid, 0, &common::pes_bytes(0xE1, Some(270_000), None, &picture, false));
        stream.pes(moved_video, 0, &common::pes_bytes(0xE0, Some(360_000), None, &picture, false));

        let file = stream.out;
        let demux = TsDemux::new(file.clone()).with_len(file.len() as u64).with_duration(4 * S);
        let mut play = Play::with(&file, demux, false, 0, 16);
        let pad = play.pipeline.select(play.demux, 1).unwrap();
        let audio_seen = Seen::default();
        let sink = play.pipeline.add(RecSink(Arc::clone(&audio_seen)));
        play.pipeline.link(play.demux.src(pad), sink.sink(SinkPad(0))).unwrap();
        play.pipeline.commit().unwrap();

        let (_, video) = play.end();
        let audio_seen = audio_seen.lock().unwrap().clone();
        let video_stamps = stamps(&video);
        for expected in [Some(0), Some(S), Some(3 * S)] {
            assert!(video_stamps.contains(&expected), "direct={direct_retype} {video_stamps:?}");
        }
        assert_eq!(stamps(&audio_seen), vec![Some(0)], "direct={direct_retype}");
    }
}

/// Seeking before any PES timestamp has been read anchors the first unit after the seek at the
/// seek target time rather than zero.
#[test]
fn a_seek_before_first_timestamp_lands_at_target_time() {
    let rows = [(0x02, VIDEO, &[][..])];
    let mut stream = Ts::new();
    stream.section(0, &common::pat_section(1, 0, &[(1, 0x1000)]));
    stream.section(0x1000, &common::pmt_section(1, 0, VIDEO, &[], &rows));
    for _ in 0..40 {
        stream.null();
    }
    let head = stream.out.clone();

    let mut picture = vec![0, 0, 1, 0, 0, 0x0F, 0xFF];
    picture.resize(900, 0x5A);
    stream.pes(VIDEO, 0, &common::pes_bytes(0xE0, Some(0), Some(0), &picture, false));
    for _ in 0..8 {
        stream.null();
    }

    let seek_byte = stream.out.len() as u64;
    stream.pes(
        VIDEO,
        0,
        &common::pes_bytes(0xE0, Some(5_400_000), Some(5_400_000), &picture, false),
    );
    let file = stream.out;

    let demux = TsDemux::new(head).with_len(file.len() as u64);
    let play = Play::of(&file, demux, false);
    let target = Timestamp(60 * S);
    play.control.seek_bytes(target, &[(ALL, seek_byte, target)]).unwrap();
    let (_, seen) = play.end();

    assert_eq!(seen.first().and_then(|unit| unit.0), Some(60 * S));
}

/// An ADTS header split across three PES packets survives until all seven header bytes arrive.
#[test]
fn adts_header_split_across_three_pes_packets_emits_frame() {
    struct RawPayloadSink(Arc<Mutex<Vec<Vec<u8>>>>);

    impl Element for RawPayloadSink {
        fn desc(&self) -> &'static ElementDesc {
            &SINK
        }

        fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
            while let Some(buf) = inputs.pop() {
                if !buf.flags.contains(BufferFlags::HEADER) {
                    let bytes = buf.memory.data()[..buf.memory.len()].to_vec();
                    self.0.lock().unwrap().push(bytes);
                }
            }
            Ok(Flow::Ok)
        }
    }

    let mut stream = Ts::new();
    stream.section(0, &common::pat_section(1, 0, &[(1, 0x1000)]));
    stream.section(0x1000, &common::pmt_section(1, 0, 0x101, &[], &[(0x0F, 0x101, &[])]));
    let pieces: [&[u8]; 3] = [&[0xFF], &[0xF1], &[0x50, 0x80, 0x01, 0x3F, 0xFC, 0x11, 0x22]];
    for piece in pieces {
        stream.pes(0x101, 0, &common::pes_bytes(0xC0, None, None, piece, true));
    }

    let clock = Arc::new(MockClock::starting_at(Timestamp::from_secs(1)));
    let mut pipeline = Pipeline::with(DebugSpec::default(), false, clock);
    let src = pipeline.add(MemSrc {
        file: stream.out.clone(),
        pull: false,
        pos: 0,
        read: Arc::default(),
    });
    let demux = pipeline.add(TsDemux::new(stream.out));
    pipeline.link(src.src(SrcPad(0)), demux.sink(TsDemux::IN)).unwrap();
    let pad = pipeline.preroll().unwrap().srcs[0].pad;
    let raw = Arc::default();
    let sink = pipeline.add(RawPayloadSink(Arc::clone(&raw)));
    pipeline.link(demux.src(pad), sink.sink(SinkPad(0))).unwrap();
    pipeline.run().unwrap();

    assert_eq!(raw.lock().unwrap().as_slice(), &[vec![0x11, 0x22]]);
}

/// Seeks over clocks that go on, wrap or break.
mod clocks {
    use super::*;

    /// Pictures of a stretch on one clock, the first `flagged` by a PCR with the indicator.
    #[derive(Clone, Copy)]
    struct Stretch {
        clock_s: u64,
        pictures: u64,
        every_ms: u64,
        group: u64,
        first_size: usize,
        size: usize,
        nulls: usize,
        flagged: bool,
        /// The PCR lies in the packet that picture starts in, else in one ahead.
        inside: bool,
        /// Pictures a unit of sound.
        sound_every: u64,
    }

    const PLAIN: Stretch = Stretch {
        clock_s: 1,
        pictures: 50,
        every_ms: 200,
        group: 5,
        first_size: 900,
        size: 900,
        nulls: 0,
        flagged: false,
        inside: false,
        sound_every: 1,
    };

    /// The film and the byte each stretch starts at. A sound behind each picture.
    fn joined(stretches: &[Stretch], sound: bool) -> (Vec<u8>, Vec<u64>) {
        let rows = [(0x02, VIDEO, &[][..]), (0x03, SOUND, &[][..])];
        let mut ts = Ts::new();
        ts.section(0, &common::pat_section(1, 0, &[(1, 0x1000)]));
        let rows = if sound { &rows[..] } else { &rows[..1] };
        ts.section(0x1000, &common::pmt_section(1, 0, VIDEO, &[], rows));
        ts.tail();
        let mut starts = Vec::new();
        for of in stretches {
            starts.push(ts.out.len() as u64);
            for at in 0..of.pictures {
                let ticks = of.clock_s * 90_000 + at * of.every_ms * 90;
                let pcr = Some((ticks - 45_000) * 300);
                if at == 0 && of.flagged && !of.inside {
                    ts.packet(VIDEO, false, 0x80, pcr, &[], Fill::Adaptation);
                }
                let coding = if at % of.group == 0 { 0x0F } else { 0x17 };
                let mut picture = vec![0, 0, 1, 0, 0, coding, 0xFF];
                picture.resize(if at == 0 { of.first_size } else { of.size }, 0x5A);
                let picture = common::pes_bytes(0xE0, Some(ticks), None, &picture, false);
                if at == 0 && of.flagged && of.inside {
                    ts.packet(VIDEO, true, 0x80, pcr, &picture[..100], Fill::Adaptation);
                    for chunk in picture[100..].chunks(184) {
                        ts.packet(VIDEO, false, 0, None, chunk, Fill::Adaptation);
                    }
                } else {
                    ts.pes(VIDEO, 0, &picture);
                }
                if sound && at % of.sound_every == of.sound_every - 1 {
                    let heard = &common::pes_bytes(0xC0, Some(ticks), None, &[0x5A; 100], true);
                    ts.pes(SOUND, 0, heard);
                }
                (0..of.nulls).for_each(|_| ts.null());
            }
        }
        (ts.out, starts)
    }

    fn linear(file: &[u8], stream: u32, pull: bool) -> Vec<Option<u64>> {
        stamps(&Play::with(file, known(file), pull, stream, 16).end().1)
    }

    fn seek(play: &mut Play, byte: u64, ns: u64) {
        let at = Timestamp(ns);
        play.control.seek_bytes(at, &[(ALL, byte, at)]).unwrap();
        flushed(play);
    }

    /// Until the sink cleared what it had at the flush.
    fn flushed(play: &mut Play) {
        const MARK: (Option<u64>, u32) = (None, u32::MAX);
        play.seen.lock().unwrap().insert(0, MARK);
        while play.seen.lock().unwrap().first() == Some(&MARK) {
            assert!(play.pass());
        }
    }

    #[track_caller]
    fn ends_as(got: &[Option<u64>], whole: &[Option<u64>]) {
        let want = &whole[whole.len().saturating_sub(got.len())..];
        let head = |of: &[Option<u64>]| {
            of.iter().take(4).map(|at| at.unwrap_or(0) as f64 / 1e9).collect::<Vec<_>>()
        };
        assert!(!got.is_empty(), "nothing came");
        let off = got.iter().zip(want).filter(|(got, want)| got != want).count();
        assert!(
            got == want,
            "{off} of {} units off, starts {:?} want {:?}",
            got.len(),
            head(got),
            head(want)
        );
    }

    /// The muxer gives presentation times only, a B picture comes behind the one after it. It is no
    /// break, so the film lasts as long as its stamps say.
    #[test]
    fn pictures_out_of_order_without_decode_times_keep_their_stamps() {
        let mut ts = Ts::new();
        ts.section(0, &common::pat_section(1, 0, &[(1, 0x1000)]));
        let rows = [(0x02, VIDEO, &[][..]), (0x03, SOUND, &[][..])];
        ts.section(0x1000, &common::pmt_section(1, 0, VIDEO, &[], &rows));
        ts.tail();
        let order = (0..40).flat_map(|group| [0, 2, 1].map(|at| group * 3 + at));
        let mut want = Vec::new();
        for (at, shown) in order.enumerate() {
            let (heard, seen) = (90_000 + at as u64 * 3_600, 90_000 + shown * 3_600);
            want.push(Some((seen - 90_000) * 100_000 / 9));
            let coding = if at % 12 == 0 { 0x0F } else { 0x17 };
            let mut picture = vec![0, 0, 1, 0, 0, coding, 0xFF];
            picture.resize(400, 0x5A);
            ts.pes(VIDEO, 0, &common::pes_bytes(0xE0, Some(seen), None, &picture, false));
            ts.pes(SOUND, 0, &common::pes_bytes(0xC0, Some(heard), None, &[0x5A; 100], true));
        }
        for pull in [false, true] {
            assert_eq!(linear(&ts.out, 0, pull), want, "pulled {pull}");
        }
    }

    /// One clock for 14.5 h with no break, more bytes a second in its second half. Pushed.
    #[test]
    fn a_pushed_seek_past_13_hours_of_one_clock_keeps_it() {
        let hours = |clock_s: u64, nulls: usize| Stretch {
            clock_s,
            pictures: 5220,
            size: 100,
            first_size: 100,
            every_ms: 5_000,
            group: 1,
            nulls,
            ..PLAIN
        };
        let (file, _) = joined(&[hours(1, 0), hours(1 + 26_100, 12)], false);
        let whole = linear(&file, 0, false);
        assert_eq!(whole.last(), Some(&Some(52_195 * S)), "one clock");
        let demux = TsDemux::new(file[..4096].to_vec())
            .with_len(file.len() as u64)
            .with_duration(52_200 * S);
        let mut play = Play::of(&file, demux, false);
        play.until(3);
        let plan = play.control.seek_when_ready(Timestamp(50_400 * S), SeekMode::Accurate);
        assert!(matches!(plan, Some(Ok(SeekPlan::Seek { .. }))), "{plan:?}");
        ends_as(&stamps(&play.end().1), &whole);
    }

    /// As above pulled, keyframes 20 s apart.
    #[test]
    fn a_pulled_seek_past_13_hours_of_one_clock_keeps_it() {
        let mut failed = Vec::new();
        for group in [1, 2, 4, 8] {
            let long = Stretch {
                pictures: 10_440,
                every_ms: 5_000,
                group,
                size: 100,
                first_size: 100,
                ..PLAIN
            };
            let (file, _) = joined(&[long], false);
            let whole = linear(&file, 0, true);
            let demux = TsDemux::new(file[..4096].to_vec())
                .with_len(file.len() as u64)
                .with_duration(52_200 * S);
            let mut play = Play::of(&file, demux, true);
            play.until(3);
            let plan = play.control.seek_when_ready(Timestamp(50_407 * S), SeekMode::Accurate);
            assert!(matches!(plan, Some(Ok(SeekPlan::Seek { .. }))), "{plan:?}");
            let got = stamps(&play.end().1);
            let want = &whole[whole.len() - got.len()..];
            if got != want {
                failed.push((group * 5, got[..3].to_vec(), want[..3].to_vec()));
            }
        }
        assert!(failed.is_empty(), "keyframe spacing, got and want {failed:?}");
    }

    /// A break read behind a seek ahead, then a sound joined with a restart ahead of that break.
    /// The pictures sought again behind the break are stamped as when first read.
    #[test]
    fn a_joined_track_keeps_a_break_read_behind_a_seek_ahead() {
        let part = |clock_s| Stretch { clock_s, flagged: true, ..PLAIN };
        let (file, starts) = joined(&[PLAIN, part(1_000), part(5_000)], true);
        let mut play = Play::with(&file, known(&file), false, 0, 16);
        play.until(3);
        seek(&mut play, starts[1], 10 * S);
        play.until(70);
        let first = stamps(&play.seen.lock().unwrap());
        // the sound joins 5 s ahead of the break at 20 s
        let restart = (starts[1] + (starts[2] - starts[1]) / 2, Timestamp(15 * S));
        let _sound = play.join(1, Timestamp(23 * S), restart);
        play.until(90);
        let again = starts[2] + (file.len() as u64 - starts[2]) / 2;
        seek(&mut play, again, 25 * S);
        let got = stamps(&play.end().1);
        // the picture at 20 s is the 50th behind the seek
        let base = first[50].unwrap();
        let whole: Vec<_> = (0..50).map(|at| Some(base + at * S / 5)).collect();
        ends_as(&got, &whole);
    }

    /// The head has no stamp, the first read is behind a seek ahead. The time base taken there
    /// holds up to the break.
    #[test]
    fn the_first_time_base_noted_behind_a_seek_survives_the_read_over_it() {
        let part = Stretch { clock_s: 1_000, flagged: true, ..PLAIN };
        let (file, starts) = joined(&[PLAIN, part], true);
        let whole = linear(&file, 0, false);
        let demux = || TsDemux::new(file[..10 * 188].to_vec()).with_len(file.len() as u64);
        let half = starts[0] + (starts[1] - starts[0]) / 2;
        let mut play = Play::of(&file, demux(), false);
        let at = Timestamp(5 * S);
        play.control.seek_bytes(at, &[(ALL, half, at)]).unwrap();
        play.until(3);
        seek(&mut play, 0, 0);
        play.until(60);
        let later = starts[0] + (starts[1] - starts[0]) * 7 / 10;
        seek(&mut play, later, 7 * S);
        ends_as(&stamps(&play.end().1), &whole);
    }

    /// Parts on the same stamps. A pulled seek early in the film may land in a later one, the
    /// read from the start then still stamps as it does alone.
    #[test]
    fn a_pulled_seek_onto_a_later_part_leaves_the_linear_read_its_stamps() {
        in_parts_alike(1, 5_100, false);
    }

    /// The same film sought ahead of the first read. A target within reach of the start plays from
    /// there, whatever the later parts hold.
    #[test]
    fn a_pulled_seek_near_the_start_ahead_of_the_first_read_starts_there() {
        for to_ms in [0, 2_000, 5_000] {
            in_parts_alike(0, to_ms, true);
        }
    }

    /// Once `ahead` pictures came a seek to `to_ms`, that `starts` the film if told so, then one to
    /// its start.
    #[track_caller]
    fn in_parts_alike(ahead: usize, to_ms: u64, starts: bool) {
        let (mut failed, mut ran) = (Vec::new(), 0);
        for parts in 2..12usize {
            for size in [900, 3_000, 9_000] {
                let part = Stretch { size, first_size: size, group: 25, ..PLAIN };
                let mut stretches = vec![Stretch { flagged: true, ..part }; parts];
                stretches[0].flagged = false;
                let (file, _) = joined(&stretches, false);
                let whole = linear(&file, 0, true);
                let mut play = Play::of(&file, known(&file), true);
                play.until(ahead);
                let to = Timestamp(to_ms * S / 1_000);
                play.control.seek_when_ready(to, SeekMode::Accurate).unwrap().unwrap();
                flushed(&mut play);
                while play.pass() && play.seen.lock().unwrap().len() < 120 {}
                let sought = stamps(&play.seen.lock().unwrap());
                if starts && !whole.starts_with(&sought) {
                    failed.push((parts, size, sought.first().copied(), sought.len(), None, None));
                }
                if (0..play.run.groups()).all(|g| play.run.outcome(g) == Some(Outcome::Exit)) {
                    continue;
                }
                play.control.seek_when_ready(Timestamp::ZERO, SeekMode::Accurate).unwrap().unwrap();
                flushed(&mut play);
                let got = stamps(&play.end().1);
                ran += 1;
                if got != whole {
                    let off = got.iter().zip(&whole).position(|(got, want)| got != want);
                    let around = off.map(|at| (got[at.saturating_sub(1)], got[at], whole[at]));
                    let case = (parts, size, sought.first().copied(), got.len(), off, around);
                    failed.push(case);
                }
            }
        }
        assert!(failed.is_empty(), "{} of {ran} off, {:?}", failed.len(), failed.first());
    }

    /// The sound sought back to a break read before, 100 KB pictures lie between it and the first
    /// one there. It is stamped as when it was read beside the pictures.
    #[test]
    fn a_sound_far_behind_a_break_takes_the_base_read_there() {
        for size in [900, 100_000] {
            let all = Stretch { size, first_size: size, sound_every: 5, ..PLAIN };
            let part = Stretch { clock_s: 1_000, flagged: true, ..all };
            let (file, starts) = joined(&[all, part], true);
            // ten sounds a part, sought to right at the break or read on over it
            for (byte, ns) in [(starts[1], 12 * S), (starts[1] / 2, 5 * S)] {
                let mut play = Play::with(&file, known(&file), false, 1, 16);
                play.until(3);
                let _video = play.join(0, Timestamp::ZERO, (0, Timestamp::ZERO));
                play.until(16);
                let read = stamps(&play.seen.lock().unwrap());
                play.leave();
                seek(&mut play, byte, ns);
                let got = stamps(&play.end().1);
                let from = 20 - got.len();
                assert_eq!(got[..15 - from], read[from..15], "{size} bytes a picture, from {byte}");
            }
        }
    }

    /// Sought ahead over a break and read on over the next, then sought to right behind that. The
    /// index out lags behind the keyframe read there, the seek starts at that one and its time.
    #[test]
    fn a_seek_to_a_keyframe_right_at_a_break_read_ahead_keeps_its_time() {
        let part = |clock_s| Stretch { clock_s, flagged: true, inside: true, ..PLAIN };
        let (file, _) = joined(&[PLAIN, part(1_000), part(5_000), part(9_000)], true);
        let whole = linear(&file, 0, true);
        for read in (50..90).step_by(4) {
            let mut play = Play::with(&file, known(&file), true, 0, 2);
            play.until(1);
            for (units, to) in [(1, 12 * S), (read, 19_900_000_000)] {
                play.until(units);
                play.control.seek_when_ready(Timestamp(to), SeekMode::Accurate).unwrap().unwrap();
                flushed(&mut play);
            }
            ends_as(&stamps(&play.end().1), &whole);
        }
    }

    /// No keyframe lies between the first landing and the target right ahead of a break, so the
    /// seek lands again further back and reads over the break from there.
    #[test]
    fn a_break_right_behind_a_landing_that_missed_is_still_seen() {
        for clock_s in [1, 9_000] {
            for sound in [false, true] {
                let first = Stretch { clock_s: 7_000, pictures: 350, group: 50, ..PLAIN };
                let (file, _) = joined(&[first, Stretch { clock_s, ..PLAIN }], sound);
                let whole = linear(&file, 0, true);
                for to_ms in [69_700, 69_740, 69_800] {
                    let mut play = Play::of(&file, known(&file), true);
                    play.until(1);
                    let to = Timestamp(to_ms * S / 1_000);
                    play.control.seek_when_ready(to, SeekMode::Accurate).unwrap().unwrap();
                    flushed(&mut play);
                    ends_as(&stamps(&play.end().1), &whole);
                }
            }
        }
    }

    /// A film of `parts`, the seconds of each and where its clock starts. The breaks are marked in
    /// a packet of their own, in that of the picture there or not at all.
    fn spliced(parts: &[(u64, u64)], mark: usize, size: usize, group: u64) -> Vec<u8> {
        let part = |(at, &(secs, clock_s)): (usize, &(u64, u64))| Stretch {
            clock_s,
            pictures: secs * PICTURES_PER_S,
            // the rate of every other part is another one
            size: size * (1 + at % 2),
            first_size: size,
            group,
            flagged: at > 0 && mark > 0,
            inside: mark == 2,
            ..PLAIN
        };
        joined(&parts.iter().enumerate().map(part).collect::<Vec<_>>(), true).0
    }

    /// Sought ahead of all but the first picture, played on, then sought to the start.
    #[track_caller]
    fn sought_as_read(file: &[u8], whole: &[Option<u64>], to: Timestamp, case: &str) {
        let mut play = Play::of(file, known(file), true);
        play.until(1);
        play.control.seek_when_ready(to, SeekMode::Accurate).unwrap().unwrap();
        flushed(&mut play);
        while play.seen.lock().unwrap().len() < 20 && play.pass() {}
        if let Some(Ok(_)) = play.control.seek_when_ready(Timestamp::ZERO, SeekMode::Accurate) {
            flushed(&mut play);
            assert_eq!(stamps(&play.end().1), whole, "{case}, then from the start");
        }
        let mut play = Play::of(file, known(file), true);
        play.until(1);
        play.control.seek_when_ready(to, SeekMode::Accurate).unwrap().unwrap();
        flushed(&mut play);
        let got = stamps(&play.end().1);
        let starts = got.first().map(|at| at.unwrap());
        assert!(starts.is_some_and(|at| at <= to.0), "{case} starts at {starts:?}");
        // a few seconds ahead for the keyframe, or on from the last unit of a part
        assert!(starts.is_some_and(|at| at + 17 * S >= to.0), "{case} starts at {starts:?}");
        assert!(whole.ends_with(&got), "{case} starts at {starts:?}, stamped unlike the read");
    }

    /// The parts behind the first are not read. Whatever their clocks say, a seek into them plays
    /// what the read on from the start has at that time.
    #[test]
    fn a_pulled_seek_past_clock_breaks_not_read_yet_plays_as_the_read_did() {
        let films: [(&str, &[(u64, u64)]); 7] = [
            ("alike", &[(60, 1), (60, 1)]),
            ("alike and short", &[(10, 1); 12]),
            ("on", &[(40, 1), (40, 1_000), (40, 5_000)]),
            ("back to the start", &[(60, 1_000), (60, 1)]),
            ("back by a part of it", &[(60, 100), (60, 130)]),
            ("on by a part of it", &[(60, 1), (60, 90)]),
            ("on and back", &[(40, 500), (30, 100), (50, 3_000), (40, 100)]),
        ];
        for (what, parts) in films {
            for (mark, size) in [(0, 900), (1, 9_000), (2, 9_000), (0, 20_000)] {
                let file = spliced(parts, mark, size, 10);
                let whole = linear(&file, 0, true);
                let secs: u64 = parts.iter().map(|part| part.0).sum();
                for to in (6..secs - 2).step_by(27) {
                    let case = format!("{what}, mark {mark}, {size} bytes a picture, to {to} s");
                    sought_as_read(&file, &whole, Timestamp(to * S), &case);
                }
            }
        }
    }

    /// The video joins a sound at any point of a pulled seek over breaks not read yet. Both start
    /// for the seek and play as the read did.
    #[test]
    fn a_video_that_joins_amid_a_seek_over_clock_breaks_plays_as_the_read_did() {
        let films =
            [("on", [(30, 1), (30, 1_000), (20, 5_000)]), ("alike", [(30, 1), (30, 1), (20, 1)])];
        for (what, parts) in films {
            let file = spliced(&parts, 1, 9_000, 10);
            let (video, sound) = (linear(&file, 0, true), linear(&file, 1, true));
            for passes in 0..24 {
                let mut play = Play::with(&file, of_length(&file, 400), true, 1, 16);
                play.until(1);
                let to = Timestamp(70_300_000_000);
                let plan = play.control.seek_when_ready(to, SeekMode::Accurate);
                let Some(Ok(SeekPlan::Seek { to_byte, key, .. })) = plan else {
                    panic!("{plan:?}")
                };
                play.seen.lock().unwrap().clear();
                (0..passes).for_each(|_| _ = play.pass());
                let joined = play.join(0, to, (to_byte, key));
                let heard = stamps(&play.end().1);
                let shown = stamps(&joined.lock().unwrap());
                for (whole, got) in [(&video, shown), (&sound, heard)] {
                    let starts = got.first().map(|at| at.unwrap() / S);
                    let case = format!("{what}, {passes} passes, starts at {starts:?} s");
                    assert!(starts.is_some() && whole.ends_with(&got), "{case}");
                }
            }
        }
    }

    /// The read over a break starts at one noted on the way, or the seek lands at one. That is
    /// marked in the very packet read first.
    #[test]
    fn a_read_from_the_start_of_a_part_read_over_keeps_its_time() {
        for size in [900, 9_000] {
            let file = spliced(&[(10, 1); 12], 2, size, 10);
            let whole = linear(&file, 0, true);
            // 29.4 s is where the fourth part starts, 5 s ahead of the first of these
            for to_ms in [34_400, 91_000] {
                let case = format!("{size} bytes a picture, to {to_ms} ms");
                sought_as_read(&file, &whole, Timestamp(to_ms * S / 1_000), &case);
            }
        }
    }

    /// A track joined ahead of the first unit restarts the read at 0. All of it is read on from
    /// the start, so a rewind and a seek behind the break after it stamp as that read did.
    #[test]
    fn a_track_joined_ahead_of_the_first_unit_leaves_the_read_contiguous() {
        let part = Stretch { clock_s: 1_000, flagged: true, ..PLAIN };
        let (file, starts) = joined(&[PLAIN, part], true);
        let mut play = Play::with(&file, known(&file), false, 0, 16);
        play.join(1, Timestamp::ZERO, (0, Timestamp::ZERO));
        play.until(90);
        let read = stamps(&play.seen.lock().unwrap());
        seek(&mut play, 0, 0);
        play.until(3);
        seek(&mut play, starts[1] + (file.len() as u64 - starts[1]) / 2, 15 * S);
        let got = stamps(&play.end().1);
        assert_eq!(got[..10], read[100 - got.len()..][..10], "sought and read");
    }
}

/// Two recordings of a video and a sound, 5 units a second, keyframes 15 s apart. The first is cut
/// at 29.6 s, the clock of the second is flagged and 1000 s on, its first keyframe comes 13.6 s in.
/// `whole` starts the second at a keyframe instead.
fn two_recordings(whole: bool) -> Vec<u8> {
    let rows = [(0x02, VIDEO, &[][..]), (0x03, SOUND, &[][..])];
    let mut ts = common::start(&rows, VIDEO);
    for (part, units) in [148, 252].into_iter().enumerate() {
        let part = part as u64;
        let phase = if whole { 0 } else { part * 7 };
        for at in 0..units {
            let ticks = 90_000 + (at + part * 5000) * 90_000 / PICTURES_PER_S;
            if (part, at) == (1, 0) {
                let pcr = Some((ticks - 45_000) * 300);
                let packet =
                    common::build_packet(VIDEO, false, 0, 0x80, pcr, &[], Fill::Adaptation);
                ts.out.extend(packet);
            }
            let coding = if (at + phase) % 75 == 0 { 0x0F } else { 0x17 };
            let mut picture = vec![0, 0, 1, 0, 0, coding, 0xFF];
            picture.resize(900, 0x5A);
            ts.pes(VIDEO, 0, &common::pes_bytes(0xE0, Some(ticks), None, &picture, false));
            ts.pes(SOUND, 0, &common::pes_bytes(0xC0, Some(ticks), None, &[0x5A; 100], false));
        }
    }
    ts.out
}

/// The pictures and sounds behind the last seek, each made once that many pictures came. No
/// duration, as an opener finds none where the clock jumps between head and tail.
fn after_seeks(file: &[u8], seeks: &[(usize, u64)]) -> [Units; 2] {
    let demux = TsDemux::new(file[..4096].to_vec()).with_len(file.len() as u64);
    let mut play = Play::of(file, demux, true);
    let pad = play.pipeline.select(play.demux, 1).unwrap();
    let sound = Seen::default();
    let sink = play.pipeline.add(RecSink(Arc::clone(&sound)));
    play.pipeline.link(play.demux.src(pad), sink.sink(SinkPad(0))).unwrap();
    play.pipeline.commit().unwrap();
    for &(units, to_ms) in seeks {
        play.until(units);
        let to = Timestamp(to_ms * 1_000_000);
        let plan = play.control.seek_when_ready(to, SeekMode::Accurate);
        assert!(matches!(plan, Some(Ok(SeekPlan::Seek { .. }))), "{plan:?}");
        play.seen.lock().unwrap().clear();
        sound.lock().unwrap().clear();
        play.pass();
    }
    let (_, video) = play.end();
    let sound = sound.lock().unwrap().clone();
    [video, sound]
}

/// No keyframe lies between the break and the target, so the seek lands again
/// ahead of the break, and the sound read by then is not to go out twice.
#[test]
fn a_seek_that_goes_back_over_a_clock_break_plays_the_sound_once() {
    let file = two_recordings(false);
    let [_, whole] = after_seeks(&file, &[]);
    let [_, sound] = after_seeks(&file, &[(30, 30_200)]);
    let at = seconds(&sound);
    let back = at.windows(2).find(|pair| pair[1] < pair[0]);
    assert!(back.is_none() && stamps(&whole).ends_with(&stamps(&sound)), "{back:?}");
}

/// The time base behind the break was read on the first way there.
#[test]
fn a_seek_ahead_made_again_from_the_start_keeps_its_time() {
    let file = two_recordings(true);
    let [whole, _] = after_seeks(&file, &[]);
    let [video, _] = after_seeks(&file, &[(30, 30_200), (60, 0), (10, 30_200)]);
    let ends = [&whole, &video].map(|units| seconds(units).last().copied());
    assert!(stamps(&whole).ends_with(&stamps(&video)), "last picture at {ends:?}");
}

/// The first picture behind the break is stored ahead of the sound that shows it and comes out
/// behind that. With the time base dropped again its keyframe is no place to land at.
#[test]
fn a_keyframe_stored_ahead_of_the_unit_a_break_shows_at_goes_with_its_time_base() {
    let mut wrong = Vec::new();
    for over in [45, 200, 600] {
        let file = uneven_parts([30, 30], over, 0, 0);
        let [whole, _] = after_seeks(&file, &[]);
        for ahead in [29_000, 30_100, 31_000, 33_000] {
            for back in [100, 1_000, 5_000] {
                for again in [30_100, 30_900, 31_500] {
                    let [video, sound] = after_seeks(&file, &[(30, ahead), (30, back), (3, again)]);
                    let same = stamps(&whole).ends_with(&stamps(&video));
                    let first = seconds(&video)[0];
                    if !same || !seconds(&sound).is_sorted() {
                        wrong.push((over, ahead, back, again, first));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{} {wrong:?}", wrong.len());
}

/// The landing is the last unit
/// ahead of the break and says where the second recording goes on.
#[test]
fn a_seek_that_lands_right_ahead_of_a_clock_break_goes_on_from_there() {
    let file = two_recordings(true);
    let [whole, _] = after_seeks(&file, &[]);
    let [video, _] = after_seeks(&file, &[(30, 35_300)]);
    let off = seconds(&whole).last().unwrap() - seconds(&video).last().unwrap();
    assert!(off.abs() < 1.0, "{off} s early");
}

/// Two parts with the same stamps. What was read holds the keyframe, also where the index out lags
/// behind it, so no probe looks for it and none finds the same stamps in the other part.
#[test]
fn a_pulled_seek_into_what_was_read_starts_at_the_last_keyframe_there() {
    let file = cut(&Cut { restarts: Some(150), flagged: true, ..MINUTE });
    let len = file.len() as u64;
    let demux = |known: bool| {
        let demux = TsDemux::new(file[..4096].to_vec());
        if known { demux.with_len(len).with_duration(60 * S) } else { demux }
    };
    let whole = Play::of(&file, demux(true), true).end().1;
    let mut wrong = Vec::new();
    for (units, known) in (20..300).step_by(9).flat_map(|units| [(units, true), (units, false)]) {
        for back_ms in [100, 700, 5_300, 12_900] {
            let mut play = Play::with(&file, demux(known), true, 0, 2);
            play.until(units);
            let last = play.seen.lock().unwrap().last().unwrap().0.unwrap();
            let Some(to) = last.checked_sub(back_ms * 1_000_000) else { continue };
            for mode in [SeekMode::Keyframe, SeekMode::Accurate] {
                let mut play = Play::with(&file, demux(known), true, 0, 2);
                play.until(units);
                let plan = play.control.seek_when_ready(Timestamp(to), mode);
                assert!(matches!(plan, Some(Ok(SeekPlan::Seek { .. }))), "{plan:?}");
                play.pass();
                let video = play.end().1;
                let at = |unit: &&(Option<u64>, u32)| key(unit) && unit.0.unwrap() <= to;
                let start = whole.iter().rev().find(at).and_then(|unit| unit.0);
                if video[0].0 != start || !stamps(&whole).ends_with(&stamps(&video)) {
                    wrong.push((
                        units,
                        known,
                        back_ms,
                        mode,
                        video[0].0.map(|ns| ns / S),
                        video.len(),
                    ));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "read, length known, back, start, units: {} {wrong:?}", wrong.len());
}
