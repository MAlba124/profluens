//! The one picture of a Key seek in films with several keyframes in a Cluster.
#![cfg(all(feature = "mkv_demux", feature = "mkv_mux"))]
// Test fixtures and a test rig, not an element.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::sync::{Arc, Mutex};

use profluens_containers::mkv::ebml::{self, id};
use profluens_containers::mkv::{Cues, MatroskaWriter, MkvDemux, TrackConfig, parse_seek_head};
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
use profluens_core::pipeline::{Pipeline, SeekMode, Serves};
use profluens_core::pull::Ask;
use profluens_core::sched::Stepped;
use profluens_core::time::Timestamp;
use profluens_core::topology::Leave;

const MS: u64 = 1_000_000;
const OUT: SrcPad = SrcPad(0);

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

struct MemSrc {
    file: Arc<[u8]>,
    pulled: bool,
    at: usize,
}

impl Element for MemSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        if self.pulled {
            ctx.offer_ranges(OUT);
        }
        ctx.publish_serves(Serves::FILE);
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        if self.pulled {
            while let Some(Ask { offset, len, tag, mut buf }) = ctx.next_ask(OUT) {
                let from = offset.min(self.file.len() as u64) as usize;
                let count = (len as usize).min(self.file.len() - from);
                buf.memory.as_mut_full()[..count].copy_from_slice(&self.file[from..from + count]);
                buf.memory.set_len(count);
                ctx.serve(OUT, tag, buf);
            }
            return Ok(if ctx.asks_over(OUT) { Flow::Eos } else { Flow::Ok });
        }
        if self.at >= self.file.len() {
            return Ok(Flow::Eos);
        }
        let Some(mut buf) = ctx.try_alloc() else { return Ok(Flow::Ok) };
        let count = buf.memory.capacity().min(512).min(self.file.len() - self.at);
        buf.memory.as_mut_full()[..count].copy_from_slice(&self.file[self.at..self.at + count]);
        buf.memory.set_len(count);
        ctx.out(OUT).push(buf);
        self.at += count;
        Ok(Flow::Ok)
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if matches!(event, Event::FlushStart) {
            self.at = ctx.seek_target().map_or(0, |target| target.to_byte as usize);
        }
        Ok(())
    }
}

/// The stamps in ms of the frames since the last flush.
type Seen = Arc<Mutex<Vec<u64>>>;

struct RecSink(Seen);

