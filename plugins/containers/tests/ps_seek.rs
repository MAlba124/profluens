//! Seeks in a VOB ffmpeg writes, pulled with the bisection and pushed from the estimate. Skipped
//! without ffmpeg. A restart for one track, on a fixture and on that VOB.

#![cfg(feature = "ps_demux")]
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // test fixtures and rig

#[path = "common/ps/mod.rs"]
mod common;
#[path = "common/mpegts/mod.rs"]
mod ts;

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use profluens_containers::ps::{PsDemux, TAIL_LEN};
use profluens_core::batch::Inputs;
use profluens_core::buffer::BufferFlags;
use profluens_core::clock::{Clock, MockClock};
use profluens_core::ctx::{Ctx, SeekTarget};
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::format::OfferDesc;
use profluens_core::id::{ElementId, SinkPad, SrcPad};
use profluens_core::log::DebugSpec;
use profluens_core::pipeline::{Index, Pipeline, SeekMode, SeekPlan, Serves};
use profluens_core::sched::Outcome;
use profluens_core::time::Timestamp;

struct Film {
    bytes: Arc<[u8]>,
    /// Keyframe stamps in stream time.
    keys: Vec<u64>,
    end: u64,
}

fn film() -> Option<&'static Film> {
    static FILM: OnceLock<Option<Film>> = OnceLock::new();
    FILM.get_or_init(make).as_ref()
}

fn make() -> Option<Film> {
    let dir = std::env::temp_dir().join(format!("pf-ps-seek-{}", std::process::id()));
    std::fs::create_dir_all(&dir).ok()?;
    let path: PathBuf = dir.join("long.vob");
    let made = Command::new("ffmpeg")
        .env_remove("LD_LIBRARY_PATH")
        .args(["-v", "error", "-y"])
        .args(["-f", "lavfi", "-i", "testsrc2=size=96x64:rate=25:duration=20"])
        .args(["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=20"])
        .args(["-c:v", "mpeg2video", "-b:v", "200k", "-g", "12", "-bf", "2"])
        .args(["-c:a", "mp2", "-b:a", "64k", "-output_ts_offset", "3", "-f", "vob"])
        .arg(&path)
        .status();
    if !made.is_ok_and(|s| s.success()) {
        eprintln!("skipped, no ffmpeg");
        return None;
    }
    let probe = Command::new("ffprobe")
        .env_remove("LD_LIBRARY_PATH")
        .args(["-v", "error", "-show_entries", "packet=stream_index,pts,dts,flags"])
        .args(["-of", "csv=p=0"])
        .arg(&path)
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let rows: Vec<(u32, Option<i64>, Option<i64>, bool)> = String::from_utf8(probe.stdout)
        .ok()?
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(',').collect();
            Some((
                f[0].parse().ok()?,
                f[1].parse().ok(),
                f[2].parse().ok(),
                f.get(3)?.starts_with('K'),
            ))
        })
        .collect();
    let first = |s: u32| rows.iter().find(|r| r.0 == s).and_then(|r| r.2.or(r.1));
    let origin = (0..2).filter_map(first).min()?;
    let ns = |t: i64| ((t - origin) as u64) * 100_000 / 9;
    let keys: Vec<u64> =
        rows.iter().filter(|r| r.0 == 0 && r.3).filter_map(|r| r.1).map(ns).collect();
    let end = rows.iter().filter_map(|r| r.1).max().map(ns)?;
    Some(Film { bytes: Arc::from(std::fs::read(&path).ok()?), keys, end })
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
    file: Arc<[u8]>,
    pull: bool,
    pos: usize,
    /// The offset of a read never served.
    withheld: Option<u64>,
    /// The bytes read.
    served: Arc<AtomicU64>,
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
        ctx.publish_serves(Serves::FILE);
        if self.pull {
            ctx.offer_ranges(SrcPad(0));
        }
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        if ctx.pulled(SrcPad(0)) {
            while let Some(ask) = ctx.next_ask(SrcPad(0)) {
                if self.withheld == Some(ask.offset) {
                    continue;
                }
                let mut buf = ask.buf;
                let from = (ask.offset as usize).min(self.file.len());
                let n = (ask.len as usize).min(self.file.len() - from).min(buf.memory.capacity());
                buf.memory.as_mut_full()[..n].copy_from_slice(&self.file[from..from + n]);
                buf.memory.set_len(n);
                self.served.fetch_add(n as u64, Ordering::Relaxed);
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

type Seen = Arc<Mutex<Vec<(Option<u64>, u32)>>>;

struct RecSink {
    seen: Seen,
}

impl Element for RecSink {
    fn desc(&self) -> &'static ElementDesc {
        &SINK
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(buf) = inputs.pop() {
            self.seen.lock().expect("seen").push((buf.pts.nanos(), buf.flags.0));
        }
        Ok(Flow::Ok)
    }

    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if matches!(event, Event::FlushStart) {
            self.seen.lock().expect("seen").push((None, FLUSHED));
        }
        Ok(())
    }
}

/// A row standing for the flush, no flag a buffer carries.
const FLUSHED: u32 = 1 << 31;

/// The video units before and after a seek to `to` once `out` are out.
fn seek(
    film: &Film,
    demux: PsDemux,
    (pull, out): (bool, usize),
    to: u64,
    mode: SeekMode,
) -> (usize, Units, Arc<Index>) {
    let clock = MockClock::new();
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let mut p = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
    let src = p.add(MemSrc {
        file: Arc::clone(&film.bytes),
        pull,
        pos: 0,
        withheld: None,
        served: Arc::default(),
    });
    let demux = p.add(demux);
    p.set_element_pool_bytes(demux, 64 << 10, 16, 4 << 20);
    p.link(src.src(SrcPad(0)), demux.sink(PsDemux::IN)).expect("src to demux");
    p.set_select_all(false);
    p.preroll().expect("preroll");
    let pad = p.select(demux, 0).expect("the video");
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let sink = p.add(RecSink { seen: Arc::clone(&seen) });
    p.link(demux.src(pad), sink.sink(SinkPad(0))).expect("demux to sink");
    let control = p.control();
    assert_eq!(control.seek_when_ready(Timestamp(to), mode), None, "no index read yet");
    let mut run = p.step(Arc::clone(&shared)).expect("step");
    let mut at = None;
    for _ in 0..2_000_000 {
        if at.is_none() && seen.lock().expect("seen").len() >= out {
            at = Some(seen.lock().expect("seen").len());
            control.seek(Timestamp(to), mode).expect("seekable");
        }
        let ready: Vec<usize> = (0..run.groups()).filter(|g| run.ready(*g)).collect();
        let Some(&g) = ready.first() else {
            match run.next_deadline() {
                Some(t) if t > clock.now() => clock.advance(Timestamp(t.0 - clock.now().0)),
                Some(_) => {}
                None => break,
            }
            continue;
        };
        run.pass(g).expect("a pass");
    }
    let ended = (0..run.groups()).all(|g| matches!(run.outcome(g), Some(Outcome::Exit)));
    assert!(ended, "the run ends");
    let _ = run.finish();
    std::thread::sleep(Duration::ZERO);
    let seen = seen.lock().expect("seen").clone();
    at.expect("seeked");
    let flushed = seen.iter().rposition(|u| u.1 == FLUSHED).expect("flushed");
    (flushed + 1, seen, p.index(demux).expect("published"))
}

fn key(u: &(Option<u64>, u32)) -> bool {
    u.1 & BufferFlags::KEYFRAME.0 != 0
}

#[test]
fn a_pulled_seek_bisects_to_the_keyframe_before_the_target() {
    let Some(f) = film() else { return };
    let len = f.bytes.len() as u64;
    for to in [12_000_000_000u64, 3_100_000_000, 17_500_000_000] {
        let (at, seen, index) = seek(
            f,
            PsDemux::new(f.bytes[..256 << 10].to_vec()).with_len(Some(len)),
            (true, 20),
            to,
            SeekMode::Keyframe,
        );
        let after = &seen[at..];
        let lead = *after.first().expect("units after the seek");
        assert!(key(&lead), "{to}: the first unit is a key");
        let ns = lead.0.expect("stamped");
        assert!(f.keys.contains(&ns), "{to}: {ns} is a keyframe of the file");
        assert!(ns <= to && ns + 6_000_000_000 > to, "{to}: landed at {ns}");
        let frames = (f.end - ns) / 40_000_000 + 13;
        assert!(after.len() as u64 <= frames, "{to}: read on from the landing only");
        assert_eq!(index.unread, unread_before(&index, ns), "{to}");
    }
}

#[test]
fn a_pushed_seek_starts_at_a_keyframe_near_the_estimate() {
    let Some(f) = film() else { return };
    let len = f.bytes.len() as u64;
    let tail = f.bytes[f.bytes.len() - TAIL_LEN..].to_vec();
    let demux = PsDemux::new(f.bytes[..256 << 10].to_vec()).with_extent(len, tail);
    let (at, seen, index) = seek(f, demux, (false, 20), 10_000_000_000, SeekMode::Keyframe);
    let lead = *seen.get(at).expect("units after the seek");
    assert!(key(&lead), "the first unit is a key");
    let ns = lead.0.expect("stamped");
    assert!(f.keys.contains(&ns), "{ns} is a keyframe of the file");
    assert!(ns.abs_diff(10_000_000_000) < 4_000_000_000, "landed at {ns}");
    assert!(f.end > 19_000_000_000);
    assert_eq!(index.unread, unread_before(&index, ns));
    assert_eq!(index.keyframe(Timestamp(ns - 1_000_000_000)), None, "in the stretch skipped");
}

/// A run made again for a seek reads nothing ahead of it.
#[test]
fn a_pulled_seek_ahead_of_the_first_read_bisects_too() {
    let Some(f) = film() else { return };
    let len = f.bytes.len() as u64;
    let land = |out: usize| {
        let tail = f.bytes[f.bytes.len() - TAIL_LEN..].to_vec();
        let demux = PsDemux::new(f.bytes[..256 << 10].to_vec()).with_extent(len, tail);
        let (at, seen, _) = seek(f, demux, (true, out), 12_000_000_000, SeekMode::Accurate);
        seen[at..].to_vec()
    };
    let lead = land(0)[0];
    assert!(key(&lead) && lead.0.is_some_and(|ns| ns <= 12_000_000_000), "{lead:?}");
    assert_eq!(land(0), land(20));
}

