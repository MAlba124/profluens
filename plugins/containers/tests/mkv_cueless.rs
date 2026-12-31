//! Seeks and track changes in a pulled Matroska file without Cues.
#![cfg(all(feature = "mkv_demux", feature = "mkv_mux"))]
// Test fixtures and a test rig, not an element.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use profluens_containers::mkv::ebml::{self, id};
use profluens_containers::mkv::{
    Cue, Cues, MatroskaWriter, MkvDemux, TrackConfig, parse_seek_head,
};
use profluens_core::batch::Inputs;
use profluens_core::buffer::BufferFlags;
use profluens_core::clock::{Clock, MockClock};
use profluens_core::command::ALL;
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::format::OfferDesc;
use profluens_core::id::{ElementId, SinkPad, SrcPad};
use profluens_core::log::DebugSpec;
use profluens_core::pipeline::{Pipeline, SeekMode, SeekPlan};
use profluens_core::pull::Ask;
use profluens_core::sched::Stepped;
use profluens_core::time::Timestamp;
use profluens_core::topology::Leave;

const S: u64 = 1_000_000_000;
const MS: u64 = 1_000_000;
const PICTURE_MS: u64 = 40;
const SOUND_MS: u64 = 32;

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

type Asked = Arc<Mutex<Vec<(u64, u32)>>>;

struct MemSrc {
    file: Arc<[u8]>,
    /// The offset of a read not served before `lets_go`.
    withheld: Option<u64>,
    lets_go: Arc<AtomicBool>,
    asked: Asked,
    /// How it hands its file out.
    serves: Serving,
    /// The film was pushed since the start or the last flush. A source is run again after its
    /// end while the demuxer drains, and a film pushed on each would never let it.
    pushed: bool,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Serving {
    Ranges,
    /// All in one push, no range offered.
    Pushed,
    /// Each read comes back empty, as past the end.
    Empty,
    /// It ends without a push, no range offered.
    Nothing,
}

impl Element for MemSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        if matches!(self.serves, Serving::Ranges | Serving::Empty) {
            ctx.offer_ranges(OUT);
        }
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        if self.serves == Serving::Nothing || self.pushed {
            return Ok(Flow::Eos);
        }
        if self.serves == Serving::Pushed {
            self.pushed = true;
            let mut buf = ctx.alloc_exact(self.file.len()).expect("a film within the exact cap");
            buf.memory.as_mut_full()[..self.file.len()].copy_from_slice(&self.file);
            buf.memory.set_len(self.file.len());
            ctx.out(OUT).push(buf);
            return Ok(Flow::Eos);
        }
        while let Some(Ask { offset, len, tag, mut buf }) = ctx.next_ask(OUT) {
            if self.withheld == Some(offset) && !self.lets_go.load(Ordering::Relaxed) {
                continue;
            }
            self.asked.lock().unwrap().push((offset, len));
            let from = offset.min(self.file.len() as u64) as usize;
            let whole = (len as usize).min(self.file.len() - from);
            let n = if self.serves == Serving::Empty { 0 } else { whole };
            buf.memory.as_mut_full()[..n].copy_from_slice(&self.file[from..from + n]);
            buf.memory.set_len(n);
            ctx.serve(OUT, tag, buf);
        }
        Ok(if ctx.asks_over(OUT) { Flow::Eos } else { Flow::Ok })
    }

    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        self.pushed &= !matches!(event, Event::FlushStart);
        Ok(())
    }
}

/// The stamp in ms and the key flag of each frame.
type Frames = Vec<(u64, bool)>;

#[derive(Default)]
struct Rec {
    flushes: usize,
    /// Since the last flush.
    frames: Frames,
    ended: bool,
}

type Seen = Arc<Mutex<Rec>>;

struct RecSink(Seen, Arc<AtomicBool>);

impl Element for RecSink {
    fn desc(&self) -> &'static ElementDesc {
        &SINK
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(buf) = (!self.1.load(Ordering::Relaxed)).then(|| inputs.pop()).flatten() {
            if let (false, Some(pts)) = (buf.flags.contains(BufferFlags::HEADER), buf.pts.nanos()) {
                let key = buf.flags.contains(BufferFlags::KEYFRAME);
                self.0.lock().unwrap().frames.push((pts / MS, key));
            }
        }
        Ok(Flow::Ok)
    }

    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if matches!(event, Event::FlushStart) {
            let mut rec = self.0.lock().unwrap();
            rec.flushes += 1;
            rec.frames.clear();
            rec.ended = false;
        }
        self.0.lock().unwrap().ended |= matches!(event, Event::Eos);
        Ok(())
    }
}

/// The demuxer's pool, a second or so of film, so no pass reads far ahead of what went out.
const POOL_BYTES: u64 = 128 << 10;

const VIDEO: u32 = 0;
const SOUND: u32 = 1;
const TEXT: u32 = 2;

/// Pictures each [`PICTURE_MS`], sound each [`SOUND_MS`] and captions, a Cluster each second.
struct Film<'a> {
    /// Its head says how long it is.
    lasts: bool,
    /// The second the first Cluster is of.
    begins: u64,
    secs: u64,
    /// The time in s a Cluster states for its second.
    states: &'a dyn Fn(u64) -> u64,
    /// Each picture block is a lace of two, the second without a stamp.
    laced: bool,
    /// The seconds a keyframe heads.
    key: &'a dyn Fn(u64) -> bool,
    /// How far apart the keyframes of such a second are in ms.
    apart: u64,
    /// The bytes of each picture in a second, none in one of 0.
    picture: &'a dyn Fn(u64) -> usize,
    /// `(start, duration)` in ms.
    captions: &'a [(u64, u64)],
    /// The CodecID of the captions.
    text: &'a str,
    /// Its Clusters say no size, as a browser leaves them.
    open: bool,
    /// The seconds each sound block lies ahead of the pictures beside it.
    ahead: u64,
}

const FILM: Film<'static> = Film {
    lasts: true,
    begins: 0,
    secs: 0,
    states: &|s| s,
    laced: false,
    key: &|_| true,
    apart: 1_000,
    picture: &|_| 2 << 10,
    captions: &[],
    text: "S_TEXT/UTF8",
    open: false,
    ahead: 0,
};

impl Film<'_> {
    fn build(&self) -> Vec<u8> {
        let mut writer = MatroskaWriter::new(vec![
            TrackConfig::vp8(1, 320, 240),
            TrackConfig::audio(2, "A_AC3", Vec::new(), 48_000.0, 2, 0),
            TrackConfig::audio(3, self.text, Vec::new(), 0.0, 0, 0),
        ]);
        if self.lasts {
            writer.set_duration_ns(self.secs * S);
        }
        let mut out = Vec::new();
        writer.write_header(&mut out).unwrap();
        for sec in self.begins..self.secs {
            // (ms into the Cluster, track, payload)
            let mut blocks: Vec<(u64, u8, Vec<u8>)> = Vec::new();
            let within = |ms: &u64| ms / 1_000 == sec;
            let picture = (self.picture)(sec);
            let pictures = (sec * 1_000..).step_by(PICTURE_MS as usize).take_while(within);
            for ms in pictures.filter(|_| picture > 0) {
                // a lace of fixed sizes says the frames past the first ahead of them
                let mut data = vec![0x10; picture];
                data[0] |= u8::from(ms % 1_000 % self.apart != 0 || !(self.key)(sec));
                if self.laced {
                    data.insert(0, 1);
                }
                blocks.push((ms % 1_000, 1, data));
            }
            let first = (sec * 1_000).next_multiple_of(SOUND_MS);
            for ms in (first..).step_by(SOUND_MS as usize).take_while(within) {
                blocks.push((ms % 1_000 + self.ahead * 1_000, 2, vec![0x0B; 400]));
            }
            for (ms, _) in self.captions.iter().filter(|(ms, _)| within(ms)) {
                blocks.push((ms % 1_000, 3, b"caption".to_vec()));
            }
            blocks.sort_by_key(|block| (block.0, block.1));
            let mut cluster = Vec::new();
            ebml::write_uint(&mut cluster, id::TIMESTAMP, (self.states)(sec) * 1_000);
            for (at, track, data) in blocks {
                let key = track != 1 || (at % self.apart == 0 && (self.key)(sec));
                let lace = if self.laced && track == 1 { 0x04 } else { 0 };
                let flags = lace | if key && track != 3 { 0x80 } else { 0 };
                let mut block = vec![0x80 | track, (at >> 8) as u8, at as u8, flags];
                block.extend_from_slice(&data);
                if track != 3 {
                    ebml::write_binary(&mut cluster, id::SIMPLE_BLOCK, &block);
                    continue;
                }
                let of = |caption: &&(u64, u64)| caption.0 == sec * 1_000 + at;
                let mut group = Vec::new();
                ebml::write_binary(&mut group, id::BLOCK, &block);
                let duration = self.captions.iter().find(of).unwrap().1;
                ebml::write_uint(&mut group, id::BLOCK_DURATION, duration);
                ebml::write_binary(&mut cluster, id::BLOCK_GROUP, &group);
            }
            if self.open {
                out.extend_from_slice(id::CLUSTER);
                out.push(0xFF);
                out.extend_from_slice(&cluster);
            } else {
                ebml::write_binary(&mut out, id::CLUSTER, &cluster);
            }
        }
        sized(&out)
    }
}

/// `out` with the size of its Segment.
fn sized(out: &[u8]) -> Vec<u8> {
    let at = out.windows(4).position(|w| w == id::SEGMENT).expect("a Segment") + 4;
    assert_eq!(out[at], 0xFF, "the writer leaves the size unknown");
    let size = (out.len() - at - 1) as u64;
    let mut sized = out[..at].to_vec();
    sized.push(0x01);
    sized.extend_from_slice(&size.to_be_bytes()[1..]);
    sized.extend_from_slice(&out[at + 1..]);
    sized
}

/// Where the Cluster of each second starts.
fn clusters(file: &[u8]) -> Vec<u64> {
    let is = |(_, window): &(usize, &[u8])| *window == id::CLUSTER;
    file.windows(4).enumerate().filter(is).map(|(at, _)| at as u64).collect()
}

struct Play {
    pipeline: Pipeline,
    run: Stepped,
    clock: MockClock,
    src: ElementId,
    demux: ElementId,
    seen: [Seen; 3],
    asked: Asked,
    /// The source serves what it withheld when asked again, as behind a seek.
    lets_go: Arc<AtomicBool>,
    /// The sinks take nothing.
    stuck: Arc<AtomicBool>,
    seeks: usize,
    /// Of the streams linked from the start, in their order.
    sinks: Vec<ElementId>,
}