impl Element for RecSink {
    fn desc(&self) -> &'static ElementDesc {
        &SINK
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(buf) = inputs.pop() {
            if let (false, Some(pts)) = (buf.flags.contains(BufferFlags::HEADER), buf.pts.nanos()) {
                self.0.lock().unwrap().push(pts / MS);
            }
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

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stored {
    Simple,
    Laced,
    Group,
}

const VIDEO: u32 = 0;
const OTHER: u32 = 1;
const SOUND: u32 = 2;

/// Two video tracks and a sound in Clusters of 2 s. A picture each 100 ms, those of the other
/// video stored ahead of the first's.
#[derive(Clone, Copy)]
struct Film {
    stored: Stored,
    /// How far before the first's the other video's pictures are stamped, in ms.
    ahead: u64,
    /// The track the Cues name, [`BOTH`] for the two videos, and how far past its keyframes in ms.
    cues: Option<(u64, u64)>,
    /// The ms from one keyframe to the next in the first video and in the other.
    apart: [u64; 2],
}

const BOTH: u64 = 0;
const FILM: Film =
    Film { stored: Stored::Simple, ahead: 0, cues: Some((1, 0)), apart: [1_000, 1_000] };

fn build(film: Film) -> Vec<u8> {
    let Film { stored, ahead, cues: cued, apart } = film;
    let mut writer = MatroskaWriter::new(vec![
        TrackConfig::video(1, "V_VP9", Vec::new(), 64, 48),
        TrackConfig::video(2, "V_VP9", Vec::new(), 64, 48),
        TrackConfig::audio(3, "A_AC3", Vec::new(), 48_000.0, 2, 0),
    ]);
    writer.set_duration_ns(40_000 * MS);
    let mut head = Vec::new();
    writer.write_header(&mut head).unwrap();
    let segment = head.windows(4).position(|window| window == id::SEGMENT).unwrap() + 4;
    let (mut body, mut cues) = (Vec::new(), Vec::new());
    let place = |cues_at: u64| {
        let mut seek = Vec::new();
        ebml::write_binary(&mut seek, id::SEEK_ID, id::CUES);
        ebml::write_binary(&mut seek, id::SEEK_POSITION, &cues_at.to_be_bytes());
        let mut seeks = Vec::new();
        ebml::write_binary(&mut seeks, id::SEEK, &seek);
        let mut seek_head = Vec::new();
        ebml::write_binary(&mut seek_head, id::SEEK_HEAD, &seeks);
        if cued.is_some() { seek_head } else { Vec::new() }
    };
    let first = place(0).len() + head.len() - segment - 1;
    for base in (0..40_000u64).step_by(2_000) {
        let at = (first + body.len()) as u64;
        let mut cluster = Vec::new();
        ebml::write_uint(&mut cluster, id::TIMESTAMP, base);
        for ms in (0..2_000u64).step_by(100) {
            let key = |track: u64| {
                apart.get(track as usize - 1).is_some_and(|apart| (base + ms) % apart == 0)
            };
            let other = (ms + 1_000 - ahead) as i64 - 1_000;
            for (track, rel) in [(2u8, other), (1, ms as i64), (3, ms as i64)] {
                let rel = (rel as i16).to_be_bytes();
                let laced = stored == Stored::Laced && track != 3;
                let whole = key(track.into()) || track == 3;
                let simple = stored != Stored::Group || track == 3;
                let flags = if whole && simple { 0x80 } else { 0 } | if laced { 0x04 } else { 0 };
                let mut block = vec![0x80 | track, rel[0], rel[1], flags];
                block.extend(laced.then_some(1));
                block.resize(block.len() + if track == 1 { 2 << 10 } else { 200 }, track);
                if simple {
                    ebml::write_binary(&mut cluster, id::SIMPLE_BLOCK, &block);
                    continue;
                }
                let mut group = Vec::new();
                ebml::write_binary(&mut group, id::BLOCK, &block);
                if !whole {
                    ebml::write_binary(&mut group, id::REFERENCE_BLOCK, &[0x9C]);
                }
                ebml::write_binary(&mut cluster, id::BLOCK_GROUP, &group);
            }
            for of in [1, 2].into_iter().filter(|&track| key(track)) {
                let named = |cued: &(u64, u64)| cued.0 == of || cued.0 == BOTH;
                let Some((_, late)) = cued.filter(named) else { continue };
                let mut places = Vec::new();
                ebml::write_uint(&mut places, id::CUE_TRACK, of);
                ebml::write_uint(&mut places, id::CUE_CLUSTER_POSITION, at);
                let mut point = Vec::new();
                ebml::write_uint(&mut point, id::CUE_TIME, base + ms + late);
                ebml::write_binary(&mut point, id::CUE_TRACK_POSITIONS, &places);
                ebml::write_binary(&mut cues, id::CUE_POINT, &point);
            }
        }
        ebml::write_binary(&mut body, id::CLUSTER, &cluster);
    }
    let mut inside = place((first + body.len()) as u64);
    inside.extend_from_slice(&head[segment + 1..]);
    inside.extend_from_slice(&body);
    if cued.is_some() {
        ebml::write_binary(&mut inside, id::CUES, &cues);
    }
    let mut file = head[..segment].to_vec();
    ebml::write_size_fixed(&mut file, inside.len() as u64, 8);
    file.extend_from_slice(&inside);
    file
}

struct Play {
    pipeline: Pipeline,
    run: Stepped,
    clock: MockClock,
    src: ElementId,
    demux: ElementId,
    seen: [Seen; 3],
    /// Of the streams linked from the start, in their order.
    sinks: Vec<ElementId>,
}

impl Play {
    /// `file` with `streams` linked, nothing read yet.
    fn of(file: &[u8], pulled: bool, streams: &[u32]) -> Play {
        let clock = MockClock::starting_at(Timestamp::from_secs(1));
        let shared: Arc<dyn Clock> = Arc::new(clock.clone());
        let mut pipeline = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
        pipeline.set_select_all(false);
        let seen = <[Seen; 3]>::default();
        let src = pipeline.add(MemSrc { file: Arc::from(file), pulled, at: 0 });
        let head = &file[..file.windows(4).position(|window| window == id::CLUSTER).unwrap()];
        let info = parse_seek_head(head).unwrap();
        let demux = MkvDemux::new(head.to_vec());
        let demux = pipeline.add(match info.cues_pos.map(|at| at + info.segment_data_start) {
            Some(at) => {
                let (from, scale) = (info.segment_data_start, info.timestamp_scale);
                demux.with_cues(Cues::parse(&file[at as usize..], from, scale), Some(at))
            }
            None => demux,
        });
        pipeline.set_element_pool_bytes(demux, 128 << 10, 512, 16 << 20);
        pipeline.link(src.src(OUT), demux.sink(MkvDemux::IN)).unwrap();
        pipeline.preroll().unwrap();
        let mut link = |&stream: &u32| Play::link(&mut pipeline, demux, stream, &seen);
        let sinks = streams.iter().map(&mut link).collect();
        let run = pipeline.step(shared).unwrap();
        Play { pipeline, run, clock, src, demux, seen, sinks }
    }

    fn link(pipeline: &mut Pipeline, demux: ElementId, stream: u32, seen: &[Seen; 3]) -> ElementId {
        let pad = pipeline.select(demux, stream).unwrap();
        let sink = pipeline.add(RecSink(Arc::clone(&seen[stream as usize])));
        pipeline.link(demux.src(pad), sink.sink(SinkPad(0))).unwrap();
        sink
    }

    /// Runs `passes` at most, or until nothing is left to do.
    fn drive(&mut self, passes: usize) {
        for turn in 0..passes {
            self.run.service();
            let groups = self.run.groups();
            let mut order = (0..groups).map(|group| (turn + group) % groups);
            if let Some(group) = order.find(|group| self.run.ready(*group)) {
                self.run.pass(group).expect("a pass");
                continue;
            }
            let Some(to) = self.run.next_deadline() else { return };
            self.clock.advance(Timestamp(to.0.saturating_sub(self.clock.now().0).max(1)));
        }
    }

    /// Links `stream` with a restart at `ms`.
    fn join(&mut self, stream: u32, ms: u64) {
        Play::link(&mut self.pipeline, self.demux, stream, &self.seen);
        let index = self.pipeline.index(self.demux).unwrap();
        let (byte, at) = index.restart_for(stream, Timestamp(ms * MS)).unwrap();
        let targets = [(self.src, byte, at), (self.demux, byte, at)];
        self.pipeline.commit_at(Timestamp(ms * MS), &targets).unwrap();
    }

    fn key_seek(&mut self, ms: u64) {
        self.pipeline.control().seek(Timestamp(ms * MS), SeekMode::Key).unwrap();
    }

    fn taken(&self, stream: u32) -> Vec<u64> {
        self.seen[stream as usize].lock().unwrap().clone()
    }

    /// What each stream shows of a key seek to `ms`.
    fn still(&mut self, ms: u64) -> [Vec<u64>; 3] {
        self.key_seek(ms);
        self.drive(100_000);
        [VIDEO, OTHER, SOUND].map(|stream| self.taken(stream))
    }
}

const NONE: Vec<u64> = Vec::new();

#[test]
fn a_key_seek_onto_the_second_keyframe_of_a_cluster_shows_that_one() {
    for stored in [Stored::Simple, Stored::Laced, Stored::Group] {
        for pulled in [true, false] {
            let mut play = Play::of(&build(Film { stored, ..FILM }), pulled, &[VIDEO, SOUND]);
            for (target, shown) in [(9_100, 9_000), (8_100, 8_000), (39_900, 39_000), (0, 0)] {
                let still = play.still(target);
                assert_eq!(still, [vec![shown], NONE, NONE], "{target}, {stored:?}, {pulled}");
            }
        }
    }
}

/// The pictures of the other video are stored first.
#[test]
fn a_still_of_two_videos_is_of_the_one_the_index_names() {
    for (ahead, pulled) in [(0, true), (200, true), (0, false), (200, false)] {
        let file = build(Film { ahead, ..FILM });
        let mut play = Play::of(&file, pulled, &[VIDEO, OTHER]);
        assert_eq!(play.still(9_100), [vec![9_000], NONE, NONE], "{ahead} ms ahead");
        let mut play = Play::of(&file, pulled, &[OTHER]);
        if !pulled {
            // the first pass tells how it is read
            play.drive(3);
        }
        // the Cues name no key of it, pulled it is sought as without Cues
        let shown = match (ahead, pulled) {
            (0, true) => 10_000,
            (0, false) => 9_000,
            _ => 9_800,
        };
        assert_eq!(play.still(9_100), [NONE, vec![shown], NONE], "{ahead} ms ahead, alone");
    }
    let file = build(Film { cues: Some((2, 0)), ..FILM });
    let mut play = Play::of(&file, true, &[VIDEO, OTHER]);
    assert_eq!(play.still(9_100), [NONE, vec![9_000], NONE], "the Cues name the other");
}

#[test]
fn a_key_seek_right_behind_a_joined_video_shows_its_keyframe() {
    let file = build(FILM);
    for passes in [0, 3, 6] {
        let mut play = Play::of(&file, true, &[SOUND]);
        play.drive(passes);
        play.join(VIDEO, 5_100);
        assert_eq!(play.still(9_100), [vec![9_000], NONE, NONE], "after {passes} passes");
    }
}

#[test]
fn a_sound_joined_right_behind_a_key_seek_plays_on_from_its_keyframe() {
    let mut play = Play::of(&build(FILM), true, &[VIDEO]);
    play.key_seek(9_100);
    play.join(SOUND, 9_100);
    play.drive(100_000);
    let every: Vec<u64> = (9_000..40_000).step_by(100).collect();
    assert_eq!(play.taken(VIDEO), every);
}

/// Without Cues the index names no keyframe there. One before the target is presented by nobody.
#[test]
fn a_still_without_cues_shows_the_first_keyframe_from_its_target_on() {
    let mut play = Play::of(&build(Film { cues: None, ..FILM }), true, &[VIDEO, SOUND]);
    for (target, shown) in [(9_100, 10_000), (21_300, 22_000), (31_000, 31_000)] {
        assert_eq!(play.still(target), [vec![shown], NONE, NONE], "{target}");
    }
}

#[test]
fn a_still_past_the_last_keyframe_shows_one_before_it_and_the_run_goes_on() {
    for cues in [None, Some((1, 50))] {
        let mut play = Play::of(&build(Film { cues, ..FILM }), true, &[VIDEO, SOUND]);
        assert_eq!(play.still(39_900), [vec![38_000], NONE, NONE], "{cues:?}");
        assert_eq!(play.still(30_900)[0], [31_000], "{cues:?}");
    }
}

impl Play {
    /// Runs until `stream` put out its frame at `ms`.
    fn play_to(&mut self, stream: u32, ms: u64) {
        while self.taken(stream).last().is_none_or(|last| *last < ms) {
            self.drive(1);
        }
    }

    /// The first picture `stream` shows of a seek to `ms`, the run then over but for a still's.
    fn first_of(&mut self, stream: u32, ms: u64, mode: SeekMode) -> Option<u64> {
        // no position, a target within what was read is sought too
        self.pipeline.control().seek_from(Timestamp::NONE, Timestamp(ms * MS), mode).unwrap();
        self.drive(100_000);
        self.taken(stream).first().copied()
    }
}

/// The keyframe spacings of two videos, angles of one film and a cover stored ahead of it.
const SPACINGS: [[u64; 2]; 3] = [[2_000, 5_000], [5_000, 2_000], [40_000, 5_000]];
const TARGETS: [u64; 3] = [7_300, 2_900, 23_900];

/// Each video has cues of its own (RFC 9559 section 22.1), the other's say nothing of its keys.
#[test]
fn a_seek_of_a_lone_video_starts_at_its_own_key_whichever_the_first_cued_is() {
    let modes = [SeekMode::Keyframe, SeekMode::Accurate, SeekMode::Key];
    let links: [(u32, &[u32]); 4] = [
        (OTHER, &[OTHER, SOUND]),
        (OTHER, &[OTHER]),
        (VIDEO, &[VIDEO, SOUND]),
        (VIDEO, &[VIDEO, OTHER]),
    ];
    for apart in SPACINGS {
        let file = build(Film { cues: Some((BOTH, 0)), apart, ..FILM });
        for (stream, linked) in links {
            let every = apart[stream as usize];
            for (pulled, mode) in [true, false].into_iter().flat_map(|on| modes.map(|m| (on, m))) {
                for to in TARGETS {
                    let first = Play::of(&file, pulled, linked).first_of(stream, to, mode);
                    let how = format!("{to} ms, {mode:?}, {linked:?}, pulled {pulled}");
                    assert_eq!(first, Some(to / every * every), "{how}, keys {apart:?}");
                }
            }
        }
    }
}

/// Cues are optional for each video (RFC 9559 section 22.1). Those of another place a seek near,
/// a pulled run looks for the last key of its own there and may start a key or two before it.
#[test]
fn a_seek_of_a_video_the_cues_leave_out_starts_at_or_before_its_own_last_key() {
    let modes = [SeekMode::Keyframe, SeekMode::Accurate];
    let links: [(u32, u64, &[u32]); 3] =
        [(OTHER, 1, &[OTHER, SOUND]), (OTHER, 1, &[OTHER]), (VIDEO, 2, &[VIDEO, SOUND])];
    for (apart, (stream, cued, linked)) in
        SPACINGS.into_iter().flat_map(|apart| links.map(|link| (apart, link)))
    {
        let file = build(Film { cues: Some((cued, 0)), apart, ..FILM });
        let every = apart[stream as usize];
        for (mode, to) in modes.into_iter().flat_map(|mode| TARGETS.map(|to| (mode, to))) {
            for read in [None, Some(36_000)] {
                let mut play = Play::of(&file, true, linked);
                read.into_iter().for_each(|ms| play.play_to(stream, ms));
                let first = play.first_of(stream, to, mode);
                let how = format!(
                    "{first:?} for {to} ms, {mode:?}, {linked:?} cued {cued}, keys {apart:?}, {read:?}"
                );
                let key = to / every * every;
                let near = |first: u64| first <= key && first + 7_000 >= key;
                assert!(first.is_some_and(near), "{how}");
            }
        }
    }
}

/// Without Cues the index grows by the keys of the video that plays.
#[test]
fn an_index_grown_from_the_file_is_of_the_video_that_plays() {
    for (apart, to) in SPACINGS.into_iter().flat_map(|apart| TARGETS.map(|to| (apart, to))) {
        let file = build(Film { cues: None, apart, ..FILM });
        let key = to / apart[1] * apart[1];
        // past the eighth key, the index publishes by doubling steps
        for (pulled, read) in [(true, None), (true, Some(36_000)), (false, Some(36_000))] {
            let mut play = Play::of(&file, pulled, &[OTHER, SOUND]);
            read.into_iter().for_each(|ms| play.play_to(OTHER, ms));
            let first = play.first_of(OTHER, to, SeekMode::Accurate);
            let how = format!("{first:?} for {to} ms, keys {apart:?}, pulled {pulled}, {read:?}");
            // with nothing read the walk aims 5 s back, so it may start a key or two before
            let back = if read.is_none() { 5_000 } else { 0 };
            assert!(first.is_some_and(|first| first <= key && first + back >= key), "{how}");
        }
    }
}

#[test]
fn a_seek_behind_a_switch_of_videos_starts_at_a_key_of_the_new_one() {
    for (apart, to) in SPACINGS.into_iter().flat_map(|apart| TARGETS.map(|to| (apart, to))) {
        // the source here starts over for a track that joins only when it is pulled
        let both = Some((BOTH, 0));
        for (cues, pulled) in [(both, true), (both, false), (None, true), (Some((1, 0)), true)] {
            let mut play = Play::of(&build(Film { cues, apart, ..FILM }), pulled, &[VIDEO, SOUND]);
            play.play_to(VIDEO, 1_000);
            play.pipeline.remove(play.sinks[0], Leave::Cut).unwrap();
            play.join(OTHER, 100);
            play.play_to(OTHER, 30_000);
            let first = play.first_of(OTHER, to, SeekMode::Accurate);
            let how = format!("{to} ms, keys {apart:?}, cues {cues:?}, pulled {pulled}");
            assert_eq!(first, Some(to / apart[1] * apart[1]), "{how}");
        }
    }
}