/// The MPEG-2 pack header of clock `scr`, 90 kHz.
fn pack(scr: u64) -> [u8; 14] {
    let (high, mid, low) = (scr >> 30 & 7, scr >> 15 & 0x7FFF, scr & 0x7FFF);
    let bits = 1 << 46 | high << 43 | 1 << 42 | mid << 27 | 1 << 26 | low << 11 | 1 << 10 | 1;
    let mut pack = [0, 0, 1, 0xBA, 0, 0, 0, 0, 0, 0, 0x01, 0x89, 0xC3, 0xF8];
    pack[4..10].copy_from_slice(&u64::to_be_bytes(bits)[2..]);
    pack
}

/// `count` pictures from 1 s on the file's clock, five a second and a keyframe every `group`
/// seconds, a unit of each of two sounds behind it.
fn grouped_film(count: u64, group: u64) -> Arc<[u8]> {
    restarted_film(count, group, count)
}

/// One whose clock starts over at picture `restarts`.
fn restarted_film(count: u64, group: u64, restarts: u64) -> Arc<[u8]> {
    set_back_film(count, group, restarts, 0)
}

/// One whose clock is `ahead` ticks further on up to there.
fn set_back_film(count: u64, group: u64, restarts: u64, ahead: u64) -> Arc<[u8]> {
    let mut file = Vec::new();
    for at in 0..count {
        let mut picture = Vec::new();
        let coding = match at % (group * 5) {
            0 => {
                let sequence = [0, 0, 1, 0xB3, 0x06, 0x00, 0x60, 0x13, 0xFF, 0xFF, 0xE0, 0x18];
                picture.extend_from_slice(&sequence);
                picture.extend_from_slice(&[0, 0, 1, 0xB5, 0x14, 0x8A, 0, 1, 0, 0]);
                0x0F
            }
            _ => 0x17,
        };
        picture.extend_from_slice(&[0, 0, 1, 0, 0, coding, 0xFF]);
        picture.resize(900, 0x5A);
        let (clocked, ahead) = if at < restarts { (at, ahead) } else { (at - restarts, 0) };
        let stamp = 90_000 + ahead + clocked * 18_000;
        file.extend_from_slice(&pack(stamp - 45_000));
        file.extend_from_slice(&ts::pes_bytes(0xE0, Some(stamp), None, &picture, true));
        file.extend_from_slice(&ts::pes_bytes(0xC0, Some(stamp), None, &[0x5A; 100], true));
        file.extend_from_slice(&ts::pes_bytes(0xC1, Some(stamp), None, &[0x5A; 100], true));
    }
    Arc::from(file)
}

/// The steps of a fifth of a second the stamps since the flush are, without a hole, and whether
/// the first is a keyframe.
fn unbroken(seen: &Seen, case: &str) -> (bool, std::ops::RangeInclusive<u64>) {
    let seen = seen.lock().unwrap();
    let from = seen.iter().rposition(|u| u.1 == FLUSHED).map_or(0, |at| at + 1);
    let units = &seen[from..];
    let steps: Vec<u64> = units.iter().map(|u| u.0.expect("stamped") / 200_000_000).collect();
    let whole = steps.windows(2).all(|pair| pair[1] == pair[0] + 1);
    assert!(whole && !steps.is_empty(), "{case}, {steps:?}");
    (key(&units[0]), steps[0]..=steps[steps.len() - 1])
}

/// A pulled run in steps.
struct Play {
    pipeline: Pipeline,
    run: profluens_core::sched::Stepped,
    src: ElementId,
    demux: ElementId,
    /// The sink of the track joined last.
    joined: Option<ElementId>,
    served: Arc<AtomicU64>,
}

impl Play {
    /// `streams` of `file`, of known length, through a pool of `slots`, and what each hands on.
    fn of<const PICKED: usize>(
        file: &Arc<[u8]>,
        streams: [u32; PICKED],
        slots: u32,
    ) -> (Play, [Seen; PICKED]) {
        let known = PsDemux::new(file[..4096].to_vec());
        let demux = known.with_duration(file.len() as u64, 60_000_000_000);
        Play::with(file, demux, None, streams, slots)
    }

    fn with<const PICKED: usize>(
        file: &Arc<[u8]>,
        demux: PsDemux,
        withheld: Option<u64>,
        streams: [u32; PICKED],
        slots: u32,
    ) -> (Play, [Seen; PICKED]) {
        let shared: Arc<dyn Clock> = Arc::new(MockClock::starting_at(Timestamp::from_secs(1)));
        let mut p = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
        let served = Arc::new(AtomicU64::new(0));
        let from = (Arc::clone(file), Arc::clone(&served));
        let src = p.add(MemSrc { file: from.0, pull: true, pos: 0, withheld, served: from.1 });
        let demux = p.add(demux);
        p.set_element_pool_bytes(demux, 64 << 10, slots, 4 << 20);
        p.link(src.src(SrcPad(0)), demux.sink(PsDemux::IN)).expect("src to demux");
        p.set_select_all(false);
        p.preroll().expect("preroll");
        let seen = streams.map(|stream| sink(&mut p, demux, stream).0);
        let run = p.step(shared).expect("step");
        (Play { pipeline: p, run, src, demux, joined: None, served }, seen)
    }

    /// The byte and the time the seek is planned on.
    fn seek(&mut self, to: Timestamp) -> (u64, Timestamp) {
        let plan = self.pipeline.control().seek_when_ready(to, SeekMode::Accurate);
        let Some(Ok(SeekPlan::Seek { to_byte, key, .. })) = plan else { panic!("{plan:?}") };
        (to_byte, key)
    }

    /// Links `stream` with a restart at byte `planned.0`, that of `planned.1`, once the change
    /// before is through.
    fn join(&mut self, stream: u32, at: Timestamp, planned: (u64, Timestamp)) -> Seen {
        let (seen, sink) = sink(&mut self.pipeline, self.demux, stream);
        self.joined = Some(sink);
        let (byte, time) = planned;
        while self.pipeline.changing() {
            self.pass();
        }
        let targets = [(self.src, byte, time), (self.demux, byte, time)];
        self.pipeline.commit_at(at, &targets).expect("commit");
        seen
    }

    /// Takes the track joined last out again.
    fn leave(&mut self) {
        while self.pipeline.changing() {
            self.pass();
        }
        let sink = self.joined.take().expect("a track joined");
        self.pipeline.remove(sink, profluens_core::topology::Leave::Cut).expect("remove");
        self.pipeline.commit().expect("commit");
    }

    fn pass(&mut self) {
        self.run.service();
        if let Some(group) = (0..self.run.groups()).find(|group| self.run.ready(*group)) {
            self.run.pass(group).expect("pass");
        }
    }

    fn end(mut self) {
        assert!(step_through(&mut self.run), "the run ends");
        let _ = self.run.finish();
    }
}

fn sink(p: &mut Pipeline, demux: ElementId, stream: u32) -> (Seen, ElementId) {
    let seen = Seen::default();
    let pad = p.select(demux, stream).expect("select");
    let sink = p.add(RecSink { seen: Arc::clone(&seen) });
    p.link(demux.src(pad), sink.sink(SinkPad(0))).expect("demux to sink");
    (seen, sink)
}

/// What the picked streams of `file` hand on in a run sought ahead of its first read.
fn sought<const PICKED: usize>(
    file: &Arc<[u8]>,
    streams: [u32; PICKED],
    to_ms: u64,
) -> [Seen; PICKED] {
    let (mut play, seen) = Play::of(file, streams, 16);
    play.seek(Timestamp(to_ms * 1_000_000));
    play.end();
    seen
}

#[test]
fn a_seek_starts_at_a_keyframe_at_or_before_its_target_however_far_apart_they_are() {
    for group in [1, 4, 8, 15, 30] {
        let file = grouped_film(300, group);
        for to_ms in [0, 200, 3_900, 4_900, 7_800, 14_800, 29_800, 30_000, 45_100, 59_000, 59_900] {
            let case = format!("{group} s apart to {to_ms} ms");
            let [video, sound] = sought(&file, [0, 1], to_ms);
            let (key, pictures) = unbroken(&video, &case);
            let floor = to_ms / 1000 / group * group * 5;
            assert!(key && *pictures.start() <= floor, "{pictures:?}, {case}");
            assert_eq!(*pictures.end(), 299, "{case}");
            let (_, sounds) = unbroken(&sound, &case);
            assert!(*sounds.start() <= to_ms / 200 && *sounds.end() == 299, "{sounds:?}, {case}");
        }
    }
}

fn pictures(seen: &Seen) -> usize {
    let seen = seen.lock().unwrap();
    seen.iter().rev().take_while(|unit| unit.1 != FLUSHED).count()
}

/// A clock set back below its start leaves no duration to estimate by.
#[test]
fn a_seek_back_in_a_film_of_unknown_length_starts_at_a_keyframe_read_before_it() {
    let file = set_back_film(300, 4, 200, 1_000 * 90_000);
    for to_ms in [0, 5_300, 13_000] {
        let demux = PsDemux::new(file[..4096].to_vec()).with_len(Some(file.len() as u64));
        let (mut play, [video]) = Play::with(&file, demux, None, [0], 16);
        while pictures(&video) < to_ms as usize / 200 + 5 {
            play.pass();
        }
        assert_eq!(play.pipeline.index(play.demux).unwrap().duration, Timestamp::NONE);
        play.seek(Timestamp(to_ms * 1_000_000));
        play.end();
        let shown = pictures(&video);
        let video = video.lock().unwrap();
        let first = video[video.len() - shown];
        let start = first.0.expect("stamped") / 200_000_000;
        assert!(key(&first) && start <= to_ms / 200, "{first:?} to {to_ms} ms");
        assert_eq!(shown as u64, 300 - start, "every picture on from there, to {to_ms} ms");
    }
}

#[test]
fn a_seek_asked_before_the_tail_is_in_waits_for_it_whatever_keyframes_were_read() {
    let file = grouped_film(300, 4);
    let len = file.len() as u64;
    let demux = PsDemux::new(file[..4096].to_vec()).with_len(Some(len));
    let (mut play, [video]) = Play::with(&file, demux, Some(len - TAIL_LEN as u64), [0], 16);
    while pictures(&video) < 100 {
        play.pass();
    }
    let control = play.pipeline.control();
    assert_eq!(control.seek_when_ready(Timestamp(47_000_000_000), SeekMode::Accurate), None);
}

#[test]
fn a_keyframe_that_is_the_last_picture_is_where_a_seek_to_it_starts() {
    let [video, sound] = sought(&grouped_film(301, 15), [0, 1], 60_000);
    assert_eq!(unbroken(&video, "video"), (true, 300..=300));
    assert_eq!(*unbroken(&sound, "sound").1.end(), 300);
}