impl Play {
    fn of(file: &[u8], streams: &[u32]) -> Play {
        Play::withholding(None, file, streams)
    }

    fn withholding(withheld: Option<u64>, file: &[u8], streams: &[u32]) -> Play {
        Play::with(Serving::Ranges, withheld, file, streams, |demux| demux)
    }

    fn with(
        serves: Serving,
        withheld: Option<u64>,
        file: &[u8],
        streams: &[u32],
        set: impl Fn(MkvDemux) -> MkvDemux,
    ) -> Play {
        let clock = MockClock::starting_at(Timestamp::from_secs(1));
        let shared = Arc::new(clock.clone());
        let mut p = Pipeline::with(DebugSpec::default(), false, shared.clone());
        p.set_select_all(false);
        let (seen, asked) = (<[Seen; 3]>::default(), Asked::default());
        let (lets_go, stuck) = <(Arc<AtomicBool>, Arc<AtomicBool>)>::default();
        let src = p.add(MemSrc {
            file: Arc::from(file),
            withheld,
            lets_go: Arc::clone(&lets_go),
            asked: Arc::clone(&asked),
            serves,
            pushed: false,
        });
        let head = file[..clusters(file)[0] as usize].to_vec();
        let demux = p.add(set(MkvDemux::new(head)));
        p.set_element_pool(src, 1 << 20, 8);
        p.set_element_pool_bytes(demux, 128 << 10, 32, POOL_BYTES);
        p.link(src.src(OUT), demux.sink(MkvDemux::IN)).unwrap();
        p.preroll().unwrap();
        let mut sinks = Vec::new();
        for &stream in streams {
            sinks.push(Play::link(&mut p, demux, stream, &seen, &stuck));
        }
        let run = p.step(shared).unwrap();
        Play { pipeline: p, run, clock, src, demux, seen, asked, lets_go, stuck, seeks: 0, sinks }
    }

    fn link(
        p: &mut Pipeline,
        demux: ElementId,
        stream: u32,
        seen: &[Seen; 3],
        stuck: &Arc<AtomicBool>,
    ) -> ElementId {
        let pad = p.select(demux, stream).unwrap();
        let sink = p.add(RecSink(Arc::clone(&seen[stream as usize]), Arc::clone(stuck)));
        p.link(demux.src(pad), sink.sink(SinkPad(0))).unwrap();
        sink
    }

    /// Runs until `done` or the end.
    fn until(&mut self, done: impl Fn(&Play) -> bool) {
        for _ in 0..5_000_000u64 {
            if done(self) || !self.pass() {
                return;
            }
        }
        panic!("the run did not end");
    }

    /// False at the end.
    fn pass(&mut self) -> bool {
        self.run.service();
        let ready: Vec<_> = (0..self.run.groups()).filter(|group| self.run.ready(*group)).collect();
        for group in &ready {
            self.run.pass(*group).expect("a pass");
        }
        if !ready.is_empty() {
            return true;
        }
        let Some(to) = self.run.next_deadline() else { return false };
        self.clock.advance(Timestamp(to.0.saturating_sub(self.clock.now().0).max(1)));
        true
    }

    /// `count` frames of `stream` came behind the latest seek.
    fn came(&self, stream: u32, count: usize) -> bool {
        let rec = self.seen[stream as usize].lock().unwrap();
        rec.flushes == self.seeks && rec.frames.len() >= count
    }

    fn taken(&self, stream: u32) -> Frames {
        self.seen[stream as usize].lock().unwrap().frames.clone()
    }

    fn seek(&mut self, ms: u64) {
        let to = Timestamp(ms * MS);
        let plan = loop {
            match self.pipeline.control().seek_when_ready(to, SeekMode::Accurate) {
                Some(plan) => break plan,
                None => assert!(self.pass(), "never ready"),
            }
        };
        assert!(matches!(plan, Ok(SeekPlan::Seek { .. })), "{plan:?}");
        self.asked.lock().unwrap().clear();
        self.seeks += 1;
    }

    /// How often the reads went back by more than the pool holds, the walk starting over.
    fn restarts(&self) -> usize {
        let asked = self.asked.lock().unwrap();
        asked.windows(2).filter(|pair| pair[1].0 + POOL_BYTES < pair[0].0).count()
    }

    /// `stream` joins to present from `at_ms`, read from the Cluster of `key_s`.
    fn join(&mut self, stream: u32, at_ms: u64, (byte, key_s): (u64, u64)) {
        Play::link(&mut self.pipeline, self.demux, stream, &self.seen, &self.stuck);
        let key = Timestamp(key_s * S);
        let targets = [(self.src, byte, key), (self.demux, byte, key)];
        self.pipeline.commit_at(Timestamp(at_ms * MS), &targets).unwrap();
    }
}

/// The first two neighbours of `frames` not `step` apart.
fn hole(frames: &[(u64, bool)], step: u64) -> Option<(u64, u64)> {
    frames.windows(2).map(|pair| (pair[0].0, pair[1].0)).find(|pair| pair.1 != pair.0 + step)
}

#[test]
fn a_sound_joined_ahead_of_what_the_video_read_leaves_no_hole_in_the_pictures() {
    let film = Film { secs: 30, key: &|s| s % 2 == 0, ..FILM };
    let file = film.build();
    // read before the seek, so the demuxer takes its byte as it stands
    let key = (clusters(&file)[14], 14);
    let mut holes = Vec::new();
    for pictures in 1..45 {
        let mut play = Play::of(&file, &[VIDEO]);
        play.until(|play| play.came(VIDEO, 16 * 25));
        play.seek(12_300);
        play.until(|play| play.came(VIDEO, pictures));
        play.join(SOUND, 15_300, key);
        play.until(|_| false);
        let (video, sound) = (play.taken(VIDEO), play.taken(SOUND));
        assert!(video[0].0 <= 12_300 && video[0].1, "{:?} behind {pictures}", video[0]);
        assert_eq!(video.last(), Some(&(29_960, false)));
        holes.extend(hole(&video, PICTURE_MS).map(|hole| (pictures, hole)));
        assert!(sound[0].0 <= 15_300, "{:?} behind {pictures} pictures", sound[0]);
        assert_eq!(hole(&sound, SOUND_MS), None);
    }
    assert_eq!(holes, []);
}

#[test]
fn a_sound_switched_behind_the_end_of_the_video_reads_nothing_of_it_again() {
    let picture = |s| if s < 5 { 2 << 10 } else { 0 };
    let captions = [(1_000, 2_000)];
    let film =
        Film { secs: 120, key: &|s| s % 2 == 0, picture: &picture, captions: &captions, ..FILM };
    let file = film.build();
    let byte = clusters(&file)[80];
    let mut play = Play::of(&file, &[VIDEO, SOUND, TEXT]);
    play.until(|play| play.asked.lock().unwrap().iter().any(|ask| ask.0 > byte));
    play.asked.lock().unwrap().clear();
    play.pipeline.remove(play.sinks[1], Leave::Cut).unwrap();
    play.join(SOUND, 82_000, (byte, 80));
    play.until(|_| false);
    let first = play.asked.lock().unwrap().iter().map(|ask| ask.0).min();
    assert!(first >= Some(clusters(&file)[65]), "{first:?} asked, the sound starts at 80 s");
}

/// The pictures and the sound of a run that seeks to `to_ms` before it read anything.
fn sought(file: &[u8], to_ms: u64) -> (Play, Frames, Frames) {
    let mut play = Play::of(file, &[VIDEO, SOUND]);
    play.seek(to_ms);
    play.until(|_| false);
    let (video, sound) = (play.taken(VIDEO), play.taken(SOUND));
    (play, video, sound)
}

/// `sound` starts at `to_ms` and runs on without a hole.
fn sounds_from(sound: &[(u64, bool)], to_ms: u64) {
    let start = to_ms.saturating_sub(2 * SOUND_MS)..=to_ms;
    assert!(start.contains(&sound[0].0), "{:?} for {to_ms}", sound[0]);
    assert_eq!(hole(sound, SOUND_MS), None, "{to_ms}");
}

#[test]
fn an_exact_seek_starts_at_the_last_key_before_its_target_however_far_apart_they_are() {
    for apart in [6, 10, 12, 20, 30] {
        let film = Film { secs: 100, key: &|s| s % apart == 0, ..FILM };
        let file = film.build();
        for to_ms in [2_000, 7_300, 15_300, 29_990, 47_000, 60_000, 66_600, 89_900, 99_990] {
            let (_, video, sound) = sought(&file, to_ms);
            let key = to_ms / 1_000 / apart * apart * 1_000;
            assert_eq!(video[0], (key, true), "{to_ms} with a key each {apart} s");
            assert_eq!(hole(&video, PICTURE_MS), None);
            assert_eq!(video.last(), Some(&(99_960, false)));
            sounds_from(&sound, to_ms);
        }
    }
}

#[test]
fn a_seek_far_behind_its_key_reads_at_most_forty_seconds_back_for_one() {
    let key = |s| s == 0 || s == 10 || s == 500;
    let film = Film { secs: 600, key: &key, ..FILM };
    let file = film.build();
    let at = clusters(&file);
    let mut play = Play::of(&file, &[VIDEO, SOUND]);
    play.until(|play| play.came(VIDEO, 12 * 25));
    play.seek(300_000);
    play.until(|_| false);
    let (video, sound) = (play.taken(VIDEO), play.taken(SOUND));
    assert_eq!(video[0], (500_000, true), "the next one");
    sounds_from(&sound, 300_000);
    let asked = play.asked.lock().unwrap();
    let before = asked.iter().filter(|ask| (1..at[300]).contains(&ask.0));
    let (first, bytes) = before
        .fold((u64::MAX, 0), |(first, bytes), ask| (first.min(ask.0), bytes + u64::from(ask.1)));
    assert!(first > at[258], "{first} is behind {}", at[258]);
    assert!(bytes < at[380] - at[300], "{bytes} read ahead of the target");
}

#[test]
fn a_seek_whose_first_byte_lies_far_off_its_time_still_starts_before_its_target() {
    let (heavy, light) = (6 << 10, 200);
    for (first, then) in [(heavy, light), (light, heavy)] {
        let picture = |s| if s < 60 { first } else { then };
        let film = Film { secs: 120, key: &|s| s % 4 == 0, picture: &picture, ..FILM };
        let file = film.build();
        for to_ms in [10_100, 30_100, 55_100, 65_100, 90_100, 110_100] {
            let (_, video, sound) = sought(&file, to_ms);
            assert!(video[0].0 <= to_ms && video[0].1, "{:?} for {to_ms}", video[0]);
            assert_eq!(hole(&video, PICTURE_MS), None);
            sounds_from(&sound, to_ms);
        }
    }
}

