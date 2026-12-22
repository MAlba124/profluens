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
    let src = p.add(MemSrc { file: Arc::clone(&film.bytes), pull, pos: 0 });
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
        let stamp = 90_000 + at * 18_000;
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

/// A pulled run in steps of a film of known length.
struct Play {
    pipeline: Pipeline,
    run: profluens_core::sched::Stepped,
    src: ElementId,
    demux: ElementId,
}

impl Play {
    /// `streams` of `file` through a pool of `slots`, and what each hands on.
    fn of<const PICKED: usize>(
        file: &Arc<[u8]>,
        streams: [u32; PICKED],
        slots: u32,
    ) -> (Play, [Seen; PICKED]) {
        let shared: Arc<dyn Clock> = Arc::new(MockClock::starting_at(Timestamp::from_secs(1)));
        let mut p = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
        let src = p.add(MemSrc { file: Arc::clone(file), pull: true, pos: 0 });
        let known = PsDemux::new(file[..4096].to_vec());
        let demux = p.add(known.with_duration(file.len() as u64, 60_000_000_000));
        p.set_element_pool_bytes(demux, 64 << 10, slots, 4 << 20);
        p.link(src.src(SrcPad(0)), demux.sink(PsDemux::IN)).expect("src to demux");
        p.set_select_all(false);
        p.preroll().expect("preroll");
        let seen = streams.map(|stream| sink(&mut p, demux, stream));
        let run = p.step(shared).expect("step");
        (Play { pipeline: p, run, src, demux }, seen)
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
        let seen = sink(&mut self.pipeline, self.demux, stream);
        let (byte, time) = planned;
        while self.pipeline.changing() {
            self.pass();
        }
        let targets = [(self.src, byte, time), (self.demux, byte, time)];
        self.pipeline.commit_at(at, &targets).expect("commit");
        seen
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

fn sink(p: &mut Pipeline, demux: ElementId, stream: u32) -> Seen {
    let seen = Seen::default();
    let pad = p.select(demux, stream).expect("select");
    let sink = p.add(RecSink { seen: Arc::clone(&seen) });
    p.link(demux.src(pad), sink.sink(SinkPad(0))).expect("demux to sink");
    seen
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
    let src = p.add(MemSrc { file: Arc::clone(file), pull: false, pos: 0 });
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
        let src = p.add(MemSrc { file: Arc::clone(file), pull, pos: 0 });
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