#[test]
fn a_seek_in_sound_alone_reads_on_from_its_landing_to_the_end_once() {
    let [sound] = sought(&grouped_film(300, 1), [1], 59_500);
    let (_, sounds) = unbroken(&sound, "sound");
    assert!((270..=297).contains(sounds.start()) && *sounds.end() == 299, "{sounds:?}");
}

#[test]
fn a_track_joined_behind_a_seek_leaves_it_its_keyframe_and_no_hole_in_the_pictures() {
    for (group, to_ms) in [(1, 40_500), (15, 44_800), (30, 59_800)] {
        let file = grouped_film(300, group);
        let to = Timestamp(to_ms * 1_000_000);
        for passes in 0.. {
            let (mut play, [video]) = Play::of(&file, [0], 2);
            let planned = play.seek(to);
            (0..passes).for_each(|_| play.pass());
            if video.lock().unwrap().last().is_some_and(|unit| unit.0 == Some(59_800_000_000)) {
                assert!(passes > 20, "{passes} passes, {group} s apart");
                break;
            }
            let sound = play.join(1, to, planned);
            play.end();
            let case = format!("{group} s apart, joined behind {passes} passes");
            let floor = to_ms / 1000 / group * group * 5;
            let (key, pictures) = unbroken(&video, &case);
            assert!(key && *pictures.start() <= floor, "{pictures:?}, {case}");
            let (_, sounds) = unbroken(&sound, &case);
            assert!(*sounds.start() <= to_ms / 200, "{sounds:?}, {case}");
            assert_eq!((*pictures.end(), *sounds.end()), (299, 299), "{case}");
        }
    }
}

#[test]
fn a_video_that_joins_a_sound_starts_at_the_keyframe_before_the_position() {
    for (group, at_ms) in [(1, 12_600), (8, 23_800), (15, 59_800)] {
        let file = grouped_film(300, group);
        let (mut play, [sound]) = Play::of(&file, [1], 2);
        while sound.lock().unwrap().len() < at_ms as usize / 200 {
            play.pass();
        }
        let at = Timestamp(at_ms * 1_000_000);
        let index = play.pipeline.index(play.demux).expect("an index");
        let video = play.join(0, at, index.resolve(at).expect("a restart"));
        play.end();
        let case = format!("{group} s apart at {at_ms} ms");
        assert_eq!(unbroken(&sound, &case).1, 0..=299, "{case}");
        let (key, pictures) = unbroken(&video, &case);
        let floor = at_ms / 1000 / group * group * 5;
        assert!(key && *pictures.start() <= floor, "{pictures:?}, {case}");
        assert_eq!(*pictures.end(), 299, "{case}");
    }
}

/// The byte and the time of the keyframe at `secs` in the index of a whole run of `file`.
fn entry(file: &Arc<[u8]>, secs: u64) -> (u64, Timestamp) {
    let index = whole(file).2;
    let entry = index.keyframe(Timestamp(secs * 1_000_000_000)).expect("a keyframe");
    (entry.byte, Timestamp(entry.time_ns))
}

#[test]
fn two_tracks_joined_in_a_row_each_start_where_they_were_planned() {
    let file = grouped_film(300, 1);
    // An estimate may lie behind what it is for.
    let plan = |secs: u64, late: u64| match entry(&file, secs) {
        (byte, _) if late > 0 => (byte + late, Timestamp(secs * 1_000_000_000 + 1)),
        known => known,
    };
    let cases = [(3, 9, [0, 0]), (9, 3, [0, 0]), (3, 9, [30_000; 2]), (9, 3, [30_000; 2])];
    for (first, second, late) in cases.into_iter().chain([(3, 9, [30_000, 0])]) {
        for passes in 0..12 {
            let (mut play, [video]) = Play::of(&file, [0], 2);
            while video.lock().unwrap().len() < 60 {
                play.pass();
            }
            let one = play.join(1, Timestamp(first * 1_000_000_000), plan(first, late[0]));
            (0..passes).for_each(|_| play.pass());
            let two = play.join(2, Timestamp(second * 1_000_000_000), plan(second, late[1]));
            play.end();
            let case = format!("{first} s, {passes} passes later {second} s, {late:?} late");
            assert_eq!(unbroken(&video, &case).1, 0..=299, "{case}");
            for (seen, planned) in [(one, first), (two, second)] {
                let (_, sounds) = unbroken(&seen, &case);
                assert!(
                    *sounds.start() <= planned * 5 && *sounds.end() == 299,
                    "{sounds:?}, {case}"
                );
            }
        }
    }
}

#[test]
fn a_track_joined_ahead_of_a_seeks_first_unit_starts_no_later_than_the_seek() {
    let file = grouped_film(300, 1);
    for passes in 0..6 {
        let (mut play, [video]) = Play::of(&file, [0], 2);
        while video.lock().unwrap().len() < 100 {
            play.pass();
        }
        play.seek(Timestamp(8_000_000_000));
        (0..passes).for_each(|_| play.pass());
        let sound = play.join(1, Timestamp(12_000_000_000), entry(&file, 12));
        play.end();
        let case = format!("{passes} passes");
        let (key, pictures) = unbroken(&video, &case);
        assert!(key && *pictures.start() <= 40 && *pictures.end() == 299, "{pictures:?}, {case}");
        let (_, sounds) = unbroken(&sound, &case);
        assert!(*sounds.start() <= 60 && *sounds.end() == 299, "{sounds:?}, {case}");
    }
}

#[test]
fn two_tracks_joined_behind_a_seek_leave_it_its_keyframe() {
    let file = grouped_film(300, 15);
    let to = Timestamp(44_500_000_000);
    for passes in 0..40 {
        let (mut play, [video]) = Play::of(&file, [0], 2);
        let planned = play.seek(to);
        let sounds = [1, 2].map(|stream| {
            let seen = play.join(stream, to, planned);
            (0..passes).for_each(|_| play.pass());
            seen
        });
        play.end();
        let case = format!("{passes} passes");
        assert_eq!(unbroken(&video, &case), (true, 150..=299), "{case}");
        for seen in sounds {
            let (_, sounds) = unbroken(&seen, &case);
            assert!(*sounds.start() <= 222 && *sounds.end() == 299, "{sounds:?}, {case}");
        }
    }
}

#[test]
fn a_seek_right_behind_a_joined_track_starts_at_its_own_keyframe() {
    let file = grouped_film(300, 8);
    for passes in 0..6 {
        let (mut play, [video]) = Play::of(&file, [0], 2);
        while video.lock().unwrap().len() < 20 {
            play.pass();
        }
        let sound = play.join(1, Timestamp(3_000_000_000), (0, Timestamp::ZERO));
        (0..passes).for_each(|_| play.pass());
        while play.pipeline.changing() {
            play.pass();
        }
        play.seek(Timestamp(47_000_000_000));
        play.end();
        let case = format!("{passes} passes");
        let (key, pictures) = unbroken(&video, &case);
        assert!(key && (100..=200).contains(pictures.start()), "{pictures:?}, {case}");
        let (_, sounds) = unbroken(&sound, &case);
        assert!((100..=235).contains(sounds.start()), "{sounds:?}, {case}");
    }
}

/// A sound joined far behind the pictures and taken out before the reader is back where they are,
/// or left in, leaves them as they are, also where the clock starts over on the way.
#[test]
fn a_sound_joined_far_back_leaves_the_pictures_as_they_are() {
    for restarts in [300, 75, 120, 200, 205, 210] {
        let file = restarted_film(300, 1, restarts);
        let (play, [whole]) = Play::of(&file, [0], 16);
        play.end();
        let planned = entry(&file, 10);
        let mut heard = 0;
        for passes in [None, Some(0), Some(8), Some(16), Some(24), Some(32), Some(48)] {
            let (mut play, [video]) = Play::of(&file, [0], 2);
            while video.lock().unwrap().len() < 200 {
                play.pass();
            }
            let mut sound = play.join(1, Timestamp(10_000_000_000), planned);
            if let Some(passes) = passes {
                (0..passes).for_each(|_| play.pass());
                play.leave();
                // Again, with the reader far behind the pictures.
                sound = play.join(1, Timestamp(10_000_000_000), planned);
                (0..passes).for_each(|_| play.pass());
                play.leave();
            }
            play.end();
            let case = format!("clock over at {restarts}, taken out behind {passes:?} passes");
            assert_eq!(*video.lock().unwrap(), *whole.lock().unwrap(), "{case}");
            let sounds: Vec<Option<u64>> = sound.lock().unwrap().iter().map(|u| u.0).collect();
            let ends = sounds.last() >= Some(&Some(58_000_000_000));
            assert!(sounds.is_sorted() && ends == passes.is_none(), "{sounds:?}, {case}");
            heard += u32::from(!ends && sounds.len() > 1);
        }
        assert!(heard > 1, "{heard} taken out behind a unit");
    }
}

/// The keyframe at `ns` a seek landed on, where the stretch before it was not read.
fn unread_before(index: &Index, ns: u64) -> Vec<u64> {
    let at = index.entries.partition_point(|e| e.time_ns < ns);
    let skipped = at > 0 && ns - index.entries[at - 1].time_ns > 1_000_000_000;
    if skipped { vec![ns] } else { Vec::new() }
}

/// Keeps every buffer it takes past the first `skip` until it is taken out, a sink whose link
/// waits.
struct Hold {
    seen: Seen,
    kept: Vec<profluens_core::buffer::Buffer>,
    skip: usize,
}

impl Element for Hold {
    fn desc(&self) -> &'static ElementDesc {
        &SINK
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(buf) = inputs.pop() {
            if self.skip > 0 {
                self.skip -= 1;
                continue;
            }
            self.seen.lock().expect("seen").push((buf.pts.nanos(), buf.flags.0));
            self.kept.push(buf);
        }
        Ok(Flow::Ok)
    }
}

/// Passes every ready group until none is, false when the run did not end.
fn step_through(run: &mut profluens_core::sched::Stepped) -> bool {
    loop {
        run.service();
        let ready: Vec<usize> = (0..run.groups()).filter(|g| run.ready(*g)).collect();
        if ready.is_empty() {
            break;
        }
        for g in ready {
            run.pass(g).expect("pass");
        }
    }
    (0..run.groups()).all(|g| run.outcome(g) == Some(Outcome::Exit))
}

type Units = Vec<(Option<u64>, u32)>;