#[test]
fn a_seek_past_the_last_picture_starts_at_the_last_key() {
    let picture = |s| if s < 100 { 2 << 10 } else { 0 };
    let film = Film { secs: 120, key: &|s| s % 10 == 0, picture: &picture, ..FILM };
    let (_, video, sound) = sought(&film.build(), 110_000);
    assert_eq!((video[0], video.last()), ((90_000, true), Some(&(99_960, false))));
    sounds_from(&sound, 110_000);
}

#[test]
fn a_seek_starts_no_earlier_than_a_key_read_before_its_target() {
    let film = Film { secs: 60, key: &|s| s % 10 == 0, ..FILM };
    let mut play = Play::of(&film.build(), &[VIDEO, SOUND]);
    play.until(|play| play.came(VIDEO, 12 * 25));
    play.seek(17_300);
    play.until(|_| false);
    assert_eq!(play.taken(VIDEO)[0], (10_000, true));
}

/// A recording never finished says no duration to estimate by.
#[test]
fn a_seek_back_in_a_film_of_unknown_length_starts_at_the_key_read_before_it() {
    for (apart, to_ms, starts) in
        [(1, 0, 0), (1, 1_300, 1_000), (10, 4_000, 0), (10, 17_300, 10_000)]
    {
        let film = Film { lasts: false, secs: 60, key: &|s| s % apart == 0, ..FILM };
        let mut play = Play::of(&film.build(), &[VIDEO, SOUND]);
        play.until(|play| play.came(VIDEO, 1 + to_ms as usize / 40));
        play.seek(to_ms);
        play.until(|_| false);
        let video = play.taken(VIDEO);
        assert_eq!(video[0], (starts, true), "{to_ms} with a key each {apart} s");
        assert_eq!((hole(&video, PICTURE_MS), video.last()), (None, Some(&(59_960, false))));
        sounds_from(&play.taken(SOUND), to_ms);
    }
}

#[test]
fn a_seek_ahead_in_a_film_of_unknown_length_starts_at_the_last_key_before_its_target() {
    let film = Film { lasts: false, secs: 60, key: &|s| s % 10 == 0, ..FILM };
    for (to_ms, key_ms) in [(47_300, 40_000), (90_000, 50_000)] {
        let mut play = Play::of(&film.build(), &[VIDEO, SOUND]);
        play.until(|play| play.came(VIDEO, 12 * 25));
        play.seek(to_ms);
        play.until(|_| false);
        let video = play.taken(VIDEO);
        assert_eq!((video[0], hole(&video, PICTURE_MS)), ((key_ms, true), None));
        assert_eq!(video.last(), Some(&(59_960, false)));
    }
}

/// A key each second. A run of it to 150 s has read far past the last key published.
const LAGS: Film<'static> = Film { lasts: false, secs: 220, picture: &|_| 100, ..FILM };

fn lagging(film: &Film<'_>, streams: &[u32]) -> (Play, Vec<u64>) {
    let file = film.build();
    let mut play = Play::of(&file, streams);
    play.until(|play| play.came(VIDEO, 150 * 25));
    let published = play.pipeline.index(play.demux).unwrap();
    assert!((100..120).contains(&published.entries.len()), "{}", published.entries.len());
    (play, clusters(&file))
}

impl Play {
    fn first_asked(&self) -> u64 {
        self.asked.lock().unwrap().iter().map(|ask| ask.0).min().unwrap()
    }
}

#[test]
fn a_seek_starts_at_the_last_key_read_before_its_target_though_it_is_not_published() {
    for (lasts, to_ms) in [false, true]
        .into_iter()
        .flat_map(|lasts| [30_500, 99_100, 139_500, 140_000].map(|to_ms| (lasts, to_ms)))
    {
        let (mut play, clusters) = lagging(&Film { lasts, ..LAGS }, &[VIDEO, SOUND]);
        play.seek(to_ms);
        play.until(|_| false);
        let (video, key) = (play.taken(VIDEO), to_ms / 1_000);
        assert_eq!(video[0], (key * 1_000, true), "to {to_ms}, a Duration {lasts}");
        assert_eq!((hole(&video, PICTURE_MS), video.last()), (None, Some(&(219_960, false))));
        sounds_from(&play.taken(SOUND), to_ms);
        assert_eq!(play.first_asked(), clusters[key as usize], "to {to_ms}, a Duration {lasts}");
    }
}

/// The bytes are at the front, so the one estimated for the target lies ahead of its keyframe.
#[test]
fn a_seek_whose_byte_is_estimated_ahead_of_the_last_key_read_starts_at_that_key() {
    let picture = |s| if s < 30 { 6 << 10 } else { 200 };
    let film = Film { secs: 60, key: &|s| s % 10 == 0, picture: &picture, ..FILM };
    let mut play = Play::of(&film.build(), &[VIDEO, SOUND]);
    play.until(|play| play.came(VIDEO, 26 * 25));
    play.seek(23_000);
    play.until(|_| false);
    let video = play.taken(VIDEO);
    assert_eq!((video[0], hole(&video, PICTURE_MS)), ((20_000, true), None));
    sounds_from(&play.taken(SOUND), 23_000);
}

#[test]
fn a_key_seek_starts_at_the_last_key_read_before_its_target_and_shows_the_first_from_it_on() {
    let (mut play, clusters) = lagging(&LAGS, &[VIDEO]);
    play.asked.lock().unwrap().clear();
    let plan = play.pipeline.control().seek(Timestamp(139_500 * MS), SeekMode::Key);
    assert!(matches!(plan, Ok(SeekPlan::Seek { .. })), "{plan:?}");
    play.seeks += 1;
    play.until(|play| play.came(VIDEO, 1));
    assert_eq!(play.taken(VIDEO), [(140_000, true)]);
    assert_eq!(play.first_asked(), clusters[139]);
}

/// The bytes are at the back, so the one estimated for the target lies behind the last keyframe,
/// and in the other film ahead of a Cluster with five.
#[test]
fn a_key_seek_with_no_key_from_its_target_on_shows_the_last_one_before_it() {
    let picture = |s| if s < 50 { 200 } else { 6 << 10 };
    let tail = Film { secs: 60, key: &|s| s % 10 == 0, picture: &picture, ..FILM };
    let five = Film { secs: 60, key: &|s| s == 58, apart: 200, ..FILM };
    for (film, to_ms, due) in [
        (&tail, 59_500, 50_000),
        (&tail, 65_000, 50_000),
        (&five, 59_500, 58_800),
        (&five, 65_000, 58_800),
    ] {
        let mut play = Play::of(&film.build(), &[VIDEO]);
        play.until(|play| play.came(VIDEO, 3));
        let plan = play.pipeline.control().seek(Timestamp(to_ms * MS), SeekMode::Key);
        assert!(matches!(plan, Ok(SeekPlan::Seek { .. })), "{plan:?}");
        play.seeks += 1;
        play.until(|play| play.came(VIDEO, 1));
        assert_eq!(play.taken(VIDEO), [(due, true)], "to {to_ms}");
    }
}

#[test]
fn a_seek_past_the_keys_published_goes_back_for_the_caption_up_at_its_target() {
    let captions = [(98_000, 60_000), (125_000, 20_000)];
    let film = Film { captions: &captions, ..LAGS };
    let (mut play, clusters) = lagging(&film, &[VIDEO, SOUND, TEXT]);
    play.seek(139_500);
    play.until(|_| false);
    assert_eq!((play.taken(TEXT), play.taken(VIDEO)[0]), (vec![(125_000, true)], (139_000, true)));
    assert_eq!(play.first_asked(), clusters[119], "20 s back");
}

/// A caption track asks for more than the keyframe, alone and right behind a seek.
#[test]
fn a_caption_joined_starts_where_it_was_planned_and_not_at_the_last_key_read() {
    let film = Film { captions: &[(98_000, 60_000)], ..LAGS };
    for seeks in [false, true] {
        let (mut play, clusters) = lagging(&film, &[VIDEO]);
        if seeks {
            play.seek(139_500);
        }
        play.join(TEXT, 139_500, (clusters[96], 96));
        play.until(|_| false);
        assert_eq!(play.taken(TEXT), [(98_000, true)], "behind a seek {seeks}");
        let video = play.taken(VIDEO);
        assert_eq!((hole(&video, PICTURE_MS), video.last()), (None, Some(&(219_960, false))));
    }
}

/// A minute was jumped over, a seek into them knows no key nearer than the last before.
#[test]
fn a_seek_into_a_stretch_not_read_starts_at_no_key_behind_it() {
    let film = Film { secs: 250, ..LAGS };
    for (to_ms, starts) in [(130_500, 0..=130_000), (209_500, 209_000..=209_000)] {
        let file = film.build();
        let mut play = Play::of(&file, &[VIDEO, SOUND]);
        play.until(|play| play.came(VIDEO, 40 * 25));
        let (byte, at) = (clusters(&file)[150], Timestamp(150 * S));
        play.pipeline.control().seek_bytes(at, &[(ALL, byte, Timestamp::NONE)]).unwrap();
        play.seeks += 1;
        play.until(|play| play.came(VIDEO, 65 * 25));
        assert_eq!(play.taken(VIDEO)[0], (150_000, true));
        assert_eq!(play.pipeline.index(play.demux).unwrap().unread, [150 * S]);
        play.seek(to_ms);
        play.until(|_| false);
        let first = play.taken(VIDEO)[0];
        assert!(first.1 && starts.contains(&first.0), "{first:?} for {to_ms}");
        assert_eq!(hole(&play.taken(VIDEO), PICTURE_MS), None);
        sounds_from(&play.taken(SOUND), to_ms);
    }
}

#[test]
fn a_seek_in_a_film_of_unknown_length_sends_the_caption_up_at_its_target() {
    let captions = [(1_000, 13_000)];
    let film = Film { lasts: false, secs: 60, key: &|s| s % 2 == 0, captions: &captions, ..FILM };
    let mut play = Play::of(&film.build(), &[VIDEO, SOUND, TEXT]);
    play.until(|play| play.came(VIDEO, 20 * 25));
    play.seek(12_300);
    play.until(|_| false);
    assert_eq!(play.taken(TEXT), [(1_000, true)]);
    let first = play.taken(VIDEO)[0];
    assert!(first.1 && first.0 <= 12_300, "{first:?}");
}

