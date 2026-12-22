//! Seeks and track changes in a pulled Matroska file without Cues.
#![cfg(all(feature = "mkv_demux", feature = "mkv_mux"))]
// Test fixtures and a test rig, not an element.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::sync::{Arc, Mutex};

use profluens_containers::mkv::ebml::{self, id};
use profluens_containers::mkv::{MatroskaWriter, MkvDemux, TrackConfig};
use profluens_core::batch::Inputs;
use profluens_core::buffer::BufferFlags;
use profluens_core::clock::{Clock, MockClock};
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
    /// The offset of a read never served.
    withheld: Option<u64>,
    asked: Asked,
}

impl Element for MemSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        ctx.offer_ranges(OUT);
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(Ask { offset, len, tag, mut buf }) = ctx.next_ask(OUT) {
            if self.withheld == Some(offset) {
                continue;
            }
            self.asked.lock().unwrap().push((offset, len));
            let from = offset.min(self.file.len() as u64) as usize;
            let n = (len as usize).min(self.file.len() - from);
            buf.memory.as_mut_full()[..n].copy_from_slice(&self.file[from..from + n]);
            buf.memory.set_len(n);
            ctx.serve(OUT, tag, buf);
        }
        Ok(if ctx.asks_over(OUT) { Flow::Eos } else { Flow::Ok })
    }
}

/// The stamp in ms and the key flag of each frame.
type Frames = Vec<(u64, bool)>;

#[derive(Default)]
struct Rec {
    flushes: usize,
    /// Since the last flush.
    frames: Frames,
}

type Seen = Arc<Mutex<Rec>>;

struct RecSink(Seen);

impl Element for RecSink {
    fn desc(&self) -> &'static ElementDesc {
        &SINK
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(buf) = inputs.pop() {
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
        }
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
    secs: u64,
    /// Each picture block is a lace of two, the second without a stamp.
    laced: bool,
    /// The seconds a keyframe heads.
    key: &'a dyn Fn(u64) -> bool,
    /// The bytes of each picture in a second, none in one of 0.
    picture: &'a dyn Fn(u64) -> usize,
    /// `(start, duration)` in ms.
    captions: &'a [(u64, u64)],
}

const FILM: Film<'static> =
    Film { secs: 0, laced: false, key: &|_| true, picture: &|_| 2 << 10, captions: &[] };

impl Film<'_> {
    fn build(&self) -> Vec<u8> {
        let mut writer = MatroskaWriter::new(vec![
            TrackConfig::vp8(1, 320, 240),
            TrackConfig::audio(2, "A_AC3", Vec::new(), 48_000.0, 2, 0),
            TrackConfig::audio(3, "S_TEXT/UTF8", Vec::new(), 0.0, 0, 0),
        ]);
        writer.set_duration_ns(self.secs * S);
        let mut out = Vec::new();
        writer.write_header(&mut out).unwrap();
        for sec in 0..self.secs {
            // (ms into the Cluster, track, payload)
            let mut blocks: Vec<(u64, u8, Vec<u8>)> = Vec::new();
            let within = |ms: &u64| ms / 1_000 == sec;
            let picture = (self.picture)(sec);
            let pictures = (sec * 1_000..).step_by(PICTURE_MS as usize).take_while(within);
            for ms in pictures.filter(|_| picture > 0) {
                // a lace of fixed sizes says the frames past the first ahead of them
                let mut data = vec![0x10; picture];
                if self.laced {
                    data.insert(0, 1);
                }
                blocks.push((ms % 1_000, 1, data));
            }
            let first = (sec * 1_000).next_multiple_of(SOUND_MS);
            for ms in (first..).step_by(SOUND_MS as usize).take_while(within) {
                blocks.push((ms % 1_000, 2, vec![0x0B; 400]));
            }
            for (ms, _) in self.captions.iter().filter(|(ms, _)| within(ms)) {
                blocks.push((ms % 1_000, 3, b"caption".to_vec()));
            }
            blocks.sort_by_key(|block| (block.0, block.1));
            let mut cluster = Vec::new();
            ebml::write_uint(&mut cluster, id::TIMESTAMP, sec * 1_000);
            for (at, track, data) in blocks {
                let key = track != 1 || (at == 0 && (self.key)(sec));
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
            ebml::write_binary(&mut out, id::CLUSTER, &cluster);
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
    seeks: usize,
    /// Of the streams linked from the start, in their order.
    sinks: Vec<ElementId>,
}

impl Play {
    fn of(file: &[u8], streams: &[u32]) -> Play {
        Play::withholding(None, file, streams)
    }

    fn withholding(withheld: Option<u64>, file: &[u8], streams: &[u32]) -> Play {
        let clock = MockClock::starting_at(Timestamp::from_secs(1));
        let shared = Arc::new(clock.clone());
        let mut p = Pipeline::with(DebugSpec::default(), false, shared.clone());
        p.set_select_all(false);
        let (seen, asked) = (<[Seen; 3]>::default(), Asked::default());
        let src = p.add(MemSrc { file: Arc::from(file), withheld, asked: Arc::clone(&asked) });
        let head = file[..clusters(file)[0] as usize].to_vec();
        let demux = p.add(MkvDemux::new(head));
        p.set_element_pool(src, 1 << 20, 8);
        p.set_element_pool_bytes(demux, 128 << 10, 32, POOL_BYTES);
        p.link(src.src(OUT), demux.sink(MkvDemux::IN)).unwrap();
        p.preroll().unwrap();
        let mut sinks = Vec::new();
        for &stream in streams {
            sinks.push(Play::link(&mut p, demux, stream, &seen));
        }
        let run = p.step(shared).unwrap();
        Play { pipeline: p, run, clock, src, demux, seen, asked, seeks: 0, sinks }
    }

    fn link(p: &mut Pipeline, demux: ElementId, stream: u32, seen: &[Seen; 3]) -> ElementId {
        let pad = p.select(demux, stream).unwrap();
        let sink = p.add(RecSink(Arc::clone(&seen[stream as usize])));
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

    /// `stream` joins to present from `at_ms`, read from the Cluster of `key_s`.
    fn join(&mut self, stream: u32, at_ms: u64, (byte, key_s): (u64, u64)) {
        Play::link(&mut self.pipeline, self.demux, stream, &self.seen);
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