/// Every unit of the video and of the audio as a whole run reads them, and the index it grew.
fn whole(file: &Arc<[u8]>) -> (Units, Units, Arc<Index>) {
    let mut p = Pipeline::new();
    let src = p.add(MemSrc {
        file: Arc::clone(file),
        pull: false,
        pos: 0,
        withheld: None,
        served: Arc::default(),
    });
    let demux = p.add(PsDemux::new(file.to_vec()));
    p.link(src.src(SrcPad(0)), demux.sink(PsDemux::IN)).expect("src to demux");
    p.set_select_all(false);
    p.preroll().expect("preroll");
    let (video, audio): (Seen, Seen) = Default::default();
    for (stream, seen) in [(0, &video), (1, &audio)] {
        let pad = p.select(demux, stream).expect("select");
        let sink = p.add(RecSink { seen: Arc::clone(seen) });
        p.link(demux.src(pad), sink.sink(SinkPad(0))).expect("demux to sink");
    }
    p.run().expect("the run ends");
    let index = p.index(demux).expect("an index grown to the end");
    let (video, audio) = (video.lock().unwrap().clone(), audio.lock().unwrap().clone());
    (video, audio, index)
}

/// The audio of `file`, stream 1 under key `sound`, moved with a restart once the pool ran dry
/// with `slots` of it held past the first `skip`, pushed and pulled. Where each restarted, and
/// the first keyframe.
fn restart(file: &Arc<[u8]>, sound: u16, skip: usize, cases: &[(bool, u32)]) -> (Vec<u64>, u64) {
    use profluens_core::topology::Leave;
    let (video_all, audio_all, index) = whole(file);
    let (_, units) = common::units(file, sound, 4096);
    assert_eq!(audio_all.len(), units.len(), "a unit a PES");
    let mut restarts = Vec::new();
    for (&(pull, slots), twice) in cases.iter().flat_map(|c| [(c, false), (c, true)]) {
        let clock = MockClock::starting_at(Timestamp::from_secs(1));
        let shared: Arc<dyn Clock> = Arc::new(clock.clone());
        let mut p = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
        let src = p.add(MemSrc {
            file: Arc::clone(file),
            pull,
            pos: 0,
            withheld: None,
            served: Arc::default(),
        });
        let len = Some(file.len() as u64);
        let demux = p.add(PsDemux::new(file.to_vec()).with_len(len));
        p.set_element_pool_bytes(demux, 64 << 10, slots, 4 << 20);
        p.link(src.src(SrcPad(0)), demux.sink(PsDemux::IN)).expect("src to demux");
        p.set_select_all(false);
        p.preroll().expect("preroll");
        let (video, held, mut moved): (Seen, Seen, Seen) = Default::default();
        let pad = p.select(demux, 0).expect("the video");
        let sink = p.add(RecSink { seen: Arc::clone(&video) });
        p.link(demux.src(pad), sink.sink(SinkPad(0))).expect("demux to sink");
        let pad = p.select(demux, 1).expect("the audio");
        let hold = p.add(Hold { seen: Arc::clone(&held), kept: Vec::new(), skip });
        p.link(demux.src(pad), hold.sink(SinkPad(0))).expect("demux to hold");
        let mut run = p.step(Arc::clone(&shared)).expect("step");
        let case = format!("pulled {pull}, {slots} slots, moved twice {twice}");
        assert!(!step_through(&mut run), "the pool runs dry, {case}");

        let position = held.lock().unwrap().last().and_then(|u| u.0).expect("held");
        let (byte, at) = index.restart_for(1, Timestamp(position)).expect("a restart");
        p.remove(hold, Leave::Cut).expect("remove");
        let sink = p.add(RecSink { seen: Arc::clone(&moved) });
        p.link(demux.src(pad), sink.sink(SinkPad(0))).expect("demux to sink");
        p.commit_at(Timestamp(position), &[(src, byte, at), (demux, byte, at)]).expect("commit");
        if twice {
            // The audio moves on again before the video read past what it put out.
            while p.changing() {
                run.service();
                if let Some(g) = (0..run.groups()).find(|g| run.ready(*g)) {
                    run.pass(g).expect("pass");
                }
            }
            p.remove(sink, Leave::Cut).expect("remove");
            moved = Arc::default();
            let sink = p.add(RecSink { seen: Arc::clone(&moved) });
            p.link(demux.src(pad), sink.sink(SinkPad(0))).expect("demux to sink");
            let targets = [(src, byte, at), (demux, byte, at)];
            p.commit_at(Timestamp(position), &targets).expect("commit");
        }
        assert!(step_through(&mut run), "the run ends, {case}");
        let _ = run.finish();

        assert_eq!(*video.lock().unwrap(), video_all, "every picture once, {case}");
        let from = units.iter().position(|u| u.offset >= byte).expect("a unit behind");
        let moved = moved.lock().unwrap();
        let moved: Vec<_> = moved.iter().copied().filter(|u| u.1 != FLUSHED).collect();
        // A new run on a new sink, whether it starts at a break of the stream does not matter.
        let mut want = audio_all[from..].to_vec();
        want.iter_mut().take(1).for_each(|u| u.1 &= !BufferFlags::DISCONT.0);
        assert_eq!(moved, want, "on from the restart, {case}");
        restarts.push(byte);
    }
    (restarts, index.entries.first().expect("a keyframe").byte)
}

/// An audio sink that keeps its units dries the pool, and the demuxer parks the next unit it
/// read, of the audio or of the video. The audio moved to another sink with a restart starts at
/// the first unit behind the restart, not at a unit it parked ahead, and the video loses no
/// picture it parked or had in progress and gets none twice, also with the audio moved on again
/// right behind. Pushed and pulled, the restart reads from its byte, with no bisection. The pool
/// sizes park a unit of each.
#[test]
fn a_restart_drops_what_the_track_parked_and_the_other_track_keeps_its_own() {
    let file: Arc<[u8]> = Arc::from(common::fixture("mpeg2_mp2.vob"));
    let cases = [(false, 1), (false, 2), (false, 3), (false, 4), (true, 1), (true, 2)];
    restart(&file, 0xC000, 0, &cases);
    let Some(f) = film() else { return };
    let cases: Vec<(bool, u32)> =
        [false, true].into_iter().flat_map(|pull| (6..14).map(move |n| (pull, n))).collect();
    let (restarts, first) = restart(&f.bytes, 0xC000, 0, &cases);
    assert!(restarts.iter().all(|byte| *byte > first), "past the first GOP, {restarts:?}");
}

/// Two VOBs joined, the clock going back at the join, and the audio moved with a restart past
/// it. The video goes on on the line the join made, not on the file's.
#[test]
fn a_restart_past_a_clock_break_keeps_the_other_track_on_its_line() {
    let one = common::fixture("mpeg2_mp2.vob");
    let file: Arc<[u8]> = Arc::from([one.as_slice(), &one].concat());
    let (_, audio, _) = whole(&file);
    let (restarts, _) = restart(&file, 0xC000, audio.len() / 2 + 3, &[(false, 1), (true, 1)]);
    assert!(restarts.iter().all(|byte| *byte >= one.len() as u64), "past the join, {restarts:?}");
}

/// A keyframe at each of `shown` seconds and sound five times a second up to `heard`, each stored
/// where its time comes. The clock is at second `jump.1` from `jump.0` on, a pack ahead says so
/// when `packed`. The pictures are shown `lead` seconds on.
fn slides(
    (shown, lead): (&[u64], u64),
    heard: u64,
    jump: Option<(u64, u64)>,
    packed: bool,
) -> Arc<[u8]> {
    let mut file = Vec::new();
    for at in 0..=heard * 5 {
        let jumped = jump.filter(|(from, _)| at >= from * 5);
        let stamp = 90_000 + jumped.map_or(at, |(from, to)| at - from * 5 + to * 5) * 18_000;
        if packed || at == 0 {
            file.extend_from_slice(&pack(stamp - 45_000));
        }
        if at % 5 == 0 && shown.contains(&(at / 5)) {
            let mut picture = vec![0, 0, 1, 0xB3, 0x06, 0x00, 0x60, 0x13, 0xFF, 0xFF, 0xE0, 0x18];
            picture.extend_from_slice(&[0, 0, 1, 0xB5, 0x14, 0x8A, 0, 1, 0, 0]);
            picture.extend_from_slice(&[0, 0, 1, 0, 0, 0x0F, 0xFF]);
            picture.resize(900, 0x5A);
            let stamp = Some(stamp + lead * 90_000);
            file.extend_from_slice(&ts::pes_bytes(0xE0, stamp, None, &picture, true));
        }
        file.extend_from_slice(&ts::pes_bytes(0xC0, Some(stamp), None, &[0x5A; 100], true));
    }
    Arc::from(file)
}

fn seconds(seen: &Seen) -> Vec<f64> {
    seen.lock().unwrap().iter().filter_map(|unit| Some(unit.0? as f64 / 1e9)).collect()
}

/// The last picture is handed out at the end of the file.
#[test]
fn a_picture_keeps_its_time_however_long_the_sound_goes_on_behind_it() {
    let films: [(&[u64], u64, &[f64]); 4] = [
        (&[0], 45, &[0.0]),
        (&[0, 1, 2, 3], 12, &[0.0, 1.0, 2.0, 3.0]),
        (&[0, 1, 2, 3], 14, &[0.0, 1.0, 2.0, 3.0]),
        (&[0, 12, 24, 36], 48, &[0.0, 12.0, 24.0, 36.0]),
    ];
    for (shown, heard, at) in films {
        let (play, [video, sound]) = Play::of(&slides((shown, 0), heard, None, true), [0, 1], 16);
        play.end();
        assert_eq!(seconds(&video), at, "{shown:?} beside {heard} s");
        assert_eq!(unbroken(&sound, "sound").1, 0..=heard * 5);
    }
    let [video] = sought(&slides((&[0, 1, 2, 3], 0), 14, None, true), [0], 13_000);
    assert_eq!(seconds(&video), [0.0, 1.0, 2.0, 3.0], "sought to 13 s");
}

/// The seconds pictures are stored at, the sound's end, the clock's jump and where they are played.
type Broken<'a> = (&'a [u64], u64, (u64, u64), &'a [f64]);