#[test]
fn a_seek_sends_the_caption_up_at_its_target_and_starts_the_video_no_earlier() {
    let captions = [(1_000, 13_000), (32_000, 13_000)];
    for apart in [2, 10] {
        let film = Film { secs: 60, key: &|s| s % apart == 0, captions: &captions, ..FILM };
        let file = film.build();
        for (to_ms, up) in [(7_300, 1_000), (13_000, 1_000), (44_000, 32_000)] {
            let seek = |played: usize, streams: &[u32]| {
                let mut play = Play::of(&file, streams);
                play.until(|play| play.came(VIDEO, played));
                play.seek(to_ms);
                play.until(|_| false);
                play
            };
            for played in [0, 50 * 25] {
                let (with, without) =
                    (seek(played, &[VIDEO, SOUND, TEXT]), seek(played, &[VIDEO, SOUND]));
                let how = format!("{to_ms} behind {played} pictures, a key each {apart} s");
                assert_eq!(with.taken(TEXT).first().map(|text| text.0), Some(up), "{how}");
                let key = with.taken(VIDEO)[0];
                assert!(key.1 && key.0 <= to_ms && key.0 + 12_000 > to_ms, "{key:?} {how}");
                assert_eq!(with.taken(VIDEO), without.taken(VIDEO), "{how}");
                sounds_from(&with.taken(SOUND), to_ms);
            }
        }
    }
}

#[test]
fn a_seek_goes_back_for_a_caption_at_most_eight_mebibytes_beside_video_and_not_without_one() {
    let film = Film {
        secs: 60,
        key: &|s| s % 2 == 0,
        picture: &|_| 40 << 10,
        captions: &[(21_000, 30_000), (39_000, 10_000)],
        ..FILM
    };
    let file = film.build();
    let key = clusters(&file)[40];
    let first = |streams: &[u32]| {
        let mut play = Play::of(&file, streams);
        play.until(|play| play.came(VIDEO, 50 * 25));
        play.seek(40_500);
        play.until(|_| false);
        let first = play.asked.lock().unwrap().iter().map(|ask| ask.0).min().unwrap();
        (first, play.taken(TEXT))
    };
    let (with, texts) = first(&[VIDEO, SOUND, TEXT]);
    assert!((key - (8 << 20)..key - (7 << 20)).contains(&with), "{} back", key - with);
    assert_eq!(texts, [(39_000, true)], "the one nearer");
    assert_eq!(first(&[VIDEO, SOUND]).0, key);
    let mut play = Play::of(&file, &[SOUND, TEXT]);
    play.seek(40_500);
    play.until(|_| false);
    assert_eq!(play.taken(TEXT), [(21_000, true), (39_000, true)], "no picture, no bound");
}

/// A film of a minute with a key each 10 s and where its Cues lie.
fn cued() -> (Vec<u8>, u64) {
    cued_that(true)
}

/// Its head says how long it is when it `lasts`.
fn cued_that(lasts: bool) -> (Vec<u8>, u64) {
    let mut writer = MatroskaWriter::new(vec![TrackConfig::vp8(1, 320, 240)]);
    writer.enable_cues();
    if lasts {
        writer.set_duration_ns(60 * S);
    }
    let mut out = Vec::new();
    writer.write_header(&mut out).unwrap();
    for ms in (0..60_000).step_by(PICTURE_MS as usize) {
        let key = ms % 10_000 == 0;
        let mut picture = [0x10; 2 << 10];
        picture[0] |= u8::from(!key);
        writer.write_frame(&mut out, 1, ms * MS, &picture, key).unwrap();
    }
    writer.finalize(&mut out);
    let file = sized(&out);
    let head = parse_seek_head(&file).expect("a Segment");
    (file, head.segment_data_start + head.cues_pos.expect("Cues"))
}

/// Its Cues say where the keyframe is once they are in, a key each 10 s is read past till then.
#[test]
fn a_seek_in_a_file_whose_cues_are_not_in_yet_goes_back_by_no_guess() {
    let (file, cues) = cued();
    let mut play = Play::withholding(Some(cues), &file, &[VIDEO]);
    play.until(|play| play.came(VIDEO, 1));
    let (target, estimate) = (Timestamp(37_300 * MS), file.len() as u64 * 373 / 600);
    play.pipeline.control().seek_bytes(target, &[(ALL, estimate, target)]).unwrap();
    play.until(|_| false);
    assert_eq!(play.taken(VIDEO)[0], (40_000, true));
}

#[test]
fn a_seek_asked_before_the_cues_are_in_waits_for_them_whatever_keys_were_read() {
    let (file, cues) = cued();
    let mut play = Play::withholding(Some(cues), &file, &[VIDEO]);
    play.until(|play| play.came(VIDEO, 25 * 25));
    let control = play.pipeline.control();
    assert_eq!(control.seek_when_ready(Timestamp(47 * S), SeekMode::Accurate), None);
}

/// They may start a track ahead of a keyframe, here they leave the one at 20 s out.
#[test]
fn a_seek_by_cues_that_came_in_late_starts_where_they_say_and_not_at_a_key_read() {
    let (mut file, cues) = cued();
    let point = |(_, window): &(usize, &[u8])| window[0] == 0xBB && window[9] == 0xB3;
    let mut points = file.windows(10).enumerate().skip(cues as usize + 4).filter(point);
    let (left_out, _) = points.nth(2).expect("a CuePoint each key");
    file[left_out] = 0xEC;
    let mut play = Play::withholding(Some(cues), &file, &[VIDEO]);
    play.until(|play| play.came(VIDEO, 25 * 25));
    play.lets_go.store(true, Ordering::Relaxed);
    let (byte, at) = (clusters(&file)[1], Timestamp(10 * S));
    play.pipeline.control().seek_bytes(at, &[(ALL, byte, at)]).unwrap();
    play.seeks += 1;
    play.until(|play| play.pipeline.index(play.demux).unwrap().complete);
    play.seek(25_000);
    play.until(|_| false);
    assert_eq!(play.taken(VIDEO)[0], (10_000, true));
}

#[test]
fn a_seek_whose_first_try_lands_right_reads_on_to_the_end() {
    let key = |s: u64| s == 99 || (s < 90 && s % 2 == 0);
    let film = Film { secs: 100, key: &key, picture: &|_| 200, ..FILM };
    // cut short, so its last read ends the walk with the key at 99 s not looked at yet
    let mut file = film.build();
    file.truncate(file.len() - 3);
    for (to_ms, starts) in [(7_300, 4_000), (50_500, 46_000), (99_900, 99_000)] {
        let (play, video, _) = sought(&file, to_ms);
        assert_eq!((video[0], play.restarts()), ((starts, true), 0));
        let at_key = |ask: &&(u64, u32)| ask.0 == clusters(&file)[99];
        assert_eq!(play.asked.lock().unwrap().iter().filter(at_key).count(), 0, "{to_ms}");
    }
}

#[test]
fn a_seek_before_the_first_key_starts_at_it() {
    let film = Film { secs: 60, key: &|s| s == 20, ..FILM };
    let (play, video, sound) = sought(&film.build(), 15_300);
    assert_eq!(video[0], (20_000, true));
    sounds_from(&sound, 15_300);
    assert_eq!(play.restarts(), 2, "to a place further back and to the first Cluster");
}

#[test]
fn a_seek_before_a_first_picture_that_was_read_goes_once_to_the_start_for_the_sound() {
    let film = Film { secs: 120, picture: &|s| if s < 20 { 0 } else { 2 << 10 }, ..FILM };
    let file = film.build();
    for to_ms in [0, 15_300] {
        let mut play = Play::of(&file, &[VIDEO, SOUND]);
        play.until(|play| play.came(VIDEO, 70 * 25));
        play.seek(110_000);
        play.until(|play| play.came(VIDEO, 1));
        play.seek(to_ms);
        play.until(|_| false);
        let (video, sound) = (play.taken(VIDEO), play.taken(SOUND));
        assert_eq!((video[0], hole(&video, PICTURE_MS)), ((20_000, true), None));
        sounds_from(&sound, to_ms);
        assert_eq!(play.asked.lock().unwrap()[0].0, clusters(&file)[0]);
        assert_eq!(play.restarts(), 0, "{to_ms}");
    }
}

#[test]
fn a_seek_before_the_first_key_of_a_film_that_begins_late_starts_at_it() {
    let film = Film { begins: 100, secs: 160, key: &|s| s == 120, ..FILM };
    let (play, video, sound) = sought(&film.build(), 115_300);
    assert_eq!(video[0], (120_000, true));
    sounds_from(&sound, 115_300);
    assert!(play.restarts() <= 3, "{} restarts", play.restarts());
}

#[test]
fn a_seek_in_a_film_that_begins_late_starts_at_the_key_before_it_in_few_tries() {
    let film = Film { begins: 36_000, secs: 36_300, key: &|s| s % 10 == 0, ..FILM };
    let file = film.build();
    // back to the first Cluster, on from there and back once more for the key
    for (to_ms, key, back) in
        [(36_217_300, 36_210_000, 2), (36_012_300, 36_010_000, 1), (36_299_900, 36_290_000, 2)]
    {
        let (play, video, sound) = sought(&file, to_ms);
        assert_eq!((video[0], play.restarts()), ((key, true), back), "{to_ms}");
        assert_eq!(hole(&video, PICTURE_MS), None);
        sounds_from(&sound, to_ms);
    }
}

#[test]
fn a_seek_past_the_bytes_of_a_file_cut_short_ends() {
    let file = Film { secs: 100, ..FILM }.build();
    let (play, video, _) = sought(&file[..file.len() / 2], 80_000);
    assert_eq!((video.len(), play.restarts()), (0, 0));
    assert!(play.seen[VIDEO as usize].lock().unwrap().ended);
}

#[test]
fn a_seek_to_before_a_film_begins_reads_it_once_from_its_first_cluster() {
    let film = Film { begins: 100, secs: 160, key: &|s| s % 10 == 0, ..FILM };
    let file = film.build();
    let (play, video, _) = sought(&file, 50_000);
    assert_eq!(video[0], (100_000, true));
    let first = clusters(&file)[0];
    let reads = play.asked.lock().unwrap().iter().filter(|ask| ask.0 == first).count();
    assert_eq!((reads, play.restarts()), (1, 1));
}

#[test]
fn a_seek_ends_whatever_the_times_of_the_clusters() {
    let same = |_| 150;
    let again = |s| 100 + s % 50;
    let back = |s| 400 - s;
    let jumps = |s| if s < 100 { s } else { s + 300 };
    let states: [&dyn Fn(u64) -> u64; 4] = [&same, &again, &back, &jumps];
    for (n, states) in states.into_iter().enumerate() {
        for every in [1_000, 10] {
            let film = Film { secs: 200, states, key: &|s| s % every == every - 1, ..FILM };
            let file = film.build();
            for to_ms in [45_000, 110_000, 149_000, 190_000] {
                let (play, video, _) = sought(&file, to_ms);
                assert_eq!(video.first().map(|picture| picture.1), (every == 10).then_some(true));
                assert!(play.restarts() <= 13, "{} for times {n} to {to_ms}", play.restarts());
            }
        }
    }
}

#[test]
fn a_seek_that_lands_far_past_its_target_comes_nearer_each_try() {
    let picture = |s| if s < 200 { 200 } else { 6 << 10 };
    let film = Film { secs: 400, key: &|s| s % 4 == 0, picture: &picture, ..FILM };
    let (_, video, sound) = sought(&film.build(), 190_000);
    assert_eq!(video[0], (188_000, true), "no further back than it has to");
    sounds_from(&sound, 190_000);
}

#[test]
fn a_seek_that_lands_far_before_its_target_goes_back_from_there() {
    let picture = |s| if s < 60 { 4 << 10 } else { 2 << 10 };
    let key = |s| s == 60 || s == 110;
    let film = Film { secs: 120, key: &key, picture: &picture, ..FILM };
    let (_, video, sound) = sought(&film.build(), 90_100);
    assert_eq!(video[0], (60_000, true));
    sounds_from(&sound, 90_100);
    // one landing more than 40 s before has read them all, the walk goes on
    let picture = |s| if s < 60 { 6 << 10 } else { 200 };
    let film = Film { secs: 120, key: &|s| s == 110, picture: &picture, ..FILM };
    let (play, video, sound) = sought(&film.build(), 90_100);
    assert_eq!((video[0], play.restarts()), ((110_000, true), 0));
    sounds_from(&sound, 90_100);
}

/// The Cluster landed on holds sound alone, it would go out ahead of the first picture.
#[test]
fn a_seek_that_lands_past_its_target_puts_out_no_sound_from_there() {
    let picture = |s| match s {
        0..=19 => 200,
        20..=35 => 0,
        _ => 6 << 10,
    };
    let film = Film { secs: 120, key: &|s| s % 4 == 0, picture: &picture, ..FILM };
    let (_, video, sound) = sought(&film.build(), 10_100);
    assert!(video[0].0 <= 10_100 && video[0].1, "{:?}", video[0]);
    sounds_from(&sound, 10_100);
}

#[test]
fn a_frame_without_a_stamp_says_nothing_of_where_the_walk_is() {
    let film = Film { laced: true, secs: 60, key: &|s| s % 10 == 0, ..FILM };
    let (_, video, _) = sought(&film.build(), 17_300);
    assert_eq!(video[0], (10_000, true));
}

#[test]
fn a_key_far_before_its_target_is_not_left_out_for_a_caption() {
    let film = Film { secs: 60, key: &|s| s % 30 == 0, captions: &[(56_000, 5_000)], ..FILM };
    let mut play = Play::of(&film.build(), &[VIDEO, SOUND, TEXT]);
    play.until(|play| play.came(VIDEO, 59 * 25));
    play.seek(58_000);
    play.until(|_| false);
    assert_eq!((play.taken(VIDEO)[0], play.taken(TEXT)), ((30_000, true), vec![(56_000, true)]));
}

#[test]
fn a_still_goes_back_for_no_caption_and_no_further_for_a_key() {
    let film = Film { secs: 60, key: &|s| s % 10 == 0, captions: &[(20_000, 30_000)], ..FILM };
    let file = film.build();
    let mut play = Play::of(&file, &[VIDEO, SOUND, TEXT]);
    let plan = play.pipeline.control().seek(Timestamp(37_300 * MS), SeekMode::Key);
    assert!(matches!(plan, Ok(SeekPlan::Seek { .. })), "{plan:?}");
    play.until(|play| play.came(VIDEO, 1) || !play.taken(VIDEO).is_empty());
    assert_eq!(play.taken(VIDEO), [(40_000, true)]);
    let lowest = play.asked.lock().unwrap().iter().map(|ask| ask.0).filter(|at| *at > 0).min();
    assert!(lowest > Some(clusters(&file)[30]), "{lowest:?} asked");
}

#[test]
fn a_sound_joined_beside_captions_leaves_no_hole_in_pictures_read_from_far_before() {
    let film = Film { secs: 60, key: &|s| s % 30 == 0, ..FILM };
    let file = film.build();
    let mut play = Play::of(&file, &[VIDEO, TEXT]);
    play.seek(58_000);
    play.until(|play| play.came(VIDEO, 5));
    play.join(SOUND, 58_000, (file.len() as u64 * 58 / 60, 58));
    play.until(|_| false);
    let video = play.taken(VIDEO);
    assert_eq!((video[0], hole(&video, PICTURE_MS)), ((30_000, true), None));
}

/// Its head says no duration, so no seek is planned before a keyframe is read.
const RECORDED: Film = Film { lasts: false, secs: 30, ..FILM };

/// Runs until a seek to 5 s is taken or refused.
fn answered(play: &mut Play) -> SeekPlan {
    let control = play.pipeline.control();
    loop {
        if let Some(plan) = control.seek_when_ready(Timestamp(5 * S), SeekMode::Accurate) {
            return plan.unwrap();
        }
        assert!(play.pass(), "never ready");
    }
}

#[test]
fn a_seek_before_the_first_key_of_a_film_of_unknown_length_is_read_waits_for_it() {
    let file = Film { key: &|s| s % 10 == 0, ..RECORDED }.build();
    for held in [false, true] {
        let set = |demux: MkvDemux| if held { demux.with_held_start() } else { demux };
        let mut play = Play::with(Serving::Ranges, None, &file, &[VIDEO, SOUND], set);
        play.seek(17_300);
        play.until(|_| false);
        let video = play.taken(VIDEO);
        assert_eq!((video[0], hole(&video, PICTURE_MS)), ((10_000, true), None), "held {held}");
        assert_eq!(video.last(), Some(&(29_960, false)));
        sounds_from(&play.taken(SOUND), 17_300);
    }
}

#[test]
fn a_seek_waits_for_a_first_key_read_late() {
    let file = Film { key: &|s| s == 1, picture: &|_| 100, ..RECORDED }.build();
    let mut play = Play::of(&file, &[VIDEO, SOUND]);
    play.seek(5_000);
    play.until(|_| false);
    assert_eq!(play.taken(VIDEO)[0], (1_000, true));
    sounds_from(&play.taken(SOUND), 5_000);
}

#[test]
fn a_seek_in_a_film_of_unknown_length_that_has_no_key_is_refused_and_plays_on() {
    let none = Film { key: &|_| false, ..RECORDED }.build();
    let bare = Film { picture: &|_| 0, ..RECORDED }.build();
    let head = none[..clusters(&none)[0] as usize].to_vec();
    let cut = [&head[..], &[0x1F, 0x43, 0xB6, 0x75, 0x01]].concat();
    let noise = [&cut[..], &[0x55; 40_000]].concat();
    for file in [none, bare, cut, noise] {
        for streams in [&[VIDEO, SOUND][..], &[VIDEO], &[TEXT], &[]] {
            let mut play = Play::of(&file, streams);
            assert_eq!(answered(&mut play), SeekPlan::Unseekable, "{streams:?}");
            play.until(|_| false);
        }
    }
}

#[test]
fn a_seek_is_refused_once_nothing_more_is_read_ahead_of_the_first_key() {
    let file = Film { key: &|s| s == 25, ..RECORDED }.build();
    let mut play = Play::of(&file, &[VIDEO, SOUND]);
    play.stuck.store(true, Ordering::Relaxed);
    assert_eq!(answered(&mut play), SeekPlan::Unseekable);
}

#[test]
fn a_sound_alone_of_unknown_length_is_sought_before_it_is_read() {
    let mut play = Play::of(&RECORDED.build(), &[SOUND]);
    play.seek(17_300);
    play.until(|_| false);
    sounds_from(&play.taken(SOUND), 17_300);
}

#[test]
fn of_the_seeks_before_the_first_key_the_last_is_taken() {
    let file = RECORDED.build();
    let mut play = Play::of(&file, &[VIDEO, SOUND]);
    let control = play.pipeline.control();
    for ms in [20_000, 9_300] {
        assert_eq!(control.seek(Timestamp(ms * MS), SeekMode::Accurate), Ok(SeekPlan::Deferred));
    }
    play.until(|_| false);
    assert_eq!((play.seen[0].lock().unwrap().flushes, control.pending()), (1, None));
    sounds_from(&play.taken(SOUND), 9_300);
}

#[test]
fn a_seek_by_bytes_ahead_of_the_first_key_leaves_none_waiting() {
    let file = RECORDED.build();
    let mut play = Play::of(&file, &[VIDEO, SOUND]);
    let control = play.pipeline.control();
    assert_eq!(control.seek(Timestamp(9 * S), SeekMode::Accurate), Ok(SeekPlan::Deferred));
    let (byte, at) = (clusters(&file)[4], Timestamp(4 * S));
    control.seek_bytes(at, &[(ALL, byte, at)]).unwrap();
    play.until(|_| false);
    assert_eq!(control.pending(), None);
}

#[test]
fn no_seek_waits_for_a_key_behind_a_source_that_has_nothing_more_or_pushes() {
    let file = RECORDED.build();
    for serves in [Serving::Empty, Serving::Nothing, Serving::Pushed] {
        let mut play = Play::with(serves, None, &file, &[VIDEO, SOUND], |demux| demux);
        let control = play.pipeline.control();
        let plan = control.seek(Timestamp(5 * S), SeekMode::Accurate);
        assert_eq!(plan, Ok(SeekPlan::Deferred), "{serves:?}");
        play.until(|_| false);
        assert_eq!(control.pending(), None, "{serves:?}");
    }
}

#[test]
fn a_seek_waits_for_a_first_key_where_the_cues_named_were_cut_off() {
    let (file, cues) = cued_that(false);
    let cut = &file[..cues as usize];
    for held in [true, false] {
        let set = |demux| if held { MkvDemux::with_held_start(demux) } else { demux };
        let mut play = Play::with(Serving::Ranges, None, cut, &[VIDEO], set);
        play.seek(35_000);
        play.until(|_| false);
        let video = play.taken(VIDEO);
        assert_eq!((video[0], hole(&video, PICTURE_MS)), ((30_000, true), None), "held {held}");
    }
}

#[test]
fn a_held_start_with_cues_in_a_film_of_unknown_length_reads_nothing_but_them() {
    let (file, cues) = cued_that(false);
    let set = MkvDemux::with_held_start;
    let mut play = Play::with(Serving::Ranges, None, &file, &[VIDEO], set);
    play.until(|_| false);
    let asked = play.asked.lock().unwrap().clone();
    assert!(!asked.is_empty() && asked.iter().all(|ask| ask.0 >= cues), "{asked:?}");
}