/// A picture still held where the clock jumps was stored ahead of that.
#[test]
fn a_picture_held_across_a_clock_break_stays_on_the_clock_it_was_stored_by() {
    let slow: &[u64] = &[0, 12, 24, 36];
    let quick: &[u64] = &[0, 1, 2, 3, 4, 5, 6];
    let films: [Broken<'_>; 6] = [
        (&[0], 45, (20, 0), &[0.0]),
        (slow, 48, (18, 0), &[0.0, 12.0, 23.8, 35.8]),
        (slow, 48, (12, 0), &[0.0, 11.8, 23.8, 35.8]),
        (quick, 7, (3, 90), &[0.0, 1.0, 2.0, 2.8, 3.8, 4.8, 5.8]),
        (quick, 7, (3, 0), &[0.0, 1.0, 2.0, 2.8, 3.8, 4.8, 5.8]),
        (quick, 7, (6, 4), &[0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 5.8]),
    ];
    for ((shown, heard, jump, at), packed) in films.iter().flat_map(|f| [(f, false), (f, true)]) {
        let film = slides((shown, 0), *heard, Some(*jump), packed);
        let (play, [video, sound]) = Play::of(&film, [0, 1], 16);
        play.end();
        assert_eq!(seconds(&video), *at, "{shown:?} with {jump:?}, packed {packed}");
        let sound = seconds(&sound);
        assert!(sound.is_sorted(), "{sound:?} with {jump:?}, packed {packed}");
        assert_eq!(sound.last(), Some(&(*heard as f64 - 0.2)), "{jump:?}, packed {packed}");
    }
}

/// The clock steps back 1 s, which the pack alone says of the picture.
#[test]
fn a_first_picture_behind_a_pack_that_steps_back_goes_on_from_the_sound() {
    let (play, [video, _]) = Play::of(&slides((&[2], 0), 7, Some((2, 1)), true), [0, 1], 16);
    play.end();
    assert_eq!(seconds(&video), [1.8]);
}

#[test]
fn sound_behind_a_clock_break_goes_on_from_the_picture_shown_last() {
    let film = slides((&[0, 1, 2, 3, 4, 5], 1), 6, Some((3, 90)), false);
    let (play, [video, sound]) = Play::of(&film, [0, 1], 16);
    play.end();
    assert_eq!(seconds(&video), [1.0, 2.0, 3.0, 4.0, 5.0, 6.0]);
    assert_eq!(seconds(&sound)[14..17], [2.8, 3.0, 3.2]);
}

#[test]
fn a_seek_back_from_far_on_leaves_a_picture_its_time() {
    let film = slides((&[0, 12, 24, 36, 48, 60], 0), 72, None, true);
    let (mut play, [video, sound]) = Play::of(&film, [0, 1], 2);
    play.seek(Timestamp(55_000_000_000));
    while sound.lock().unwrap().len() < 10 {
        play.pass();
    }
    play.seek(Timestamp(14_000_000_000));
    play.end();
    let seen = video.lock().unwrap();
    let from = seen.iter().rposition(|unit| unit.1 == FLUSHED).expect("a flush") + 1;
    let stamps: Vec<u64> =
        seen[from..].iter().map(|unit| unit.0.unwrap() / 1_000_000_000).collect();
    assert_eq!(stamps, [12, 24, 36, 48, 60]);
}

/// The video leaves between the landing of its seek and the keyframe.
#[test]
fn a_video_that_leaves_ahead_of_its_keyframe_leaves_the_sound_to_play_once() {
    let file = grouped_film(300, 60);
    for passes in 0..45 {
        let (mut play, [sound]) = Play::of(&file, [1], 2);
        play.pass();
        let _video = play.join(0, Timestamp::ZERO, (0, Timestamp::ZERO));
        while play.pipeline.changing() || pictures(&sound) < 5 {
            play.pass();
        }
        play.seek(Timestamp(30_000_000_000));
        (0..passes).for_each(|_| play.pass());
        play.leave();
        play.end();
        unbroken(&sound, &format!("{passes} passes"));
    }
}

/// No still up to 40 s ahead of the target, so the video goes on at the next one.
#[test]
fn a_seek_far_behind_a_still_goes_on_at_the_next_one_without_a_hole_in_the_sound() {
    let mut film = grouped_film(1001, 1).to_vec();
    let (mut at, mut count) = (0, 0);
    while at < film.len() {
        if count % 300 != 0 {
            film[at + 14 + 3] = 0xBE;
        }
        let next = film[at + 14..].windows(4).position(|code| code == [0, 0, 1, 0xBA]);
        at = next.map_or(film.len(), |next| at + 14 + next);
        count += 1;
    }
    let [video, sound] = sought(&Arc::from(film), [0, 1], 50_000);
    let seen = video.lock().unwrap();
    let from = seen.iter().rposition(|unit| unit.1 == FLUSHED).map_or(0, |at| at + 1);
    let shown: Vec<u64> = seen[from..].iter().map(|u| u.0.unwrap() / 1_000_000_000).collect();
    let heard = sound.lock().unwrap();
    let from = heard.iter().rposition(|unit| unit.1 == FLUSHED).map_or(0, |at| at + 1);
    let steps: Vec<u64> = heard[from..].iter().map(|u| u.0.unwrap() / 200_000_000).collect();
    let holes: Vec<_> = steps.windows(2).filter(|pair| pair[1] != pair[0] + 1).collect();
    assert_eq!((shown, holes.len()), (vec![60, 120, 180], 0), "{holes:?}, from {}", steps[0]);
}