/// 400 s with a keyframe each 10 s, of small pictures.
const LONG: Film =
    Film { lasts: false, secs: 400, key: &|s| s % 10 == 0, picture: &|_| 100, ..FILM };

/// `play` sought to `to_ms` runs to its end and puts out nothing ahead of the keyframe at `key_ms`.
fn starts_at(play: &mut Play, to_ms: u64, key_ms: u64, what: &str) {
    play.until(|_| false);
    let (video, sound) = (play.taken(VIDEO), play.taken(SOUND));
    assert_eq!(video[0], (key_ms, true), "{what}, {to_ms}");
    assert_eq!((hole(&video, PICTURE_MS), video.last()), (None, Some(&(399_960, false))));
    sounds_from(&sound, to_ms);
}

#[test]
fn a_seek_past_the_keys_known_sends_nothing_ahead_of_the_last_key_before_its_target() {
    for (what, film) in [("sized", LONG), ("open", Film { open: true, ..LONG })] {
        let file = film.build();
        for (to_ms, key_ms) in [(397_000, 390_000), (390_016, 390_000), (389_990, 380_000)] {
            for played in [0, 60 * 25] {
                let mut play = Play::of(&file, &[VIDEO, SOUND]);
                play.until(|play| play.came(VIDEO, played));
                play.seek(to_ms);
                starts_at(&mut play, to_ms, key_ms, what);
            }
        }
    }
}

#[test]
fn a_seek_past_the_keys_known_reads_the_film_once_and_its_last_group_again() {
    let file = Film { picture: &|_| 2 << 10, ..LONG }.build();
    let mut play = Play::of(&file, &[VIDEO, SOUND]);
    play.seek(397_000);
    play.until(|play| play.came(VIDEO, 1));
    let read: u64 = play.asked.lock().unwrap().iter().map(|ask| u64::from(ask.1)).sum();
    let group = file.len() as u64 - clusters(&file)[390];
    assert!(read < file.len() as u64 + group + 4 * POOL_BYTES, "{read} of {}", file.len());
}

#[test]
fn a_keyframe_seek_past_the_keys_known_starts_at_the_last_and_a_still_shows_the_next() {
    let file = LONG.build();
    for (mode, to_ms, first) in [
        (SeekMode::Keyframe, 377_000, 370_000),
        (SeekMode::Preview, 377_000, 370_000),
        (SeekMode::Key, 377_000, 380_000),
        (SeekMode::Key, 397_000, 390_000),
    ] {
        let mut play = Play::of(&file, &[VIDEO, SOUND]);
        let control = play.pipeline.control();
        assert_eq!(control.seek(Timestamp(to_ms * MS), mode), Ok(SeekPlan::Deferred));
        play.until(|_| false);
        let video = play.taken(VIDEO);
        assert_eq!(video[0], (first, true), "{mode:?}");
        assert_eq!(video.len() == 1, mode == SeekMode::Key, "{mode:?}");
        if first == 380_000 {
            let asked = play.asked.lock().unwrap();
            let back = asked.windows(2).filter(|pair| pair[1].0 < pair[0].0).count();
            assert_eq!(back, 1, "a still reads on behind the flush to its keyframe");
        }
    }
}

#[test]
fn a_seek_past_the_end_of_a_film_of_unknown_length_starts_at_its_last_key() {
    let file = LONG.build();
    let cut = file[..clusters(&file)[355] as usize + 1_000].to_vec();
    for (file, key_ms) in [(file, 390_000), (cut, 350_000)] {
        let mut play = Play::of(&file, &[VIDEO, SOUND]);
        play.seek(500_000);
        play.until(|_| false);
        let video = play.taken(VIDEO);
        assert_eq!((video[0], hole(&video, PICTURE_MS)), ((key_ms, true), None));
        assert!(play.seen.iter().take(2).all(|seen| seen.lock().unwrap().ended));
    }
}

#[test]
fn a_seek_past_the_only_key_starts_at_it() {
    let mut play = Play::of(&Film { key: &|s| s == 0, ..LONG }.build(), &[VIDEO, SOUND]);
    play.seek(397_000);
    starts_at(&mut play, 397_000, 0, "one key");
}

#[test]
fn a_seek_past_the_keys_known_goes_back_for_the_caption_up_at_its_target() {
    let captions = [(100_000, 1_000), (385_000, 14_000)];
    let file = Film { captions: &captions, ..LONG }.build();
    let mut play = Play::of(&file, &[VIDEO, SOUND, TEXT]);
    play.seek(397_000);
    starts_at(&mut play, 397_000, 390_000, "captions");
    assert_eq!(play.taken(TEXT).iter().map(|caption| caption.0).collect::<Vec<_>>(), [385_000]);
    let asked = play.asked.lock().unwrap();
    let back = asked.windows(2).rfind(|pair| pair[1].0 < pair[0].0).unwrap()[1].0;
    assert!(back >= clusters(&file)[330], "{back}, further back than a caption is looked for");
}

#[test]
fn a_seek_past_the_keys_known_and_a_damaged_stretch_starts_at_the_last_key_before_its_target() {
    let mut file = LONG.build();
    let at = clusters(&file);
    file[at[200] as usize..at[212] as usize].fill(0x55);
    let mut play = Play::of(&file, &[VIDEO, SOUND]);
    play.seek(397_000);
    starts_at(&mut play, 397_000, 390_000, "damaged");
}

/// Runs a seek to 397 s until its walk has read up to `byte`, with nothing put out.
fn walking(play: &mut Play, byte: u64) {
    play.seek(397_000);
    let counted = |play: &Play| play.pipeline.tap_handle().snapshot(play.demux).unwrap();
    let before = counted(play);
    play.until(|play| play.asked.lock().unwrap().iter().any(|ask| ask.0 > byte));
    let read = counted(play).buffers_in - before.buffers_in;
    assert!(read > 20, "{read} reads counted, the only sign of a walk that goes on");
    let out = [VIDEO, SOUND].map(|stream| play.came(stream, 1));
    assert_eq!(out, [false, false], "put out during the walk");
}

#[test]
fn a_newer_seek_ends_the_walk_of_the_last() {
    let file = LONG.build();
    for (to_ms, key_ms) in [(5_000, 0), (123_000, 120_000), (395_000, 390_000)] {
        let mut play = Play::of(&file, &[VIDEO, SOUND]);
        walking(&mut play, clusters(&file)[200]);
        play.seek(to_ms);
        starts_at(&mut play, to_ms, key_ms, "newer");
    }
    let mut play = Play::of(&file, &[VIDEO, SOUND]);
    let within = clusters(&file)[50];
    play.seek(123_000);
    play.until(|play| play.asked.lock().unwrap().iter().any(|ask| ask.0 > within));
    play.seek(397_000);
    starts_at(&mut play, 397_000, 390_000, "further on");
}

#[test]
fn a_stop_ends_the_walk_of_a_seek() {
    let file = LONG.build();
    let mut play = Play::of(&file, &[VIDEO, SOUND]);
    walking(&mut play, clusters(&file)[200]);
    play.pipeline.control().stop();
    play.until(|_| false);
    assert!(!play.came(VIDEO, 1));
}

#[test]
fn a_track_that_joins_during_the_walk_of_a_seek_starts_with_the_others() {
    let file = LONG.build();
    for walked in [true, false] {
        let mut play = Play::of(&file, &[VIDEO]);
        if walked {
            walking(&mut play, clusters(&file)[200]);
        } else {
            play.seek(397_000);
        }
        play.join(SOUND, 397_000, (clusters(&file)[0], 0));
        play.until(|_| false);
        let (video, sound) = (play.taken(VIDEO), play.taken(SOUND));
        assert_eq!((video[0], hole(&video, PICTURE_MS)), ((390_000, true), None), "{walked}");
        assert!((389_900..=397_000).contains(&sound[0].0), "{:?}, {walked}", sound[0]);
        assert_eq!(hole(&sound, SOUND_MS), None);
    }
}

#[test]
fn the_video_leaving_during_the_walk_of_a_seek_leaves_the_sound_at_its_target() {
    let file = LONG.build();
    let mut play = Play::of(&file, &[VIDEO, SOUND]);
    walking(&mut play, clusters(&file)[200]);
    play.pipeline.remove(play.sinks[0], Leave::Cut).unwrap();
    play.until(|_| false);
    sounds_from(&play.taken(SOUND), 397_000);
}

#[test]
fn a_seek_past_the_keys_known_of_a_film_with_a_duration_or_no_video_reads_no_more_than_before() {
    let file = LONG.build();
    let mut play = Play::of(&file, &[SOUND]);
    play.seek(397_000);
    play.until(|_| false);
    sounds_from(&play.taken(SOUND), 397_000);
    assert_eq!(play.restarts(), 0, "sound alone");
    let file = Film { lasts: true, ..LONG }.build();
    let mut play = Play::of(&file, &[VIDEO, SOUND]);
    play.seek(397_000);
    play.until(|play| play.came(VIDEO, 1));
    let read: u64 = play.asked.lock().unwrap().iter().map(|ask| u64::from(ask.1)).sum();
    assert!(read < file.len() as u64 / 4, "{read} of {}", file.len());
}

#[test]
fn a_track_joined_past_the_target_of_a_seek_leaves_its_pictures_whole() {
    let file = LONG.build();
    let at = clusters(&file);
    let mut play = Play::of(&file, &[VIDEO]);
    play.seek(383_000);
    play.until(|play| play.asked.lock().unwrap().iter().any(|ask| ask.0 > at[200]));
    play.join(SOUND, 397_000, (at[0], 0));
    play.until(|_| false);
    assert_eq!(play.taken(VIDEO)[0], (380_000, true));
}

#[test]
fn the_walk_of_a_seek_ends_by_the_pictures_not_by_sound_ahead_or_a_block_without_a_stamp() {
    for (what, film) in
        [("ahead", Film { ahead: 15, ..LONG }), ("laced", Film { laced: true, ..LONG })]
    {
        let mut play = Play::of(&film.build(), &[VIDEO, SOUND]);
        play.seek(397_000);
        play.until(|_| false);
        assert_eq!(play.taken(VIDEO)[0], (390_000, true), "{what}");
    }
}

#[test]
fn the_walk_of_a_seek_through_large_pictures_ends_at_its_target() {
    let file = Film { secs: 40, picture: &|_| 40 << 10, ..LONG }.build();
    let mut play = Play::of(&file, &[VIDEO, SOUND]);
    play.seek(17_300);
    play.until(|play| play.came(VIDEO, 1));
    assert_eq!(play.taken(VIDEO)[0], (10_000, true));
    let last = play.asked.lock().unwrap().iter().map(|ask| ask.0).max().unwrap();
    assert!(last < clusters(&file)[20], "{last} read");
}

#[test]
fn a_seek_by_bytes_while_the_cues_are_read_puts_out_what_it_reads() {
    let (file, cues) = cued_that(false);
    let mut play = Play::withholding(Some(cues), &file, &[VIDEO]);
    play.until(|play| play.came(VIDEO, 25));
    let (byte, at) = (clusters(&file)[0], Timestamp(45 * S));
    play.pipeline.control().seek_bytes(at, &[(ALL, byte, at)]).unwrap();
    play.seeks += 1;
    play.until(|_| false);
    assert_eq!(play.taken(VIDEO)[0], (0, true));
}

/// A film with a Duration and no Cues, a Cluster of `span` s that each keyframe heads.
fn long_film(secs: u64, span: u64) -> Vec<u8> {
    let mut writer = MatroskaWriter::new(vec![
        TrackConfig::vp8(1, 320, 240),
        TrackConfig::audio(2, "A_AC3", Vec::new(), 48_000.0, 2, 0),
    ]);
    writer.set_duration_ns(secs * S);
    let mut out = Vec::new();
    writer.write_header(&mut out).unwrap();
    for from in (0..secs).step_by(span as usize) {
        let mut cluster = Vec::new();
        ebml::write_uint(&mut cluster, id::TIMESTAMP, from * 1_000);
        for at in (0..span * 1_000).step_by(PICTURE_MS as usize) {
            for (track, len, key) in [(1u8, 300, at == 0), (2, 100, true)] {
                let mut block =
                    vec![0x80 | track, (at >> 8) as u8, at as u8, if key { 0x80 } else { 0 }];
                block.push(0x10 | u8::from(!key));
                block.resize(4 + len, 0x10);
                ebml::write_binary(&mut cluster, id::SIMPLE_BLOCK, &block);
            }
        }
        ebml::write_binary(&mut out, id::CLUSTER, &cluster);
    }
    sized(&out)
}

#[test]
fn a_seek_into_the_last_cluster_of_a_long_film_starts_there() {
    let file = long_film(3_600, 10);
    let (_, video, _) = sought(&file, 3_598_000);
    assert_eq!(video[0], (3_590_000, true));
}

/// The same with a Cluster each second, the last one heavier.
#[test]
fn a_seek_into_a_heavy_last_cluster_of_a_film_of_twenty_minutes_starts_there() {
    let picture = |s| if s == 1_199 { 6 << 10 } else { 600 };
    let film = Film { secs: 1_200, key: &|s| s % 10 == 0, picture: &picture, ..FILM };
    let (_, video, _) = sought(&film.build(), 1_199_900);
    assert_eq!(video[0], (1_190_000, true));
}

/// The pictures ended long before the target, their pad ends 60 s behind it.
#[test]
fn a_seek_long_behind_the_last_picture_reads_the_sound_once() {
    let picture = |s| if s < 100 { 200 } else { 0 };
    let film = Film { secs: 400, key: &|s| s % 10 == 0, picture: &picture, ..FILM };
    let file = film.build();
    let from = clusters(&file)[200];
    let (play, _, _) = sought(&file, 200_000);
    let asked = play.asked.lock().unwrap();
    let read: u64 = asked.iter().filter(|ask| ask.0 >= from).map(|ask| u64::from(ask.1)).sum();
    let tail = file.len() as u64 - from;
    assert!(read < 2 * tail, "{read} read of a tail of {tail}");
}

/// The sound is read from the start of the file, ahead of the only key before the target.
#[test]
fn a_sound_joined_during_a_seek_beside_captions_leaves_the_video_its_key() {
    let file = Film { secs: 80, key: &|s| s % 25 == 0, ..FILM }.build();
    for streams in [&[VIDEO][..], &[VIDEO, TEXT]] {
        let mut play = Play::of(&file, streams);
        play.seek(12_700);
        play.until(|play| !play.asked.lock().unwrap().is_empty());
        assert!(!play.came(VIDEO, 1));
        play.join(SOUND, 12_700, (0, 0));
        play.until(|_| false);
        assert_eq!(play.taken(VIDEO)[0], (0, true), "{streams:?}");
    }
}

impl Play {
    /// `stream` joins to present from `at_ms`, read from where the published index says.
    fn join_told(&mut self, stream: u32, at_ms: u64) {
        let index = self.pipeline.index(self.demux).unwrap();
        let (byte, key) = index.restart_for(stream, Timestamp(at_ms * MS)).unwrap();
        Play::link(&mut self.pipeline, self.demux, stream, &self.seen, &self.stuck);
        let targets = [(self.src, byte, key), (self.demux, byte, key)];
        self.pipeline.commit_at(Timestamp(at_ms * MS), &targets).unwrap();
    }
}

/// The seek is planned by estimate, the index learns the key past its target, then the sound
/// joins where it says, before the demuxer took the seek.
#[test]
fn a_sound_joined_right_behind_a_seek_by_estimate_leaves_the_video_its_key() {
    let file = Film { secs: 80, key: &|s| s % 25 == 0, ..FILM }.build();
    let to = Timestamp(12_700 * MS);
    let mut play = Play::of(&file, &[VIDEO]);
    play.until(|play| play.came(VIDEO, 500));
    let plan = play.pipeline.control().plan_from(Timestamp::NONE, to, SeekMode::Accurate);
    let SeekPlan::Seek { to_byte, key, to_time } = plan else { panic!("{plan:?}") };
    assert_eq!(key, to, "an estimate");
    play.until(|play| play.pipeline.index(play.demux).unwrap().keyframe(to).is_some());
    let targets = [(play.src, to_byte, key), (play.demux, to_byte, key)];
    play.pipeline.control().seek_bytes(to_time, &targets).unwrap();
    play.join_told(SOUND, 12_700);
    play.until(|_| false);
    assert_eq!(play.taken(VIDEO)[0], (0, true));
}

#[test]
fn a_sound_switched_reads_nothing_back_for_captions_already_walked_past() {
    let film = Film { secs: 60, key: &|s| s % 2 == 0, picture: &|_| 16 << 10, ..FILM };
    let file = film.build();
    let at = clusters(&file);
    for streams in [&[VIDEO, SOUND][..], &[VIDEO, SOUND, TEXT]] {
        let mut play = Play::of(&file, streams);
        play.until(|play| play.came(VIDEO, 50 * 25));
        play.asked.lock().unwrap().clear();
        play.pipeline.remove(play.sinks[1], Leave::Cut).unwrap();
        play.join_told(SOUND, 49_000);
        play.until(|_| false);
        let back = at[48].saturating_sub(play.first_asked()) >> 10;
        assert!(back < 1 << 10, "{back} KiB read again beside {streams:?}");
    }
}

/// A still walks to its keyframe alone, the captions before it are not read.
#[test]
fn a_sound_joined_behind_a_still_brings_the_caption_up_at_its_target() {
    let film = Film { secs: 60, key: &|s| s % 10 == 0, captions: &[(30_000, 20_000)], ..FILM };
    let file = film.build();
    for at_ms in [40_000, 41_000] {
        let mut play = Play::of(&file, &[VIDEO, TEXT]);
        let to = Timestamp(at_ms * MS);
        play.pipeline.control().seek(to, SeekMode::Key).unwrap();
        play.until(|play| !play.taken(VIDEO).is_empty());
        play.until(|_| false);
        let still = play.taken(VIDEO);
        assert_eq!((still.len(), play.taken(TEXT).len()), (1, 0), "{still:?}");
        play.join_told(SOUND, at_ms);
        play.until(|_| false);
        assert!(play.taken(SOUND).len() > 100);
        assert_eq!(play.taken(TEXT), [(30_000, true)], "at {at_ms}");
    }
}

/// The walk jumps over a caption that was not read yet.
#[test]
fn a_track_joined_ahead_of_what_was_read_brings_the_caption_up_there() {
    let film = Film { secs: 60, key: &|s| s % 2 == 0, captions: &[(12_000, 15_000)], ..FILM };
    let file = film.build();
    let mut wrong = Vec::new();
    for joins in [VIDEO, SOUND] {
        let mut play = Play::of(&file, &[SOUND, TEXT]);
        play.until(|play| play.came(SOUND, 5 * 31));
        if joins == SOUND {
            play.pipeline.remove(play.sinks[0], Leave::Cut).unwrap();
            play.seen[SOUND as usize].lock().unwrap().frames.clear();
        }
        play.join_told(joins, 20_000);
        play.until(|_| false);
        assert!(play.taken(joins).len() > 100);
        let hole = hole(&play.taken(SOUND), SOUND_MS);
        if hole.is_some() || play.taken(TEXT) != [(12_000, true)] {
            wrong.push((joins, hole, play.taken(TEXT)));
        }
    }
    assert_eq!(wrong, []);
}

/// The sound lies 2 s ahead of the pictures and captions beside it.
#[test]
fn a_sound_switched_right_behind_a_seek_leaves_the_caption_up_at_its_target() {
    let captions = [(27_900, 5_000)];
    let picture = |_| 16 << 10;
    let key = |s| s % 2 == 0;
    let film =
        Film { secs: 50, key: &key, picture: &picture, captions: &captions, ahead: 2, ..FILM };
    let file = film.build();
    let mut play = Play::of(&file, &[VIDEO, SOUND, TEXT]);
    play.until(|play| play.came(VIDEO, 45 * 25));
    play.seek(28_000);
    play.until(|play| play.came(SOUND, 1));
    assert!(!play.came(VIDEO, 1) && !play.came(TEXT, 1));
    play.pipeline.remove(play.sinks[1], Leave::Cut).unwrap();
    play.join_told(SOUND, 28_000);
    play.until(|_| false);
    assert_eq!(play.taken(TEXT), [(27_900, true)]);
}

/// The keys known end at 40 s, the still at 120 s was not found yet.
#[test]
fn a_sound_joined_during_a_still_seek_past_the_keys_known_starts_the_video_near_its_target() {
    let film = Film { lasts: false, secs: 130, ..FILM };
    let file = film.build();
    let mut play = Play::of(&file, &[VIDEO, TEXT]);
    play.until(|play| play.came(VIDEO, 40 * 25));
    play.pipeline.control().seek(Timestamp(119_900 * MS), SeekMode::Key).unwrap();
    play.seeks += 1;
    play.asked.lock().unwrap().clear();
    let within = clusters(&file)[80];
    play.until(|play| play.asked.lock().unwrap().iter().any(|ask| ask.0 > within));
    assert!(!play.came(VIDEO, 1));
    play.join_told(SOUND, 120_300);
    play.until(|_| false);
    let video = play.taken(VIDEO);
    assert!((110_000..=120_300).contains(&video[0].0), "{:?}, {} pictures", video[0], video.len());
}