/// A second seek while the first still looks for its keyframe, a sound joined right behind it.
#[test]
fn a_track_joined_behind_a_second_seek_starts_over_for_that_one() {
    let file = grouped_film(300, 8);
    let mut wrong = Vec::new();
    for (first, second) in [(55, 22), (22, 55)] {
        for (passes, between) in (0..20).flat_map(|passes| [0, 1, 2].map(|gap| (passes, gap))) {
            let (mut play, [video]) = Play::of(&file, [0], 2);
            play.seek(Timestamp(first * 1_000_000_000));
            (0..passes).for_each(|_| play.pass());
            let to = Timestamp(second * 1_000_000_000);
            let planned = play.seek(to);
            (0..between).for_each(|_| play.pass());
            play.join(1, to, planned);
            play.end();
            let (_, pictures) = unbroken(&video, "video");
            let floor = second / 8 * 40;
            // Two groups ahead at most, as far as it looks for one.
            if *pictures.start() > floor || *pictures.start() + 80 < floor {
                wrong.push((first, second, passes, between, pictures));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}

/// The seconds since the last flush.
fn since(seen: &Seen) -> Vec<f64> {
    let seen = seen.lock().unwrap();
    let from = seen.iter().rposition(|u| u.1 == FLUSHED).map_or(0, |at| at + 1);
    seen[from..].iter().filter_map(|u| Some(u.0? as f64 / 1e9)).collect()
}

/// Neighbours no fifth of a second apart, a doubled stamp at a clock break aside.
fn holes(seconds: &[f64]) -> Vec<(f64, f64)> {
    let odd = |pair: &&[f64]| {
        let step = pair[1] - pair[0];
        (step - 0.2).abs() > 0.01 && step.abs() > 0.01
    };
    seconds.windows(2).filter(odd).map(|pair| (pair[0], pair[1])).collect()
}

/// Two films in one file, the clock starts over at 80 s. The first landing is in the second, the
/// one further back at the start of the first, and the sound between was not read before.
#[test]
fn a_seek_whose_hunt_crosses_a_clock_break_keeps_the_sound() {
    let file = restarted_film(800, 15, 400);
    let demux = PsDemux::new(file[..4096].to_vec());
    let demux = demux.with_duration(file.len() as u64, 160_000_000_000);
    let (mut play, [_video, sound]) = Play::with(&file, demux, None, [0, 1], 16);
    play.seek(Timestamp(5_700_000_000));
    play.end();
    let sound = since(&sound);
    assert_eq!(holes(&sound), []);
}

/// A video that joins a sound playing, the second landing lies ahead of the first.
#[test]
fn a_video_that_joins_ahead_of_a_clock_break_leaves_the_sound_whole() {
    let file = restarted_film(300, 8, 150);
    let (mut play, [sound]) = Play::of(&file, [1], 2);
    while sound.lock().unwrap().len() < 79 {
        play.pass();
    }
    let at = Timestamp(15_800_000_000);
    let index = play.pipeline.index(play.demux).expect("an index");
    let _video = play.join(0, at, index.resolve(at).expect("a restart"));
    play.end();
    assert_eq!(since(&sound).len(), 300, "every unit of the sound");
}

/// A picture each minute. No keyframe within 40 s ahead of the target, so the hunt gives up at the
/// next one.
#[test]
fn a_hunt_that_gives_up_keeps_the_next_picture_and_the_sound() {
    let film = slides((&[0, 60, 120], 0), 130, None, true);
    let demux = PsDemux::new(film.to_vec()).with_duration(film.len() as u64, 130_000_000_000);
    let (mut play, [video, sound]) = Play::with(&film, demux, None, [0, 1], 16);
    play.seek(Timestamp(55_000_000_000));
    play.end();
    let (video, sound) = (since(&video), since(&sound));
    assert_eq!(video, [60.0, 120.0]);
    assert_eq!(sound.last(), Some(&130.0));
}

/// Ten minutes whose clock is 1000 s further on for the first 20 s.
#[test]
fn a_video_that_joins_far_behind_a_clock_break_reads_on_from_near_there() {
    let file = set_back_film(3000, 8, 100, 1_000 * 90_000);
    let demux = PsDemux::new(file[..4096].to_vec());
    let demux = demux.with_duration(file.len() as u64, 600_000_000_000);
    let (mut play, [sound]) = Play::with(&file, demux, None, [1], 2);
    while sound.lock().unwrap().len() < 2500 {
        play.pass();
    }
    let at = Timestamp(500_000_000_000);
    let index = play.pipeline.index(play.demux).expect("an index");
    let planned = index.resolve(at).expect("a restart");
    let video = play.join(0, at, planned);
    play.end();
    let video = since(&video);
    assert!(video[0] >= 450.0, "the video joined at 500 s is read from {} s", video[0]);
}

/// Pictures up to 30 s and sound up to an hour, sought to 30 min.
#[test]
fn a_seek_past_the_last_picture_reads_the_rest_twice_at_most() {
    let shown: Vec<u64> = (0..30).collect();
    let film = slides((&shown, 0), 3_600, None, true);
    let demux = PsDemux::new(film[..4096].to_vec());
    let demux = demux.with_duration(film.len() as u64, 3_600_000_000_000);
    let (mut play, [_video, sound]) = Play::with(&film, demux, None, [0, 1], 16);
    let served = Arc::clone(&play.served);
    play.seek(Timestamp(1_800_000_000_000));
    play.end();
    assert_eq!(holes(&since(&sound)), []);
    let served = served.load(Ordering::Relaxed);
    let rest = film.len() as u64 / 2;
    assert!(served < 3 * rest, "{served} bytes read, {rest} from the target to the end");
}

/// Two parts, the clock starts over between them or is far further on in the first.
#[test]
fn a_seek_in_a_film_of_two_time_bases_plays_on_to_its_end_without_a_hole() {
    for (count, breaks, ahead) in [(800, 400, 0), (300, 150, 0), (800, 100, 90_000_000)] {
        for group in [1, 4, 15] {
            let file = set_back_film(count, group, breaks, ahead);
            // One further behind a break not read yet lands by the clock of the second part.
            for at in (0..count.min(breaks + 150) / 5).step_by(7) {
                let demux = PsDemux::new(file[..4096].to_vec());
                let demux = demux.with_duration(file.len() as u64, count * 200_000_000);
                let (mut play, seen) = Play::with(&file, demux, None, [0, 1], 16);
                play.seek(Timestamp(at * 1_000_000_000 + 700_000_000));
                play.end();
                let [video, sound] = seen.map(|seen| since(&seen));
                let case = format!("{group} s apart, broken at {breaks}, {ahead} ahead, to {at}.7");
                assert_eq!(holes(&sound), [], "{case}");
                assert_eq!(late(&video, breaks), [], "{case}");
                assert_eq!(video.last(), sound.last(), "{case}");
            }
        }
    }
}

#[test]
fn a_video_that_joins_in_a_film_of_two_time_bases_starts_at_or_before_the_sound() {
    for (count, breaks, ahead) in [(300, 150, 0), (400, 100, 90_000_000)] {
        for group in [1, 8, 15] {
            let file = set_back_film(count, group, breaks, ahead);
            for units in (20..count as usize - 20).step_by(27) {
                let (mut play, [sound]) = Play::of(&file, [1], 2);
                while sound.lock().unwrap().len() < units {
                    play.pass();
                }
                let at = Timestamp(units as u64 * 200_000_000);
                let index = play.pipeline.index(play.demux).expect("an index");
                let video = play.join(0, at, index.resolve(at).expect("a restart"));
                play.end();
                let (video, sound) = (since(&video), since(&sound));
                let case = format!("{group} s apart, broken at {breaks}, {ahead} ahead, {units}");
                assert_eq!((sound.len(), holes(&sound)), (count as usize, vec![]), "{case}");
                assert_eq!(late(&video, breaks), [], "{case}");
                assert!(video[0] <= units as f64 / 5.0 + 0.01, "{} s, {case}", video[0]);
            }
        }
    }
}

/// The holes of a video, behind a break it waits for its next keyframe.
fn late(video: &[f64], breaks: u64) -> Vec<(f64, f64)> {
    let seam = breaks as f64 / 5.0 - 0.2;
    holes(video).into_iter().filter(|hole| (hole.0 - seam).abs() > 0.01).collect()
}

/// `file` with `len` bytes of padding ahead of each pack but the first, as at a higher rate.
fn padded(file: &[u8], len: usize) -> Arc<[u8]> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < file.len() {
        let next = file[at + 14..].windows(4).position(|code| code == [0, 0, 1, 0xBA]);
        let end = next.map_or(file.len(), |next| at + 14 + next);
        out.extend_from_slice(&file[at..end]);
        out.extend_from_slice(&[0, 0, 1, 0xBE, (len >> 8) as u8, len as u8]);
        out.resize(out.len() + len, 0xFF);
        at = end;
    }
    Arc::from(out)
}

/// A seek back to where the keyframes were read lands behind the one it needs. A sound that joins
/// before the miss is planned on that keyframe, and the reader starts there without a hunt.
#[test]
fn a_track_joined_behind_a_seek_back_leaves_the_video_its_keyframe() {
    let file = padded(&grouped_film(300, 8), 8_000);
    let mut wrong = Vec::new();
    for passes in 0..40 {
        let (mut play, [video]) = Play::of(&file, [0], 2);
        while video.lock().unwrap().len() < 250 {
            play.pass();
        }
        let to = Timestamp(23_000_000_000);
        play.seek(to);
        (0..passes).for_each(|_| play.pass());
        let index = play.pipeline.index(play.demux).expect("an index");
        play.join(1, to, index.resolve(to).expect("a restart"));
        play.end();
        let first = since(&video)[0];
        if first > 23.0 {
            wrong.push((passes, first));
        }
    }
    assert!(wrong.is_empty(), "passes and the first picture of a seek to 23 s, {wrong:?}");
}

/// Parts of `counts` pictures, five a second from 1 s on the clock in each, keyframes at `keys`
/// alone and a sound beside. Some 60 KB a second.
fn keyed_film(counts: &[u64], keys: &[u64]) -> Arc<[u8]> {
    let mut file = Vec::new();
    let clocked = counts.iter().flat_map(|count| 0..*count);
    for (id, at) in (0u64..).zip(clocked) {
        let mut picture = vec![0, 0, 1, 0, 0, 0x17, 0xFF];
        if keys.contains(&id) {
            picture = vec![0, 0, 1, 0xB3, 0x06, 0x00, 0x60, 0x13, 0xFF, 0xFF, 0xE0, 0x18];
            picture.extend_from_slice(&[0, 0, 1, 0xB5, 0x14, 0x8A, 0, 1, 0, 0]);
            picture.extend_from_slice(&[0, 0, 1, 0, 0, 0x0F, 0xFF]);
        }
        picture.resize(12_000, 0x5A);
        let stamp = 90_000 + at * 18_000;
        file.extend_from_slice(&pack(stamp - 45_000));
        file.extend_from_slice(&ts::pes_bytes(0xE0, Some(stamp), None, &picture, true));
        file.extend_from_slice(&ts::pes_bytes(0xC0, Some(stamp), None, &[0x5A; 100], true));
    }
    Arc::from(file)
}

/// Both breaks are read, then the video starts for 45.6 s, by a seek or as it joins the sound. Its
/// keyframe is at 29.8 s in the second part and the next one far into the third, whose clock
/// starts over at 34.2 s. Pictures where they are due and where they are shown.
fn far_behind_a_break(joins: bool) -> Vec<(f64, f64)> {
    let mut wrong = Vec::new();
    for third in [250, 270, 290] {
        let file = keyed_film(&[93, 79, 200], &[0, 150, third]);
        let demux = PsDemux::new(file[..65_536].to_vec());
        let demux = demux.with_duration(file.len() as u64, 74_000_000_000);
        let to = Timestamp(45_600_000_000);
        let (video, sound) = if joins {
            let (mut play, [sound]) = Play::with(&file, demux, None, [1], 2);
            while sound.lock().unwrap().len() < 300 {
                play.pass();
            }
            let index = play.pipeline.index(play.demux).expect("an index");
            let video = play.join(0, to, index.resolve(to).expect("a restart"));
            play.end();
            (video, sound)
        } else {
            let (mut play, [video, sound]) = Play::with(&file, demux, None, [0, 1], 2);
            while sound.lock().unwrap().len() < 200 {
                play.pass();
            }
            play.seek(to);
            play.end();
            (video, sound)
        };
        let (video, sound) = (since(&video), since(&sound));
        assert_eq!(sound.last(), Some(&73.8), "the sound is right");
        assert_eq!(video[0], 29.8, "the keyframe before");
        // Two breaks double a stamp each. 22 pictures lie ahead of the second.
        let due = (third..372).map(|id| (id - 2) as f64 / 5.0);
        wrong.extend(
            due.zip(video[22..].iter().copied()).filter(|(due, at)| (due - at).abs() > 0.01),
        );
    }
    wrong
}

#[test]
fn a_seek_ahead_of_a_clock_break_shows_the_next_keyframe_when_it_is_due() {
    assert_eq!(far_behind_a_break(false), []);
}

#[test]
fn a_video_that_joins_ahead_of_a_clock_break_shows_the_next_keyframe_when_it_is_due() {
    assert_eq!(far_behind_a_break(true), []);
}

/// Two parts of a minute, from 1 s and from 50 s on the clock. The last 25 s of the first take
/// two fifths of the bytes a second the rest does, as a quiet end.
fn quiet_end_film() -> Arc<[u8]> {
    let mut file = Vec::new();
    for (start, loud) in [(1, 175), (50, 300)] {
        for at in 0..300 {
            let mut picture = vec![0, 0, 1, 0, 0, 0x17, 0xFF];
            if at % 5 == 0 {
                picture = vec![0, 0, 1, 0xB3, 0x06, 0x00, 0x60, 0x13, 0xFF, 0xFF, 0xE0, 0x18];
                picture.extend_from_slice(&[0, 0, 1, 0xB5, 0x14, 0x8A, 0, 1, 0, 0]);
                picture.extend_from_slice(&[0, 0, 1, 0, 0, 0x0F, 0xFF]);
            }
            picture.resize(if at < loud { 10_000 } else { 4_000 }, 0x5A);
            let stamp = start * 90_000 + at * 18_000;
            file.extend_from_slice(&pack(stamp - 45_000));
            file.extend_from_slice(&ts::pes_bytes(0xE0, Some(stamp), None, &picture, true));
            file.extend_from_slice(&ts::pes_bytes(0xC0, Some(stamp), None, &[0x5A; 100], true));
        }
    }
    Arc::from(file)
}

/// Read past the break, then sought back into the first part.
#[test]
fn a_seek_back_ahead_of_a_clock_break_keeps_the_time_of_what_it_reads() {
    let file = quiet_end_film();
    let mut wrong = Vec::new();
    for to in 6..60 {
        let demux = PsDemux::new(file[..65_536].to_vec());
        let demux = demux.with_duration(file.len() as u64, 120_000_000_000);
        let (mut play, [video, sound]) = Play::with(&file, demux, None, [0, 1], 2);
        while sound.lock().unwrap().len() < 320 {
            play.pass();
        }
        play.seek(Timestamp(to * 1_000_000_000 + 500_000_000));
        play.end();
        let (video, sound) = (since(&video), since(&sound));
        // By its place from the end of the file, a fifth of a second each.
        let due = (600 - sound.len()) as f64 / 5.0;
        if (sound[0] - due).abs() > 0.01 || video[0] + 11.0 < to as f64 {
            wrong.push((to, due, sound[0], video[0]));
        }
    }
    assert!(wrong.is_empty(), "target, first sound due, its stamp, first picture, {wrong:?}");
}

/// The pictures end at 64.6 s, the sound goes on to 120 s. The video joins where its last picture
/// lies far behind, that one is handed out at the end of the file alone.
#[test]
fn a_video_that_joins_behind_its_last_picture_leaves_the_sound_to_play_once() {
    let mut wrong = Vec::new();
    for group in [5, 40] {
        let mut file = Vec::new();
        for at in 0..600u64 {
            let stamp = 90_000 + at * 18_000;
            file.extend_from_slice(&pack(stamp - 45_000));
            if at < 323 {
                let mut picture = vec![0, 0, 1, 0, 0, 0x17, 0xFF];
                if at % group == 0 {
                    picture = vec![0, 0, 1, 0xB3, 0x06, 0x00, 0x60, 0x13, 0xFF, 0xFF, 0xE0, 0x18];
                    picture.extend_from_slice(&[0, 0, 1, 0xB5, 0x14, 0x8A, 0, 1, 0, 0]);
                    picture.extend_from_slice(&[0, 0, 1, 0, 0, 0x0F, 0xFF]);
                }
                picture.resize(3_000, 0x5A);
                file.extend_from_slice(&ts::pes_bytes(0xE0, Some(stamp), None, &picture, true));
            }
            file.extend_from_slice(&ts::pes_bytes(0xC0, Some(stamp), None, &[0x5A; 1_000], true));
        }
        let file: Arc<[u8]> = Arc::from(file);
        for (joined, slots) in [360, 420, 500, 540].into_iter().flat_map(|at| [(at, 2), (at, 16)]) {
            let demux = PsDemux::new(file[..65_536].to_vec());
            let demux = demux.with_duration(file.len() as u64, 120_000_000_000);
            let (mut play, [sound]) = Play::with(&file, demux, None, [1], slots);
            while sound.lock().unwrap().len() < 590 {
                play.pass();
            }
            play.seek(Timestamp(58_000_000_000));
            play.pass();
            while sound.lock().unwrap().len() < joined - 290 {
                play.pass();
            }
            let at = Timestamp(joined as u64 * 200_000_000);
            let index = play.pipeline.index(play.demux).expect("an index");
            play.join(0, at, index.resolve(at).expect("a restart"));
            play.end();
            let sound = since(&sound);
            let due = (600 - sound.len()..600).map(|unit| unit as f64 / 5.0);
            if sound.len() > 600 || sound.iter().zip(due).any(|(at, due)| (at - due).abs() > 0.01) {
                wrong.push((group, joined, slots, sound.len(), sound.last().copied()));
            }
        }
    }
    assert!(wrong.is_empty(), "group, joined at, slots, sounds, last: {wrong:?}");
}

/// A still every `apart` seconds up to `secs` beside two sounds, `len` bytes of padding ahead of
/// each fifth of a second.
fn stills_film(secs: u64, apart: u64, len: usize) -> Arc<[u8]> {
    let mut file = Vec::new();
    for at in 0..secs * 5 {
        let stamp = 90_000 + at * 18_000;
        file.extend_from_slice(&pack(stamp - 45_000));
        if at % (apart * 5) == 0 {
            let mut picture = vec![0, 0, 1, 0xB3, 0x06, 0x00, 0x60, 0x13, 0xFF, 0xFF, 0xE0, 0x18];
            picture.extend_from_slice(&[0, 0, 1, 0xB5, 0x14, 0x8A, 0, 1, 0, 0]);
            picture.extend_from_slice(&[0, 0, 1, 0, 0, 0x0F, 0xFF]);
            picture.resize(900, 0x5A);
            file.extend_from_slice(&ts::pes_bytes(0xE0, Some(stamp), None, &picture, true));
        }
        for sound in [0xC0, 0xC1] {
            file.extend_from_slice(&ts::pes_bytes(sound, Some(stamp), None, &[0x5A; 100], true));
        }
        if len > 0 {
            file.extend_from_slice(&[0, 0, 1, 0xBE, (len >> 8) as u8, len as u8]);
            file.resize(file.len() + len, 0xFF);
        }
    }
    Arc::from(file)
}

/// The first still waits for the next one to go out. A second sound joins meanwhile.
#[test]
fn a_sound_that_joins_leaves_the_first_still_on_its_way() {
    let mut wrong = Vec::new();
    // Pulled, the last one lies 12 MB behind the reader where the sound joins.
    for (pull, len, apart) in
        [(false, 1_000, 20), (false, 20_000, 20), (true, 1_000, 20), (true, 40_000, 80)]
    {
        let secs = apart * 3 / 2;
        let file = stills_film(secs, apart, len);
        let shared: Arc<dyn Clock> = Arc::new(MockClock::starting_at(Timestamp::from_secs(1)));
        let mut p = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
        let served = Arc::new(AtomicU64::new(0));
        let from = (Arc::clone(&file), Arc::clone(&served));
        let src = p.add(MemSrc { file: from.0, pull, pos: 0, withheld: None, served: from.1 });
        let demux = PsDemux::new(file[..65_536].to_vec());
        let demux = p.add(demux.with_duration(file.len() as u64, secs * 1_000_000_000));
        p.set_element_pool_bytes(demux, 64 << 10, 16, 4 << 20);
        p.link(src.src(SrcPad(0)), demux.sink(PsDemux::IN)).expect("src to demux");
        p.set_select_all(false);
        p.preroll().expect("preroll");
        let [video, sound] = [0, 1].map(|stream| sink(&mut p, demux, stream).0);
        let run = p.step(shared).expect("step");
        let mut play = Play { pipeline: p, run, src, demux, joined: None, served };
        while sound.lock().unwrap().len() < apart as usize * 15 / 4 {
            play.pass();
        }
        let at = Timestamp(sound.lock().unwrap().last().unwrap().0.unwrap());
        let index = play.pipeline.index(play.demux).expect("an index");
        let planned = index.resolve(at).expect("a restart");
        play.join(2, at, planned);
        play.end();
        let (video, sound) = (since(&video), since(&sound));
        assert_eq!((sound.len(), holes(&sound)), (secs as usize * 5, vec![]), "the sound");
        if video != [0.0, apart as f64] {
            wrong.push((pull, len, at.0 as f64 / 1e9, planned, video));
        }
    }
    assert!(wrong.is_empty(), "pulled, padding, joined at, planned on, stills {wrong:?}");
}

/// Stills 12 s apart, the clock jumps at 18 s and only the stamps say so. A sound joined ahead of
/// that reads over it again, then a seek goes back ahead of it.
#[test]
fn a_still_held_over_a_clock_break_keeps_its_time_behind_a_join_over_it() {
    let mut wrong = Vec::new();
    for (jump, len) in [((18, 90), 2_000), ((18, 0), 2_000)] {
        let file =
            padded(&slides((&[0, 12, 24, 36, 48, 60, 72, 84], 0), 96, Some(jump), true), len);
        // The packs keep the clock of the first, the stamps alone jump.
        let mut file = file.to_vec();
        let packs: Vec<usize> = file
            .windows(4)
            .enumerate()
            .filter(|(_, code)| *code == [0, 0, 1, 0xBA])
            .map(|(at, _)| at)
            .collect();
        for (count, at) in (0u64..).zip(packs) {
            file[at..at + 14].copy_from_slice(&pack(45_000 + count * 18_000));
        }
        let file: Arc<[u8]> = Arc::from(file);
        for passes in (0..200).step_by(10) {
            let demux = PsDemux::new(file[..65_536].to_vec());
            let demux = demux.with_duration(file.len() as u64, 96_000_000_000);
            let (mut play, [sound]) = Play::with(&file, demux, None, [1], 2);
            while sound.lock().unwrap().len() < 200 {
                play.pass();
            }
            let at = Timestamp(14_000_000_000);
            let index = play.pipeline.index(play.demux).expect("an index");
            let video = play.join(0, at, index.resolve(at).expect("a restart"));
            (0..passes).for_each(|_| play.pass());
            while play.pipeline.changing() {
                play.pass();
            }
            let to = Timestamp(13_000_000_000);
            let plan = play.pipeline.control().seek_when_ready(to, SeekMode::Accurate);
            let Some(Ok(_)) = plan else { break };
            play.end();
            let first = since(&video)[0];
            if first != 12.0 {
                wrong.push((jump, passes, first));
            }
        }
    }
    assert!(wrong.is_empty(), "jump, passes, where the still of 12 s is shown {wrong:?}");
}

/// The clock starts over at 12 s. The pictures are past that when two sounds join one behind the
/// other in the first part, the second while the first is read again there.
#[test]
fn two_sounds_that_join_ahead_of_a_clock_break_keep_the_time_they_are_stored_at() {
    let file = padded(&restarted_film(300, 1, 60), 4_000);
    let mut wrong = Vec::new();
    for passes in 0..60 {
        let (mut play, [video]) = Play::of(&file, [0], 2);
        while video.lock().unwrap().len() < 90 {
            play.pass();
        }
        let index = play.pipeline.index(play.demux).expect("an index");
        let [one, two] = [2, 8].map(|secs| {
            let at = Timestamp(secs * 1_000_000_000);
            let seen = play.join(secs as u32 / 6 + 1, at, index.resolve(at).expect("a restart"));
            (0..passes).for_each(|_| play.pass());
            seen
        });
        play.end();
        for (track, seen) in [("first", one), ("second", two)] {
            let seen = since(&seen);
            // By its place from the end, the break doubles a stamp.
            let due = (300 - seen.len()) as f64 / 5.0;
            if (seen[0] - due).abs() > 0.01 || !holes(&seen).is_empty() {
                wrong.push((passes, track, due, seen[0], holes(&seen)));
            }
        }
    }
    assert!(wrong.is_empty(), "passes between, due at, stamped at, holes {wrong:?}");
}

/// Two videos beside a sound, a keyframe every `group` seconds in both.
fn two_video_film(count: u64, group: u64) -> Arc<[u8]> {
    let mut file = Vec::new();
    for at in 0..count {
        let stamp = 90_000 + at * 18_000;
        file.extend_from_slice(&pack(stamp - 45_000));
        for video in [0xE0, 0xE1] {
            let mut picture = vec![0, 0, 1, 0, 0, 0x17, 0xFF];
            if at % (group * 5) == 0 {
                picture = vec![0, 0, 1, 0xB3, 0x06, 0x00, 0x60, 0x13, 0xFF, 0xFF, 0xE0, 0x18];
                picture.extend_from_slice(&[0, 0, 1, 0xB5, 0x14, 0x8A, 0, 1, 0, 0]);
                picture.extend_from_slice(&[0, 0, 1, 0, 0, 0x0F, 0xFF]);
            }
            picture.resize(4_000, 0x5A);
            file.extend_from_slice(&ts::pes_bytes(video, Some(stamp), None, &picture, true));
        }
        file.extend_from_slice(&ts::pes_bytes(0xC0, Some(stamp), None, &[0x5A; 100], true));
    }
    Arc::from(file)
}

/// A second video joins one that plays and leaves again at once, a sound joins right behind.
#[test]
fn a_video_that_plays_goes_on_when_another_left_ahead_of_its_restart() {
    let mut wrong = Vec::new();
    for group in [4, 8, 15] {
        let file = two_video_film(300, group);
        for (between, behind) in (0..4).flat_map(|one| (0..4).map(move |two| (one, two))) {
            let demux = PsDemux::new(file[..65_536].to_vec());
            let demux = demux.with_duration(file.len() as u64, 60_000_000_000);
            let (mut play, [video]) = Play::with(&file, demux, None, [0], 2);
            while video.lock().unwrap().len() < 200 {
                play.pass();
            }
            let at = Timestamp(39_800_000_000);
            let index = play.pipeline.index(play.demux).expect("an index");
            let planned = index.resolve(at).expect("a restart");
            play.join(1, at, planned);
            (0..between).for_each(|_| play.pass());
            play.leave();
            (0..behind).for_each(|_| play.pass());
            let sound = play.join(2, at, planned);
            play.end();
            let (video, sound) = (since(&video), since(&sound));
            if video.len() != 300 || !holes(&video).is_empty() || !holes(&sound).is_empty() {
                wrong.push((group, between, behind, video.len(), holes(&video), holes(&sound)));
            }
        }
    }
    assert!(wrong.is_empty(), "group, passes, pictures of 300, holes {wrong:?}");
}

/// Pictures up to 26 s and stills behind them, beside a sound, 12 s from 40 s on the clock and
/// 60 s from 1 s on. The sound is at 30 s when the video joins at 25 s and reads on over the break
/// to the next still.
#[test]
fn a_still_ahead_of_where_the_reader_went_back_keeps_its_time_and_the_sound_too() {
    let mut wrong = Vec::new();
    for stills in [&[0u64, 50, 200][..], &[0, 50, 200, 240, 300]] {
        let mut file = Vec::new();
        for id in 0..360u64 {
            let stamp =
                if id < 60 { 40 * 90_000 + id * 18_000 } else { 90_000 + (id - 60) * 18_000 };
            file.extend_from_slice(&pack(stamp - 45_000));
            if stills.contains(&id) {
                let mut picture =
                    vec![0, 0, 1, 0xB3, 0x06, 0x00, 0x60, 0x13, 0xFF, 0xFF, 0xE0, 0x18];
                picture.extend_from_slice(&[0, 0, 1, 0xB5, 0x14, 0x8A, 0, 1, 0, 0]);
                picture.extend_from_slice(&[0, 0, 1, 0, 0, 0x0F, 0xFF]);
                picture.resize(900, 0x5A);
                file.extend_from_slice(&ts::pes_bytes(0xE0, Some(stamp), None, &picture, true));
            }
            if (51..130).contains(&id) {
                let mut picture = vec![0, 0, 1, 0, 0, 0x17, 0xFF];
                picture.resize(900, 0x5A);
                file.extend_from_slice(&ts::pes_bytes(0xE0, Some(stamp), None, &picture, true));
            }
            file.extend_from_slice(&ts::pes_bytes(0xC0, Some(stamp), None, &[0x5A; 100], true));
            file.extend_from_slice(&ts::pes_bytes(0xBE, None, None, &[0xFF; 12_000], true));
        }
        let file: Arc<[u8]> = Arc::from(file);
        let demux = PsDemux::new(file[..65_536].to_vec());
        let demux = demux.with_duration(file.len() as u64, 72_000_000_000);
        let (mut play, [sound]) = Play::with(&file, demux, None, [1], 2);
        while sound.lock().unwrap().len() < 150 {
            play.pass();
        }
        let at = Timestamp(25_000_000_000);
        let index = play.pipeline.index(play.demux).expect("an index");
        let video = play.join(0, at, index.resolve(at).expect("a restart"));
        play.end();
        let (video, sound) = (since(&video), since(&sound));
        // The break doubles a stamp.
        let due: Vec<f64> = stills[2..].iter().map(|id| (id - 1) as f64 / 5.0).collect();
        if !video.ends_with(&due) || !holes(&sound).is_empty() || sound.last() != Some(&71.6) {
            wrong.push((due, video, holes(&sound), sound.last().copied()));
        }
    }
    assert!(wrong.is_empty(), "stills due, shown, holes of the sound, its end {wrong:?}");
}

/// Seeking back across a clock restart already played over keeps continuous timestamps on replay.
#[test]
fn a_seek_back_over_a_clock_restart_keeps_timestamps_continuous() {
    let play_and_seek_back = |breaks: u64, read_before_seek: usize| -> (Vec<(f64, f64)>, f64) {
        let file = restarted_film(400, 4, breaks);
        let demux = PsDemux::new(file[..4096].to_vec())
            .with_duration(file.len() as u64, 80_000_000_000);
        let (mut play, [_video, sound]) = Play::with(&file, demux, None, [0, 1], 2);
        while sound.lock().unwrap().len() < read_before_seek {
            play.pass();
        }
        play.seek(Timestamp(5_700_000_000));
        play.end();
        let sound = since(&sound);
        (holes(&sound), *sound.last().expect("sound"))
    };
    assert_eq!(play_and_seek_back(400, 250), (vec![], 79.8));
    assert_eq!(play_and_seek_back(150, 100), (vec![], 79.6));
    assert_eq!(play_and_seek_back(150, 250), (vec![], 79.6));
}

/// A DISCONT buffer in pushed mode drops any partial PES carried across the gap.
#[test]
fn a_pushed_discont_drops_carried_partial_pes() {
    struct DiscontPush {
        stage: u8,
    }

    impl Element for DiscontPush {
        fn desc(&self) -> &'static ElementDesc {
            &SRC
        }

        fn preroll(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
            ctx.publish_serves(Serves::FILE);
            Ok(())
        }

        fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
            ctx.publish_serves(Serves::FILE);
            Ok(())
        }

        fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
            let partial_video = [0x00, 0x00, 0x01, 0xE0, 0x00, 0x20, 0x80];
            let complete_audio = [0x00, 0x00, 0x01, 0xC0, 0x00, 0x04, 0x0F, 0xAA, 0xBB, 0xCC];
            let (bytes, flags) = match self.stage {
                0 => (&partial_video[..], BufferFlags::empty()),
                1 => (&complete_audio[..], BufferFlags::DISCONT),
                _ => return Ok(Flow::Eos),
            };
            let Some(mut buf) = ctx.try_alloc() else {
                return Ok(Flow::Ok);
            };
            buf.memory.as_mut_full()[..bytes.len()].copy_from_slice(bytes);
            buf.memory.set_len(bytes.len());
            buf.flags = flags;
            ctx.out(SrcPad(0)).push(buf);
            self.stage += 1;
            Ok(Flow::Ok)
        }
    }

    struct PayloadSink {
        seen: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl Element for PayloadSink {
        fn desc(&self) -> &'static ElementDesc {
            &SINK
        }

        fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
            while let Some(buf) = inputs.pop() {
                self.seen.lock().expect("seen").push(buf.memory.data().to_vec());
            }
            Ok(Flow::Ok)
        }
    }

    let file = grouped_film(32, 1);
    let mut pipeline = Pipeline::new();
    let src = pipeline.add(DiscontPush { stage: 0 });
    let demux = pipeline.add(PsDemux::new(file[..4096].to_vec()));
    pipeline.set_element_pool_bytes(demux, 64 << 10, 16, 4 << 20);
    pipeline.link(src.src(SrcPad(0)), demux.sink(PsDemux::IN)).expect("src to demux");
    pipeline.set_select_all(false);
    pipeline.preroll().expect("preroll");
    let pad = pipeline.select(demux, 1).expect("audio pad");
    let seen: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = pipeline.add(PayloadSink { seen: Arc::clone(&seen) });
    pipeline.link(demux.src(pad), sink.sink(SinkPad(0))).expect("demux to sink");
    pipeline.run().expect("run ends");

    let actual = seen.lock().expect("seen").clone();
    assert_eq!(actual, vec![vec![0xAA, 0xBB, 0xCC]]);
}