/// The head says a second in a hundred more than there is.
#[test]
fn a_seek_just_past_the_end_of_a_film_with_a_heavy_last_cluster_shows_its_last_key() {
    let picture = |s| if s == 1_199 { 6 << 10 } else { 300 };
    let film = Film { secs: 1_200, key: &|s| s % 5 == 0, picture: &picture, ..FILM };
    let mut file = film.build();
    let was = 1_200_000f64.to_be_bytes();
    let at = file.windows(8).position(|window| window == was).expect("a Duration");
    file[at..at + 8].copy_from_slice(&1_212_000f64.to_be_bytes());
    let mut wrong = Vec::new();
    for to_ms in [1_201_000, 1_204_000, 1_208_000, 1_210_000, 1_211_100] {
        let (_, video, _) = sought(&file, to_ms);
        wrong.extend(
            (video.first() != Some(&(1_195_000, true))).then(|| (to_ms, video.first().copied())),
        );
    }
    assert_eq!(wrong, []);
}

/// The caption track sends the walk back of the last key known, which holds the video to it.
#[test]
fn a_seek_past_the_keys_known_beside_captions_walks_to_its_target_once() {
    let film = Film { lasts: false, secs: 60, key: &|s| s % 10 == 0, ..FILM };
    let file = film.build();
    for streams in [&[VIDEO][..], &[VIDEO, TEXT]] {
        let mut play = Play::of(&file, streams);
        play.until(|play| play.came(VIDEO, 45 * 25));
        play.seek(47_500);
        for _ in 0..20_000 {
            if play.came(VIDEO, 1) || !play.pass() {
                break;
            }
        }
        let read: u64 = play.asked.lock().unwrap().iter().map(|ask| u64::from(ask.1)).sum();
        let times = read / file.len() as u64;
        assert_eq!(
            play.taken(VIDEO).first(),
            Some(&(40_000, true)),
            "{streams:?}, the film read {times} times"
        );
    }
}

/// The film's keys and captions as Cues without a CueDuration, each caption's block placed or not.
fn untimed_cues(file: &[u8], film: &Film<'_>, placed: bool) -> Cues {
    let clusters = clusters(file);
    let cue = |ms: u64, track: u64, relative: Option<u64>| {
        let byte = clusters[(ms / 1_000) as usize];
        Cue { time_ns: ms * MS, track, byte, duration_ns: None, relative }
    };
    let keys = (0..film.secs).filter(|&s| (film.key)(s)).map(|s| cue(s * 1_000, 1, None));
    let blocks = file.windows(7).enumerate().filter(|(_, window)| *window == b"caption");
    let captions = film.captions.iter().zip(blocks).map(|(&(ms, _), (text, _))| {
        let cluster = clusters[(ms / 1_000) as usize] as usize;
        let data = ebml::read_element_header(file, cluster).unwrap().data_start;
        // the BlockGroup's and the Block's heads and the block's own are 8 octets
        cue(ms, 3, placed.then_some((text - 8 - data) as u64))
    });
    Cues::of(&keys.chain(captions).collect::<Vec<_>>())
}

/// CueDuration is optional (RFC 9559 section 5.1.5.1.2.4) and text captions overlap, so a later
/// one is no end of one that lasts by its BlockDuration.
#[test]
fn a_text_caption_cued_without_a_duration_is_sent_at_a_seek_behind_the_next_one() {
    let captions = [(2_000, 16_000), (4_000, 2_000), (7_000, 500)];
    let film = Film { secs: 30, key: &|s| s % 2 == 0, captions: &captions, ..FILM };
    let file = film.build();
    for placed in [true, false] {
        let cues = untimed_cues(&file, &film, placed);
        for streams in [&[VIDEO, TEXT][..], &[SOUND, TEXT], &[TEXT]] {
            for to_ms in [3_500, 5_100, 10_300, 17_900] {
                let set = |demux: MkvDemux| demux.with_cues(cues.clone(), Some(0));
                let mut play = Play::with(Serving::Ranges, None, &file, streams, set);
                play.seek(to_ms);
                play.until(|_| false);
                let texts = play.taken(TEXT);
                let how = format!("{to_ms} ms, {streams:?}, placed {placed}, {texts:?}");
                assert_eq!(texts.iter().filter(|text| text.0 == 2_000).count(), 1, "{how}");
            }
        }
    }
}

/// A Cues without durations says nothing of a caption over before the target, its block does.
#[test]
fn a_caption_its_block_ends_before_the_target_is_not_sent_at_a_seek() {
    // 20 a second of 400 ms each, eight up at any time, but for one that says 0
    let lasts = |n: u64| if n == 250 { 0 } else { 400 };
    let captions: Vec<(u64, u64)> = (0..400).map(|n| (1_000 + n * 50, lasts(n))).collect();
    let film = Film { secs: 30, key: &|s| s % 2 == 0, captions: &captions, ..FILM };
    let file = film.build();
    let cues = untimed_cues(&file, &film, true);
    for streams in [&[VIDEO, TEXT][..], &[TEXT]] {
        let set = |demux: MkvDemux| demux.with_cues(cues.clone(), Some(0));
        let mut play = Play::with(Serving::Ranges, None, &file, streams, set);
        play.seek(16_000);
        play.until(|_| false);
        let texts: Vec<u64> = play.taken(TEXT).iter().map(|text| text.0).collect();
        let sent = |text: &&(u64, u64)| text.0 > 15_600 || text.1 == 0;
        let want: Vec<u64> = captions.iter().filter(sent).map(|text| text.0).collect();
        assert_eq!(texts, want, "{streams:?}");
    }
}

/// A PGS display set or DVB page may build on the sets back to the last one that is whole, and no
/// Cues says which is. So the last eight before the target are sent, over or not.
#[test]
fn a_seek_goes_back_for_the_sets_a_bitmap_caption_builds_on() {
    let captions: Vec<(u64, u64)> = (0..20).map(|n| (1_000 + n * 700, 300)).collect();
    for text in ["S_HDMV/PGS", "S_DVBSUB"] {
        let film = Film { secs: 30, key: &|s| s % 2 == 0, captions: &captions, text, ..FILM };
        let file = film.build();
        let cues = untimed_cues(&file, &film, true);
        for streams in [&[VIDEO, TEXT][..], &[SOUND, TEXT], &[TEXT]] {
            for to_ms in [3_000, 10_500, 10_800] {
                let set = |demux: MkvDemux| demux.with_cues(cues.clone(), Some(0));
                let mut play = Play::with(Serving::Ranges, None, &file, streams, set);
                play.seek(to_ms);
                play.until(|_| false);
                let sent: Vec<u64> = play.taken(TEXT).iter().map(|text| text.0).collect();
                let before = captions.iter().filter(|set| set.0 <= to_ms).count();
                let from = before.saturating_sub(8);
                let want: Vec<u64> = captions[from..].iter().map(|set| set.0).collect();
                assert_eq!(sent, want, "{text} at {to_ms} ms, {streams:?}");
            }
        }
    }
}

/// Typeset ASS builds a sign of any count of events up at once, more than the reads in flight and
/// than the pool has buffers. Past what a hostile Cues is held to the latest are read.
#[test]
fn every_caption_up_at_a_seek_is_sent_however_many_there_are() {
    for (count, sent) in [(70u64, 70), (150, 150), (4_200, 4_096)] {
        let captions: Vec<(u64, u64)> = (0..count).map(|n| (2_000 + n, 16_000)).collect();
        let film = Film { secs: 30, key: &|s| s % 2 == 0, captions: &captions, ..FILM };
        let file = film.build();
        let cues = untimed_cues(&file, &film, true);
        for streams in [&[VIDEO, TEXT][..], &[VIDEO, SOUND, TEXT]] {
            let set = |demux: MkvDemux| demux.with_cues(cues.clone(), Some(0));
            let mut play = Play::with(Serving::Ranges, None, &file, streams, set);
            play.seek(10_300);
            play.until(|_| false);
            let want: Vec<(u64, bool)> =
                captions[(count - sent) as usize..].iter().map(|text| (text.0, true)).collect();
            let texts = play.taken(TEXT);
            assert_eq!((texts.len(), play.taken(VIDEO)[0]), (want.len(), (10_000, true)));
            assert_eq!(texts, want, "{count} up, {streams:?}");
        }
    }
}

/// A sound alone is read from ahead of its target for the decoder to warm up, 5 ms of AC-3, by
/// the Clusters read whether they are in the index yet or an estimate names the target. One left
/// alone by its video too.
#[test]
fn a_seek_of_a_sound_alone_starts_ahead_of_its_target() {
    for (lasts, video) in [(true, false), (false, false), (true, true), (false, true)] {
        let file = Film { lasts, secs: 20, ..FILM }.build();
        let streams: &[u32] = if video { &[VIDEO, SOUND] } else { &[SOUND] };
        // the index grows by doubling, what was read since is not in it
        for (played, target) in (3..12).flat_map(|sec| [(sec, sec), (sec, sec - 1), (sec, 2)]) {
            let mut play = Play::of(&file, streams);
            let past =
                |ms| move |play: &Play| play.taken(SOUND).last().is_some_and(|last| last.0 >= ms);
            play.until(past(played * 1_000 - 500));
            if video {
                play.pipeline.remove(play.sinks[0], Leave::Cut).unwrap();
                play.pipeline.commit().unwrap();
            }
            play.until(past(played * 1_000 + 300));
            let target = target * 1_000 + 10;
            play.seek(target);
            play.until(|play| play.came(SOUND, 1));
            let first = play.taken(SOUND)[0].0;
            let how = format!("{target} ms at {played} s, lasts {lasts}, left by a video {video}");
            assert!(first <= target - 6 && first + SOUND_MS >= target - 6, "{how}, from {first}");
            // by the last key read, the one published may lie minutes before
            let back =
                clusters(&file)[(target / 1_000) as usize - 1].checked_sub(play.first_asked());
            assert!(back.is_none_or(|back| back == 0), "{how}, {back:?} octets more read");
        }
    }
}

/// The Clusters get heavier past 40 s, so an estimate of 20 s before the target lands behind it.
#[test]
fn a_seek_of_captions_alone_lands_ahead_of_one_long_up_where_the_rate_jumps() {
    let picture = |sec| if sec < 40 { 200 } else { 8 << 10 };
    let film = Film { secs: 60, picture: &picture, captions: &[(12_000, 19_500)], ..FILM };
    let file = film.build();
    for streams in [&[TEXT][..], &[SOUND, TEXT]] {
        let mut play = Play::of(&file, streams);
        play.seek(30_000);
        play.until(|_| false);
        assert_eq!(play.taken(TEXT), [(12_000, true)], "{streams:?}");
    }
}