/// Dropping an oversized key picture leaves `need_key` set so delta pictures wait for the next
/// key picture.
#[test]
fn dropped_oversized_key_picture_keeps_need_key() {
    let make_picture = |is_key: bool, len: usize| {
        let mut picture = if is_key {
            let mut picture = vec![0, 0, 1, 0xB3, 0x06, 0x00, 0x60, 0x13, 0xFF, 0xFF, 0xE0, 0x18];
            picture.extend_from_slice(&[0, 0, 1, 0xB5, 0x14, 0x8A, 0, 1, 0, 0]);
            picture.extend_from_slice(&[0, 0, 1, 0, 0, 0x0F, 0xFF]);
            picture
        } else {
            vec![0, 0, 1, 0, 0, 0x17, 0xFF]
        };
        picture.resize(len, 0x5A);
        picture
    };

    let mut bytes = Vec::new();
    for (ordinal, (is_key, len)) in [
        (true, 5 << 20),
        (false, 900),
        (false, 900),
        (true, 900),
        (false, 900),
        (false, 900),
    ]
    .into_iter()
    .enumerate()
    {
        let stamp = 90_000 + ordinal as u64 * 18_000;
        bytes.extend_from_slice(&pack(stamp - 45_000));
        let picture = make_picture(is_key, len);
        for (chunk_idx, chunk) in picture.chunks(60_000).enumerate() {
            let pts = (chunk_idx == 0).then_some(stamp);
            bytes.extend_from_slice(&ts::pes_bytes(0xE0, pts, None, chunk, true));
        }
    }
    let file: Arc<[u8]> = Arc::from(bytes);

    let mut pipeline = Pipeline::new();
    let src = pipeline.add(MemSrc {
        file: Arc::clone(&file),
        pull: false,
        pos: 0,
        withheld: None,
        served: Arc::default(),
    });
    let demux = pipeline.add(PsDemux::new(file.to_vec()));
    pipeline.set_element_pool_bytes(demux, 16 << 20, 16, 4 << 20);
    pipeline.link(src.src(SrcPad(0)), demux.sink(PsDemux::IN)).expect("src -> demux");
    pipeline.set_select_all(false);
    pipeline.preroll().expect("preroll");
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let pad = pipeline.select(demux, 0).expect("video pad");
    let sink = pipeline.add(RecSink { seen: Arc::clone(&seen) });
    pipeline.link(demux.src(pad), sink.sink(SinkPad(0))).expect("demux -> sink");
    pipeline.run().expect("run ends");

    let seen = seen.lock().expect("seen");
    let first = seen.first().expect("next keyframe emitted");
    assert!(key(first) && first.0 == Some(600_000_000), "first={first:?}");
}
