//! A pulled `mp4demux` keeps the tracks of a file that stores them far apart near each other in
//! time, so a consumer that takes its pads in time order goes on and holds a bounded count.

#![cfg(all(feature = "mkv_demux", feature = "mp4_demux", feature = "mp4_mux"))]
// Tests own their fixtures and their recordings.
#![allow(clippy::disallowed_methods)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use profluens_containers::mp4::Mp4Demux;
use profluens_containers::mp4::reader::PACE_BOUND_NS;
use profluens_containers::mp4::writer::{self, Entry, Table, TrackMoov};
use profluens_core::batch::Inputs;
use profluens_core::buffer::{Buffer, BufferFlags};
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
use profluens_core::pipeline::{Pipeline, SeekMode};
use profluens_core::pull::Ask;
use profluens_core::sched::{Outcome, Stepped};
use profluens_core::time::Timestamp;

const FPS: i64 = 25;
const FRAME_TICKS: i64 = 90_000 / FPS;
const FRAME_NS: u64 = 1_000_000_000 / FPS as u64;
const AUDIO_TICKS: i64 = 1024;
const RATE: i64 = 48_000;
/// The audio frames a second, the densest track.
const DENSEST: usize = (RATE / AUDIO_TICKS + 1) as usize;
/// The most a reader holds of the track ahead, what the densest track presents within
/// `PACE_BOUND_NS` and a few more.
const HOLD_BOUND: usize = (PACE_BOUND_NS as usize * DENSEST).div_ceil(1_000_000_000) + 8;
/// The jumps a paced walk makes a second of media at most, one each way a turn of 2.5 s.
const TURN_JUMPS: usize = 1;
/// The bytes between two asks that read on, `pull::GAP`.
const GAP: u64 = 64 << 10;
/// The most a remux writes of one track ahead of the other, the bound of the walk and what
/// core's links add between the demuxer and the muxer.
const REMUX_SPREAD_MS: u64 = 9_000;

/// An `avcC` of one SPS and one PPS, 128x96 Baseline.
const AVCC: [u8; 39] = [
    0x01, 0x42, 0xC0, 0x0A, 0xFF, 0xE1, 0x00, 0x17, 0x67, 0x42, 0xC0, 0x0A, 0xD9, 0x02, 0x0D, 0xB0,
    0x11, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00, 0x1E, 0x0F, 0x12, 0x26, 0x48, 0x01,
    0x00, 0x05, 0x68, 0xCB, 0x83, 0xCB, 0x20,
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Layout {
    /// A chunk of each track a second, in time order.
    Interleaved,
    /// Every picture, then every audio frame.
    Apart,
}

/// The samples of `track` in second `second`, a cue a second for the text track.
fn per_second(track: usize, second: i64, seconds: i64) -> std::ops::Range<i64> {
    match track {
        0 => (second * FPS)..((second + 1) * FPS).min(seconds * FPS),
        1 => {
            let blocks = seconds * RATE / AUDIO_TICKS;
            (second * RATE / AUDIO_TICKS)..((second + 1) * RATE / AUDIO_TICKS).min(blocks)
        }
        _ => second..second + 1,
    }
}

/// `seconds` of 25 H.264 pictures a second, an IDR every two seconds, beside AAC frames of
/// 1024 samples at 48 kHz. Each sample's bytes are its own and none is zero.
fn movie(seconds: i64, layout: Layout) -> Vec<u8> {
    movie_with(seconds, layout, false, (1, 0))
}

/// [`movie`], with `cues` a `tx3g` cue a second stored ahead of every other sample, and track
/// `late.0` presented `late.1` ms after its media time by an empty edit.
fn movie_with(seconds: i64, layout: Layout, cues: bool, late: (usize, u64)) -> Vec<u8> {
    let text = writer::video_head(3, Entry::Tx3g, 0, 0);
    let mut heads = vec![
        writer::video_head(1, Entry::Avc(AVCC.to_vec()), 128, 96),
        writer::audio_head(2, Entry::Aac(vec![0x11, 0x90]), RATE as u32, 2),
    ];
    if cues {
        heads.push(writer::TrackHead { handler: writer::Handler::Text, timescale: 1000, ..text });
    }
    let mut tables: Vec<Table> =
        (0..heads.len()).map(|track| Table::new(track as u32 + 1).unwrap()).collect();
    let mut file = Vec::new();
    writer::ftyp(&mut file, false);
    let patch = writer::mdat_head(&mut file);
    let in_turn = |track: usize| (0..seconds).map(move |second| (track, second));
    let mut order: Vec<(usize, i64)> = if cues { in_turn(2).collect() } else { Vec::new() };
    match layout {
        Layout::Interleaved => order.extend((0..seconds).flat_map(|at| [(0, at), (1, at)])),
        Layout::Apart => order.extend(in_turn(0).chain(in_turn(1))),
    }
    for (track, second) in order {
        for (first, number) in per_second(track, second, seconds).enumerate() {
            let key = number % (2 * FPS) == 0;
            let (size, pts, hint) = match track {
                0 => (300 + (number % 7) as u32, number * FRAME_TICKS, FRAME_TICKS as u32),
                1 => (100 + (number % 5) as u32, number * AUDIO_TICKS, AUDIO_TICKS as u32),
                _ => (7, number * 1000, 1000),
            };
            let row = writer::Sample { size, pts, hint, sync: track != 0 || key };
            let chunk = (first == 0).then_some(file.len() as u64);
            tables[track].push(track as u32 + 1, row, chunk).unwrap();
            let from = file.len();
            let byte = |at: u32| 1 + ((number as u32 * 7 + at + track as u32 * 101) % 255) as u8;
            file.extend((0..size).map(byte));
            match track {
                0 => {
                    file[from..from + 4].copy_from_slice(&(size - 4).to_be_bytes());
                    file[from + 4] = if key { 0x65 } else { 0x41 };
                }
                1 => {}
                _ => file[from..from + 2].copy_from_slice(&5u16.to_be_bytes()),
            }
        }
    }
    let mdat_len = file.len() as u64 - (patch as u64 - 8);
    file[patch..patch + 8].copy_from_slice(&mdat_len.to_be_bytes());
    let mut dts: Vec<Vec<i64>> = tables.iter().map(|table| vec![0i64; table.len()]).collect();
    let mut moovs = Vec::new();
    for (track, ((head, table), dts)) in heads.iter().zip(&tables).zip(dts.iter_mut()).enumerate() {
        let (pts, hints) = (&table.pts, &table.hints);
        writer::decode_times(head.handler, head.timescale, pts, hints, None, None, dts);
        let empty = if track == late.0 { late.1 } else { 0 };
        moovs.push(writer::progressive_edit(head, table, dts, 0, empty));
    }
    let tracks: Vec<TrackMoov<'_>> = (0..heads.len())
        .map(|track| TrackMoov {
            head: &heads[track],
            edit: moovs[track].0,
            table: Some(&tables[track]),
            dts: &dts[track],
            media_duration: moovs[track].1,
        })
        .collect();
    writer::moov(&mut file, &tracks, false);
    file
}

/// The EBML magic a Matroska file opens with, and a Cluster's id, where its head ends.
const MKV_MAGIC: [u8; 4] = [0x1A, 0x45, 0xDF, 0xA3];
const MKV_CLUSTER: [u8; 4] = [0x1F, 0x43, 0xB6, 0x75];

/// [`movie`] interleaved as Matroska, a second of pictures then a second of audio frames.
fn mkv_movie(seconds: i64) -> Vec<u8> {
    let video =
        profluens_containers::mkv::TrackConfig::video(1, "V_MPEG4/ISO/AVC", AVCC.to_vec(), 128, 96);
    let audio = profluens_containers::mkv::TrackConfig::audio(
        2,
        "A_AAC",
        vec![0x11, 0x90],
        RATE as f64,
        2,
        0,
    );
    let mut writer = profluens_containers::mkv::MatroskaWriter::new(vec![video, audio]);
    writer.enable_cues();
    let mut file = Vec::new();
    writer.write_header(&mut file).unwrap();
    for (second, track) in (0..seconds).flat_map(|second| [(second, 0), (second, 1)]) {
        for number in per_second(track, second, seconds) {
            let key = number % (2 * FPS) == 0;
            let (size, pts_ns) = match track {
                0 => (300 + (number % 7) as u32, number as u64 * FRAME_NS),
                _ => {
                    let ns = number as u64 * AUDIO_TICKS as u64 * 1_000_000_000 / RATE as u64;
                    (100 + (number % 5) as u32, ns)
                }
            };
            let byte = |at: u32| 1 + ((number as u32 * 7 + at + track as u32 * 101) % 255) as u8;
            let mut frame: Vec<u8> = (0..size).map(byte).collect();
            if track == 0 {
                frame[..4].copy_from_slice(&(size - 4).to_be_bytes());
                frame[4] = if key { 0x65 } else { 0x41 };
            }
            let number = track as u64 + 1;
            writer.write_frame(&mut file, number, pts_ns, &frame, track != 0 || key).unwrap();
        }
    }
    writer.finalize(&mut file);
    file
}

static BYTES: [OfferDesc; 1] = [OfferDesc::any("bytes")];
static ANY: [OfferDesc; 1] = [OfferDesc::wildcard()];
static SRC_PADS: [PadDesc; 1] = [PadDesc { name: "src", offers: &BYTES }];
static ONE_SINK: [PadDesc; 1] = [PadDesc { name: "sink", offers: &ANY }];
static TWO_SINKS: [PadDesc; 2] =
    [PadDesc { name: "sink_0", offers: &ANY }, PadDesc { name: "sink_1", offers: &ANY }];

const fn desc(
    name: &'static str,
    sinks: &'static [PadDesc],
    srcs: &'static [PadDesc],
    inputs: InputPolicy,
) -> ElementDesc {
    ElementDesc {
        name,
        sinks,
        srcs,
        props: &[],
        sched: SchedHint::Active,
        inputs,
        latency: LatencyDesc::NONE,
        make_default: None,
        io: false,
        couplings: &[],
    }
}

static SRC: ElementDesc = desc("src", &[], &SRC_PADS, InputPolicy::None);
static ORDERED: ElementDesc = desc("ordered", &TWO_SINKS, &[], InputPolicy::Any);
static PACED: ElementDesc = desc("paced", &ONE_SINK, &[], InputPolicy::Any);
static COLLECT: ElementDesc = desc("collect", &ONE_SINK, &[], InputPolicy::Any);
static REC: ElementDesc = desc("rec", &ONE_SINK, &[], InputPolicy::Any);

/// The ranges asked, offset and length, in the order asked.
type Asks = Arc<Mutex<Vec<(u64, u32)>>>;

/// Serves the demuxer's asks in the order asked and records them, or pushes the file.
struct Src {
    data: Arc<Vec<u8>>,
    asks: Option<Asks>,
    at: usize,
}

impl Element for Src {
    fn desc(&self) -> &'static ElementDesc {
        &SRC
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        if self.asks.is_some() {
            ctx.offer_ranges(SrcPad(0));
            ctx.serve_in_order(SrcPad(0), true);
        }
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        let Some(asks) = self.asks.as_ref().filter(|_| ctx.pulled(SrcPad(0))) else {
            if self.at >= self.data.len() {
                return Ok(Flow::Eos);
            }
            let Some(mut buf) = ctx.try_alloc() else { return Ok(Flow::Ok) };
            let len = buf.memory.capacity().min(self.data.len() - self.at);
            buf.memory.as_mut_full()[..len].copy_from_slice(&self.data[self.at..self.at + len]);
            buf.memory.set_len(len);
            ctx.out(SrcPad(0)).push(buf);
            self.at += len;
            return Ok(Flow::Ok);
        };
        while let Some(Ask { offset, len, tag, mut buf }) = ctx.next_ask(SrcPad(0)) {
            asks.lock().unwrap().push((offset, len));
            let from = (offset as usize).min(self.data.len());
            let to = (from + len as usize).min(self.data.len());
            buf.memory.as_mut_full()[..to - from].copy_from_slice(&self.data[from..to]);
            buf.memory.set_len(to - from);
            ctx.serve(SrcPad(0), tag, buf);
        }
        Ok(if ctx.asks_over(SrcPad(0)) { Flow::Eos } else { Flow::Ok })
    }
}

/// A buffer taken, its stamp and bytes, a header left out.
type Out = (Option<u64>, Vec<u8>);

#[derive(Default)]
struct Took {
    pads: [Vec<Out>; 2],
    /// The most buffers held at once waiting for the other pad, nothing to compare there.
    most_held: usize,
}

/// Takes its two pads in time order, the lower front first. With `own` it holds every buffer
/// it is given until it is the lowest, as a muxer does, else it leaves the other pad's input
/// waiting upstream. A pad that ended holds nothing back. A flush starts the record over.
struct Ordered {
    own: bool,
    held: [VecDeque<Buffer>; 2],
    took: Arc<Mutex<Took>>,
}

impl Ordered {
    fn front(&self, ctx: &Ctx, pad: usize) -> Option<u64> {
        let front = match self.own {
            true => self.held[pad].front(),
            false => ctx.front_input_on(SinkPad(pad as u32)),
        };
        front.map(|buf| buf.pts.nanos().unwrap_or(0))
    }
}

impl Element for Ordered {
    fn desc(&self) -> &'static ElementDesc {
        &ORDERED
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        let took = Arc::clone(&self.took);
        let mut took = took.lock().unwrap();
        loop {
            for (pad, held) in self.held.iter_mut().enumerate().filter(|_| self.own) {
                while let Some(buf) = ctx.pop_input_on(SinkPad(pad as u32)) {
                    held.push_back(buf);
                }
            }
            let over = |pad: usize| ctx.is_pad_closed(SinkPad(pad as u32));
            let pad = match (self.front(ctx, 0), self.front(ctx, 1)) {
                (Some(first), Some(second)) => usize::from(second < first),
                (Some(_), None) if over(1) => 0,
                (None, Some(_)) if over(0) => 1,
                _ => {
                    let held = self.held.iter().map(VecDeque::len).sum();
                    took.most_held = took.most_held.max(held);
                    break;
                }
            };
            let buf = match self.own {
                true => self.held[pad].pop_front(),
                false => ctx.pop_input_on(SinkPad(pad as u32)),
            };
            let Some(buf) = buf else { break };
            if !buf.flags.contains(BufferFlags::HEADER) {
                took.pads[pad].push((buf.pts.nanos(), buf.memory.data().to_vec()));
            }
        }
        Ok(Flow::Ok)
    }

    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if matches!(event, Event::FlushStart) {
            self.held.iter_mut().for_each(VecDeque::clear);
            self.took.lock().unwrap().pads.iter_mut().for_each(Vec::clear);
        }
        Ok(())
    }
}

/// Takes each buffer when the clock reaches it, as a player's sink does, and when it took the
/// first.
struct Paced(Arc<Mutex<Option<Timestamp>>>);

impl Element for Paced {
    fn desc(&self) -> &'static ElementDesc {
        &PACED
    }

    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(front) = inputs.front() {
            if front.pts.is_some() && !ctx.due(front.pts) {
                break;
            }
            self.0.lock().unwrap().get_or_insert(ctx.now());
            inputs.pop();
        }
        Ok(Flow::Ok)
    }
}

/// Takes every buffer as it comes and records it, a header left out.
struct Rec(Arc<Mutex<Vec<Out>>>);

impl Element for Rec {
    fn desc(&self) -> &'static ElementDesc {
        &REC
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let mut out = self.0.lock().unwrap();
        while let Some(buf) = inputs.pop() {
            if !buf.flags.contains(BufferFlags::HEADER) {
                out.push((buf.pts.nanos(), buf.memory.data().to_vec()));
            }
        }
        Ok(Flow::Ok)
    }
}

/// Keeps the bytes a muxer writes, patches applied.
struct Collect(Arc<Mutex<Vec<u8>>>);

impl Element for Collect {
    fn desc(&self) -> &'static ElementDesc {
        &COLLECT
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let mut out = self.0.lock().unwrap();
        while let Some(buf) = inputs.pop() {
            out.extend_from_slice(buf.memory.data());
        }
        Ok(Flow::Ok)
    }

    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if let Event::Patch { offset, data } = event {
            let mut out = self.0.lock().unwrap();
            let at = *offset as usize;
            out[at..at + data.len()].copy_from_slice(data.data());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// An [`Ordered`] that leaves the other pad waiting upstream, a sync element's way.
    Strict,
    /// An [`Ordered`] that holds what it is given, a muxer's way, beside a demuxer pool that
    /// never runs short.
    Holding,
    /// A [`Paced`] sink a pad.
    Player,
    /// `mp4mux` into a [`Collect`].
    Remux,
    /// `mkvmux` into a [`Collect`].
    RemuxMkv,
}

#[derive(Default)]
struct Played {
    took: Took,
    asks: Vec<(u64, u32)>,
    /// When each pad's first buffer was taken, for a player.
    firsts: Vec<Option<Timestamp>>,
    /// What a muxer wrote.
    written: Vec<u8>,
    /// Every group exited within the pass budget.
    ended: bool,
    /// The demuxer's pool at the end of the run.
    pool: profluens_core::memory::PoolStats,
}

/// Plays `file` into `shape`, pulled or pushed, seeking to `seek.1` once `seek.0` pictures were
/// taken.
fn play(file: &Arc<Vec<u8>>, shape: Shape, pulled: bool, seek: Option<(usize, u64)>) -> Played {
    // room for the copies of a second or more of interleave beside the ranges read ahead
    let slots = if shape == Shape::Holding && !pulled { 1 << 14 } else { 512 };
    play_on(file, (shape, pulled, seek), Some((64 << 10, slots, 32 << 20)))
}

/// [`play`] with the demuxer on a pool of `pool`, slot size, slots and bytes, or the
/// pipeline's default. A Matroska `file` goes through `mkvdemux`.
fn play_on(
    file: &Arc<Vec<u8>>,
    (shape, pulled, seek): (Shape, bool, Option<(usize, u64)>),
    pool: Option<(usize, u32, u64)>,
) -> Played {
    let clock = MockClock::starting_at(Timestamp::from_secs(1));
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let mut pipeline = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
    let asks: Asks = Arc::default();
    let pulls = pulled.then(|| Arc::clone(&asks));
    let src = pipeline.add(Src { data: Arc::clone(file), asks: pulls, at: 0 });
    let demux = match file.windows(4).position(|word| word == MKV_CLUSTER) {
        Some(cluster) if file.starts_with(&MKV_MAGIC) => {
            pipeline.add(profluens_containers::mkv::MkvDemux::new(file[..cluster].to_vec()))
        }
        _ => pipeline.add(Mp4Demux::new(file.to_vec())),
    };
    if let Some((slot, slots, bytes)) = pool {
        pipeline.set_element_pool_bytes(demux, slot, slots, bytes);
    }
    pipeline.link(src.src(SrcPad(0)), demux.sink(Mp4Demux::IN)).expect("src -> demux");
    let mut added = pipeline.preroll().expect("preroll").srcs;
    added.truncate(2);
    let took = Arc::new(Mutex::new(Took::default()));
    let firsts: Vec<Arc<Mutex<Option<Timestamp>>>> = added.iter().map(|_| Arc::default()).collect();
    let written = Arc::new(Mutex::new(Vec::new()));
    match shape {
        Shape::Strict | Shape::Holding => {
            let own = shape == Shape::Holding;
            let ordered =
                pipeline.add(Ordered { own, held: Default::default(), took: Arc::clone(&took) });
            for (index, pad) in added.iter().enumerate() {
                let to = ordered.sink(SinkPad(index as u32));
                pipeline.link(pad.element.src(pad.pad), to).expect("demux -> sink");
            }
        }
        Shape::Player => {
            for (pad, first) in added.iter().zip(&firsts) {
                let sink = pipeline.add(Paced(Arc::clone(first)));
                pipeline
                    .link(pad.element.src(pad.pad), sink.sink(SinkPad(0)))
                    .expect("pad -> sink");
            }
        }
        Shape::RemuxMkv => {
            let mux = pipeline.add(profluens_containers::mkv::MkvMuxN::new());
            for (index, pad) in added.iter().enumerate() {
                let to = mux.sink(profluens_containers::mkv::MkvMuxN::INS[index]);
                pipeline.link(pad.element.src(pad.pad), to).expect("pad -> mux");
            }
            let sink = pipeline.add(Collect(Arc::clone(&written)));
            pipeline
                .link(mux.src(profluens_containers::mkv::MkvMuxN::OUT), sink.sink(SinkPad(0)))
                .expect("mux -> sink");
        }
        Shape::Remux => {
            let mux = pipeline.add(profluens_containers::mp4::Mp4Mux::tracks(
                profluens_containers::mp4::Mode::Progressive,
                added.len(),
            ));
            for (index, pad) in added.iter().enumerate() {
                let to = mux.sink(profluens_containers::mp4::Mp4Mux::INS[index]);
                pipeline.link(pad.element.src(pad.pad), to).expect("pad -> mux");
            }
            let sink = pipeline.add(Collect(Arc::clone(&written)));
            pipeline
                .link(mux.src(profluens_containers::mp4::Mp4Mux::OUT), sink.sink(SinkPad(0)))
                .expect("mux -> sink");
        }
    }
    let control = pipeline.control();
    let mut run = pipeline.step(Arc::clone(&shared)).expect("step");
    let tap = pipeline.tap_handle();
    let mut seek = seek;
    let ended = drive(&mut run, &clock, || {
        if let Some((after, to)) = seek
            && took.lock().unwrap().pads[0].len() >= after
        {
            let plan = control.seek(Timestamp(to), SeekMode::Accurate).expect("a seek");
            assert!(matches!(plan, profluens_core::pipeline::SeekPlan::Seek { .. }), "{plan:?}");
            seek = None;
        }
        false
    });
    let pool = tap.pool_of(demux).unwrap_or_default();
    run.control().stop();
    Played {
        took: std::mem::take(&mut *took.lock().unwrap()),
        asks: std::mem::take(&mut *asks.lock().unwrap()),
        firsts: firsts.iter().map(|first| *first.lock().unwrap()).collect(),
        written: std::mem::take(&mut *written.lock().unwrap()),
        ended,
        pool,
    }
}

/// Passes the groups of `run` in turn, so none runs far ahead of the one it feeds, until `stop`
/// says so or nothing is left to do. Whether every group exited.
fn drive(run: &mut Stepped, clock: &MockClock, mut stop: impl FnMut() -> bool) -> bool {
    for turn in 0..400_000 {
        if stop() {
            return false;
        }
        run.service();
        let groups = run.groups();
        if let Some(group) =
            (0..groups).map(|step| (turn + step) % groups).find(|at| run.ready(*at))
        {
            run.pass(group).expect("pass");
            continue;
        }
        let Some(to) = run.next_deadline() else { break };
        clock.advance(Timestamp(to.0.saturating_sub(clock.now().0).max(1)));
    }
    (0..run.groups()).all(|at| matches!(run.outcome(at), Some(Outcome::Exit)))
}

/// The asks that read away from where the one before ended, back or past a gap.
fn jumps(asks: &[(u64, u32)]) -> usize {
    let far = |pair: &[(u64, u32)]| {
        let end = pair[0].0 + u64::from(pair[0].1);
        pair[1].0 < end || pair[1].0 > end + GAP
    };
    asks.windows(2).filter(|pair| far(pair)).count()
}

/// The most a reader of `file` in its order holds of one track before the other catches up,
/// in ms.
fn spread_ms(file: &[u8]) -> u64 {
    let reader = profluens_containers::mp4::Mp4Reader::new(file).expect("the remux resolves");
    let scales: Vec<u64> = reader.tracks().iter().map(|track| u64::from(track.timescale)).collect();
    let mut last = vec![0u64; scales.len()];
    let mut most = 0;
    for sample in reader.samples() {
        let ns = sample.pts().max(0) as u64 * 1_000_000_000 / scales[sample.track()];
        last[sample.track()] = ns;
        most = most.max(ns.saturating_sub(last.iter().copied().min().unwrap_or(0)));
    }
    most / 1_000_000
}

fn counts(took: &Took) -> [usize; 2] {
    [took.pads[0].len(), took.pads[1].len()]
}

/// A file of every picture before every audio frame plays to its end through a consumer that
/// takes its pads in time order and holds nothing of its own. The walk in file order put two
/// minutes of pictures out before the first audio frame, past what the links hold, and the run
/// stalled with nothing taken. Each pad puts out what a pushed run does, and the reads jump
/// between the two regions once a window, not once a sample.
#[test]
fn a_far_apart_file_plays_through_a_consumer_that_takes_its_pads_in_time_order() {
    const SECONDS: i64 = 120;
    let file = Arc::new(movie(SECONDS, Layout::Apart));
    let pushed = play(&file, Shape::Holding, false, None);
    assert!(pushed.ended, "pushed ended, took {:?}", counts(&pushed.took));
    assert_eq!(counts(&pushed.took), [3000, 5625], "pushed");
    let pulled = play(&file, Shape::Strict, true, None);
    assert!(pulled.ended, "pulled stalled, took {:?}", counts(&pulled.took));
    assert!(pulled.took.pads == pushed.took.pads, "each pad as pushed");
    let (asks, jumped) = (pulled.asks.len(), jumps(&pulled.asks));
    assert!(jumped <= TURN_JUMPS * SECONDS as usize + 4, "{jumped} jumps in {asks} asks");
    assert!(asks <= 2 * SECONDS as usize + 200, "{asks} asks for {} samples", 3000 + 5625);
}

/// A consumer that holds what it is given until it is the lowest holds a bounded count of
/// buffers whatever the distance between the tracks in the file, and the same count for an
/// interleaved one. In file order it held a whole track, the pictures of a minute or two.
#[test]
fn a_consumer_that_holds_what_it_is_given_holds_a_bounded_count() {
    for (layout, seconds) in [(Layout::Apart, 60), (Layout::Apart, 120), (Layout::Interleaved, 60)]
    {
        let file = Arc::new(movie(seconds, layout));
        let played = play(&file, Shape::Holding, true, None);
        let (held, took) = (played.took.most_held, counts(&played.took));
        assert!(played.ended, "{layout:?} {seconds} s ended, took {took:?}");
        assert_eq!(took[0], seconds as usize * FPS as usize, "{layout:?} {seconds} s");
        assert!(held <= HOLD_BOUND, "{layout:?} {seconds} s held {held} buffers");
    }
}

/// An interleaved file is read as the walk in file order read it, its asks going forward with
/// no jump, the same asks in the same order as before the walk was paced.
#[test]
fn an_interleaved_file_is_asked_as_before() {
    for late_ms in [0, 2_500, 3_500] {
        let file = Arc::new(movie_with(120, Layout::Interleaved, false, (1, late_ms)));
        let played = play(&file, Shape::Strict, true, None);
        assert!(played.ended, "{late_ms} ms late, took {:?}", counts(&played.took));
        let pushed = play(&file, Shape::Holding, false, None);
        assert!(played.took.pads == pushed.took.pads, "{late_ms} ms late, each pad as pushed");
        assert_eq!(jumps(&played.asks), 0, "{late_ms} ms late, {:?}", played.asks);
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for (offset, len) in &played.asks {
            for word in [*offset, u64::from(*len)] {
                hash = (hash ^ word).wrapping_mul(0x0100_0000_01b3);
            }
        }
        let want = (319, 11_015_532_252_891_968_811);
        assert_eq!((played.asks.len(), hash), want, "{late_ms} ms late, as before pacing");
    }
}

/// The bytes of every sample of `file`.
fn sample_bytes(file: &[u8]) -> u64 {
    let reader = profluens_containers::mp4::Mp4Reader::new(file).expect("resolves");
    reader.samples().map(|sample| u64::from(sample.size())).sum()
}

/// An interleaved file one of whose tracks is presented 4 to 9 s after its media time, past
/// what the links carry from 4 s on, is paced. A range then reads no gap that holds a sample
/// read on its own, of any track, so each byte is asked once at every offset, and the reads go
/// back and forth about once per turn of the pace each way.
#[test]
fn a_paced_interleaved_file_reads_each_byte_once() {
    const SECONDS: i64 = 60;
    for late in [0, 1] {
        for step in 0..=40 {
            let late_ms = 4_000 + step * 125;
            let file = Arc::new(movie_with(SECONDS, Layout::Interleaved, false, (late, late_ms)));
            let played = play(&file, Shape::Holding, true, None);
            let what = format!("track {late} {late_ms} ms late");
            assert!(played.ended, "{what}, took {:?}", counts(&played.took));
            let asked: u64 = played.asks.iter().map(|(_, len)| u64::from(*len)).sum();
            assert_eq!(asked, sample_bytes(&file), "{what}, each byte asked once");
            let jumped = jumps(&played.asks);
            assert!(jumped <= TURN_JUMPS * SECONDS as usize + 4, "{what}, {jumped} jumps");
        }
    }
}

/// A seek into the middle of a far-apart file lands in both regions, the pictures from the key
/// before the target and the audio from the target on, each to the end.
#[test]
fn a_seek_into_a_far_apart_file_lands_in_both_regions() {
    const SECONDS: i64 = 120;
    let file = Arc::new(movie(SECONDS, Layout::Apart));
    let whole = play(&file, Shape::Holding, false, None).took;
    let to = 61_000_000_000;
    let played = play(&file, Shape::Strict, true, Some((100, to)));
    assert!(played.ended, "took {:?}", counts(&played.took));
    // the key at 60 s for the pictures, the audio from its frame at the target on
    let key = whole.pads[0].iter().position(|out| out.0 == Some(60_000_000_000)).unwrap();
    let audio = whole.pads[1].iter().position(|out| out.0.unwrap() + 21_333_334 > to).unwrap();
    assert!(played.took.pads[0][..] == whole.pads[0][key..], "pictures from the key on");
    let behind = played.took.pads[1].iter().position(|out| out == &whole.pads[1][audio]);
    let behind = behind.expect("the audio frame at the target");
    assert!(played.took.pads[1][behind..] == whole.pads[1][audio..], "audio from the target on");
    assert!(behind < 3 * DENSEST, "{behind} audio frames before the target");
}

/// A player's sinks of a far-apart file start together. In file order the audio began when
/// every picture was read.
#[test]
fn a_player_of_a_far_apart_file_starts_its_audio_with_its_pictures() {
    let file = Arc::new(movie(60, Layout::Apart));
    let played = play(&file, Shape::Player, true, None);
    let (video, audio) = (played.firsts[0].expect("pictures"), played.firsts[1].expect("audio"));
    let late = audio.0.saturating_sub(video.0) / 1_000_000;
    assert!(late < 200, "the audio began {late} ms behind the pictures");
}

/// A remux of a far-apart file to mp4 comes out interleaved within a bound whatever its length.
/// In file order the muxer held a pool's half of pictures and wrote them, the audio last.
#[test]
fn a_far_apart_file_remuxes_interleaved() {
    for seconds in [60, 120] {
        let file = Arc::new(movie(seconds, Layout::Apart));
        let played = play(&file, Shape::Remux, true, None);
        assert!(played.ended, "{} bytes written", played.written.len());
        let spread = spread_ms(&played.written);
        assert!(spread <= REMUX_SPREAD_MS, "the remux holds {spread} ms of one track ahead");
    }
}

/// Each track of what a muxer wrote, its samples' stamps and bytes.
fn remuxed(written: &[u8]) -> Vec<Vec<(i64, Vec<u8>)>> {
    let reader = profluens_containers::mp4::Mp4Reader::new(written).expect("the remux resolves");
    let mut tracks = vec![Vec::new(); reader.tracks().len()];
    for sample in reader.samples() {
        let from = sample.offset() as usize;
        let bytes = written[from..from + sample.size() as usize].to_vec();
        tracks[sample.track()].push((sample.pts(), bytes));
    }
    tracks
}

/// Plays `file` pulled into a consumer that holds what it took until its other pad is fed, a
/// `shape` of it on each pool of `sweep` slots, 0 the default 64. Each run ends as on a large
/// pool, and the demuxer's pool grows by no more than three quarters of its slots, what its
/// ranges and windows may hold.
fn small_pools(file: &Arc<Vec<u8>>, shape: Shape, sweep: &[u32]) {
    let large = Some((64 << 10, 1024, 32 << 20));
    let pool = |slots: u32| (slots != 0).then_some((128 << 10, slots, u64::from(slots) << 17));
    let whole = play_on(file, (shape, true, None), large);
    assert!(whole.ended, "a large pool ends");
    let what = if shape == Shape::Remux { "remux" } else { "holder" };
    for slots in sweep.iter().copied() {
        let played = play_on(file, (shape, true, None), pool(slots));
        let (took, written) = (counts(&played.took), played.written.len());
        assert!(played.ended, "{what} on {slots} slots took {took:?}, wrote {written}");
        match shape {
            Shape::Remux => assert!(remuxed(&played.written) == remuxed(&whole.written)),
            _ => assert!(played.took.pads == whole.took.pads, "{what} on {slots} slots"),
        }
        let start = if slots == 0 { 64 } else { u64::from(slots) };
        let (bound, grown) = (start + (start - start / 4).max(1), played.pool.max_slots);
        assert!(grown <= bound, "{what} on {slots} slots grew the pool to {grown}");
    }
}

/// The remux sweep, down to a pool of one slot.
const REMUX_SLOTS: [u32; 8] = [0, 1, 2, 4, 8, 16, 32, 128];
/// A holder of every buffer needs a second of pictures and an audio frame at once, the floor of
/// a pushed run too.
const HOLDER_SLOTS: [u32; 4] = [0, 32, 48, 128];

/// A pulled `mp4demux` on a pool of few slots, the default 64 among them, feeds an ordinary
/// interleaved file to `mp4mux` and to a holder of every buffer. The ranges read ahead took up
/// to three quarters of the slots, the consumer the rest, `mp4mux` let go of what it held only
/// with half of them, and the sample both waited for had no slot.
#[test]
fn a_small_pool_feeds_a_consumer_that_holds_what_it_took() {
    let file = Arc::new(movie(60, Layout::Interleaved));
    small_pools(&file, Shape::Remux, &REMUX_SLOTS);
    small_pools(&file, Shape::Holding, &HOLDER_SLOTS);
}

/// A pulled `mkvdemux` on a pool of few slots does as `mp4demux`. Its windows took three of four
/// slots and five of eight, and `mp4mux` held the rest.
#[test]
fn a_small_pool_feeds_a_consumer_of_a_matroska_file() {
    let file = Arc::new(mkv_movie(60));
    small_pools(&file, Shape::Remux, &REMUX_SLOTS);
    small_pools(&file, Shape::Holding, &HOLDER_SLOTS);
}

/// The walk of a far-apart file read by ranges keeps its pictures and audio within the pacing
/// bound and goes from one region to the other once a window. The cues stored ahead of them
/// are taken in their window and hold neither back. Pushed, the walk stays in file order.
#[test]
fn a_paced_walk_keeps_the_tracks_within_its_bound() {
    const SECONDS: i64 = 120;
    let file = movie_with(SECONDS, Layout::Apart, true, (1, 0));
    for paced in [true, false] {
        let mut reader = profluens_containers::mp4::Mp4Reader::new(&file).expect("resolves");
        reader.pace(paced);
        let scales: Vec<u64> =
            reader.tracks().iter().map(|track| u64::from(track.timescale)).collect();
        let (mut last, mut apart, mut cue_ahead, mut walked) = ([0u64; 3], 0, 0, 0);
        let (mut track, mut switches) = (None, 0);
        while let Some((_, sample)) = reader.next_wanted() {
            let at = sample.pts().max(0) as u64 * 1_000_000_000 / scales[sample.track()];
            last[sample.track()] = at;
            apart = apart.max(last[0].abs_diff(last[1]));
            if sample.track() == 2 {
                cue_ahead = cue_ahead.max(at.saturating_sub(last[0].max(last[1])));
            }
            switches += usize::from(track.replace(sample.track()) != Some(sample.track()));
            walked += 1;
        }
        assert_eq!(walked, 3000 + 5625 + 120, "paced {paced}");
        match paced {
            true => {
                // the last taken of the slower track, a sample before its next
                assert!(apart < PACE_BOUND_NS + FRAME_NS, "{apart} ns apart");
                assert!(cue_ahead <= PACE_BOUND_NS, "a cue {cue_ahead} ns ahead");
                assert!(switches <= 3 * TURN_JUMPS * SECONDS as usize + 1, "{switches} switches");
            }
            false => assert_eq!(switches, 3, "file order"),
        }
    }
}

/// What a far-apart file pulled into a [`Rec`] a pad puts out when its audio moves to another
/// sink with the restart the index names for `at_ns`, once a thousand pictures were taken or
/// with `still` once a Key seek there showed its picture. The pictures, the audio before the move
/// and after it, and whether the run ended.
fn moved(file: &Arc<Vec<u8>>, at_ns: u64, still: bool) -> ([Vec<Out>; 3], bool) {
    let clock = MockClock::starting_at(Timestamp::from_secs(1));
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let mut pipeline = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
    pipeline.set_select_all(false);
    let src = pipeline.add(Src { data: Arc::clone(file), asks: Some(Arc::default()), at: 0 });
    let demux = pipeline.add(Mp4Demux::new(file.to_vec()));
    pipeline.set_element_pool_bytes(demux, 64 << 10, 512, 32 << 20);
    pipeline.link(src.src(SrcPad(0)), demux.sink(Mp4Demux::IN)).expect("src -> demux");
    pipeline.preroll().expect("preroll");
    let outs: [Arc<Mutex<Vec<Out>>>; 3] = Default::default();
    let mut sinks = Vec::new();
    for stream in 0..2 {
        let pad = pipeline.select(demux, stream).expect("select");
        let sink = pipeline.add(Rec(Arc::clone(&outs[stream as usize])));
        pipeline.link(demux.src(pad), sink.sink(SinkPad(0))).expect("pad -> sink");
        sinks.push((pad, sink));
    }
    let mut run = pipeline.step(Arc::clone(&shared)).expect("step");
    if still {
        run.control().seek(Timestamp(at_ns), SeekMode::Key).expect("a key seek");
        let taken = || outs[0].lock().unwrap().iter().filter(|out| out.0 == Some(at_ns)).count();
        assert!(!drive(&mut run, &clock, || taken() == 1), "the still ends nothing");
    } else {
        assert!(!drive(&mut run, &clock, || outs[0].lock().unwrap().len() >= 1_000), "moved early");
    }
    let index = pipeline.index(demux).expect("an index");
    let (byte, at) = index.restart_for(1, Timestamp(at_ns)).expect("a restart");
    let (pad, old) = sinks[1];
    pipeline.remove(old, profluens_core::topology::Leave::Cut).expect("remove");
    let sink = pipeline.add(Rec(Arc::clone(&outs[2])));
    pipeline.link(demux.src(pad), sink.sink(SinkPad(0))).expect("pad -> sink");
    pipeline.commit_at(Timestamp(at_ns), &[(src, byte, at), (demux, byte, at)]).expect("commit");
    let ended = drive(&mut run, &clock, || false);
    run.control().stop();
    (outs.map(|out| std::mem::take(&mut *out.lock().unwrap())), ended)
}

/// A far-apart file whose audio moves to another sink with a restart, the walk paced, puts out
/// every picture once as pushed, and the moved audio from its restart on, as pushed.
#[test]
fn a_track_moved_with_a_restart_in_a_far_apart_file_restarts_alone() {
    let file = Arc::new(movie(120, Layout::Apart));
    let whole = play(&file, Shape::Holding, false, None).took;
    let at_ns = 30_000_000_000;
    let ([video, before, after], ended) = moved(&file, at_ns, false);
    assert!(ended, "took {} pictures, {} audio frames after", video.len(), after.len());
    assert!(
        video == whole.pads[0],
        "every picture once, {} of {}",
        video.len(),
        whole.pads[0].len()
    );
    assert!(before[..] == whole.pads[1][..before.len()], "the audio before the move as pushed");
    let from = whole.pads[1].iter().position(|out| Some(out) == after.first());
    let from = from.expect("the moved audio is the file's");
    assert!(after[..] == whole.pads[1][from..], "the moved audio from its restart to the end");
    let first = whole.pads[1][from].0.unwrap_or(0);
    assert!(first <= at_ns && first + 1_000_000_000 > at_ns, "the restart at {first} ns");
}

/// Audio that moves to another sink with a restart after a Key seek plays from there, and the
/// pictures go on behind the one the seek showed. No seek follows that would end the still.
#[test]
fn a_track_moved_with_a_restart_ends_the_still_of_a_key_seek() {
    let file = Arc::new(movie(60, Layout::Interleaved));
    let whole = play(&file, Shape::Holding, false, None).took;
    let at_ns = 30_000_000_000;
    let ([video, before, after], ended) = moved(&file, at_ns, true);
    assert!(ended, "took {} pictures, {} audio frames after", video.len(), after.len());
    assert_eq!(before, [], "a still has no audio");
    let from = |pad: usize, first: Option<&Out>| {
        whole.pads[pad].iter().position(|out| Some(out) == first).expect("one of the file's")
    };
    assert!(video[..] == whole.pads[0][from(0, video.first())..], "every picture from the key on");
    assert!(after[..] == whole.pads[1][from(1, after.first())..], "the audio to its end");
}

/// [`movie`] in fragments of a second, the pictures then the audio, with a text track that is off.
fn fragmented_with_text(seconds: i64, pics: i64, picture: u32) -> Vec<u8> {
    fragmented_in_order(seconds, pics, picture, 100, [0, 1])
}

/// [`fragmented_with_text`] with the tracks of a fragment stored in `order`.
fn fragmented_in_order(
    seconds: i64,
    pics: i64,
    picture: u32,
    sound: u32,
    order: [usize; 2],
) -> Vec<u8> {
    let text = writer::video_head(3, Entry::Tx3g, 0, 0);
    let heads = [
        writer::video_head(1, Entry::Avc(AVCC.to_vec()), 128, 96),
        writer::audio_head(2, Entry::Aac(vec![0x11, 0x90]), RATE as u32, 2),
        writer::TrackHead { handler: writer::Handler::Text, timescale: 1000, ..text },
    ];
    let mut file = Vec::new();
    writer::ftyp(&mut file, true);
    let tracks: Vec<TrackMoov<'_>> = heads
        .iter()
        .map(|head| TrackMoov {
            head,
            edit: Default::default(),
            table: None,
            dts: &[],
            media_duration: 0,
        })
        .collect();
    writer::moov(&mut file, &tracks, true);
    for second in 0..seconds * FPS / pics {
        let part = |track: usize| match track {
            0 => second * pics..(second + 1) * pics,
            _ => {
                second * pics * RATE / FPS / AUDIO_TICKS
                    ..(second + 1) * pics * RATE / FPS / AUDIO_TICKS
            }
        };
        let mut data = Vec::new();
        let (mut sizes, mut syncs, mut hints) = (vec![], vec![], vec![]);
        for track in order {
            let (mut size_of, mut sync_of, mut hint_of) = (vec![], vec![], vec![]);
            for number in part(track) {
                let key = number % pics == 0;
                let size = if track == 0 { picture + (number % 7) as u32 } else { sound };
                let from = data.len();
                data.extend((0..size).map(|at| 1 + ((number as u32 * 7 + at) % 255) as u8));
                if track == 0 {
                    data[from..from + 4].copy_from_slice(&(size - 4).to_be_bytes());
                    data[from + 4] = if key { 0x65 } else { 0x41 };
                }
                size_of.push(size);
                sync_of.push(track != 0 || key);
                hint_of.push(if track == 0 { FRAME_TICKS } else { AUDIO_TICKS } as u32);
            }
            sizes.push(size_of);
            syncs.push(sync_of);
            hints.push(hint_of);
        }
        let zeros = vec![0i64; 400];
        let runs: Vec<writer::Run<'_>> = (0..2)
            .map(|at| (at, order[at]))
            .map(|(at, track)| writer::Run {
                track: track as u32 + 1,
                base_dts: (part(track).start * if track == 0 { FRAME_TICKS } else { AUDIO_TICKS })
                    as u64,
                sizes: &sizes[at],
                durations: &hints[at],
                cts: &zeros[..sizes[at].len()],
                sync: &syncs[at],
            })
            .collect();
        writer::moof(&mut file, second as u32 + 1, &runs);
        file.extend(data);
    }
    file
}

/// A fragmented movie with a text track, off, ends through `mp4mux` on a pool of few slots and
/// through a holder of every buffer on the default one, as it does pushed.
#[test]
fn a_small_pool_feeds_a_consumer_of_a_fragmented_movie_with_text() {
    let small = |slots: u32| Some((128 << 10, slots, u64::from(slots) << 17));
    let seconds = Arc::new(fragmented_with_text(60, FPS, 300));
    let longer = Arc::new(fragmented_with_text(60, 60, 300));
    let wide = Arc::new(fragmented_with_text(24, FPS, 20_000));
    let mut stalled = Vec::new();
    for (what, file, shape, pool) in [
        ("mp4mux on 1 slot", &seconds, Shape::Remux, small(1)),
        ("mp4mux on 2 slots", &seconds, Shape::Remux, small(2)),
        ("mkvmux on 1 slot", &seconds, Shape::RemuxMkv, small(1)),
        ("mkvmux on 2 slots", &seconds, Shape::RemuxMkv, small(2)),
        (
            "mkvmux on 16 slots of 1 MiB, 20 KB pictures",
            &wide,
            Shape::RemuxMkv,
            Some((64 << 10, 16, 1 << 20)),
        ),
        ("mkvmux on 4 slots", &seconds, Shape::RemuxMkv, small(4)),
        ("mkvmux on the default, 60 pictures", &longer, Shape::RemuxMkv, None),
        ("mp4mux on the default, 60 pictures", &longer, Shape::Remux, None),
        ("a holder on the default, 60 pictures", &longer, Shape::Holding, None),
    ] {
        let pushed = play_on(file, (shape, false, None), pool).ended;
        assert!(pushed, "{what} pushed");
        if !play_on(file, (shape, true, None), pool).ended {
            stalled.push(what);
        }
    }
    assert!(stalled.is_empty(), "stalled where the source offers ranges, {stalled:#?}");
}

/// The consumer holds samples that are views of the demuxer's windows, each keeps a slot. A pushed
/// run keeps those in the source's pool and ends.
#[test]
fn views_of_windows_held_by_the_consumer_do_not_dry_the_pool() {
    let wide = Arc::new(fragmented_in_order(12, 50, 9_000, 100, [0, 1]));
    let ahead = Arc::new(fragmented_in_order(12, 25, 3_000, 100, [1, 0]));
    let mut stalled = Vec::new();
    for (what, file, shape, slot, slots) in [
        ("mkvmux on 32 slots of 16 KiB", &wide, Shape::RemuxMkv, 16 << 10, 32),
        ("mkvmux on 8 slots of 64 KiB", &wide, Shape::RemuxMkv, 64 << 10, 8),
        ("a holder on 3 slots of 64 KiB, audio first", &ahead, Shape::Holding, 64 << 10, 3),
    ] {
        let pool = Some((slot, slots, 32 << 20));
        assert!(play_on(file, (shape, false, None), pool).ended, "{what} pushed");
        if !play_on(file, (shape, true, None), pool).ended {
            stalled.push(what);
        }
    }
    assert!(stalled.is_empty(), "stalled where the source offers ranges, {stalled:#?}");
}

/// Pictures of more than a slot, on a pool whose bytes run out before its slots do.
#[test]
fn a_pool_grown_for_its_windows_still_looks_short_to_a_muxer() {
    let film = Arc::new(fragmented_in_order(12, 25, 20_000, 300, [0, 1]));
    let pool = Some((16 << 10, 4, 64 << 10));
    assert!(play_on(&film, (Shape::Remux, false, None), pool).ended, "pushed");
    assert!(play_on(&film, (Shape::Remux, true, None), pool).ended, "pulled");
}

/// The default pool has bytes enough for these pictures, the muxer writes the same file as beside
/// one of eight times the bytes.
#[test]
fn a_muxer_beside_the_default_pool_writes_no_earlier_than_beside_a_wide_one() {
    let film = Arc::new(fragmented_in_order(6, 25, 200_000, 300, [0, 1]));
    for pulled in [false, true] {
        let written = |pool| play_on(&film, (Shape::RemuxMkv, pulled, None), pool).written;
        let same = written(None) == written(Some((128 << 10, 64, 64 << 20)));
        assert!(same, "pulled {pulled}");
    }
}

/// More than a quarter of the pool's bytes is free and the next picture does not fit it. The sound
/// is stored first, so the muxer has its header.
#[test]
fn a_pool_with_no_bytes_for_the_next_picture_looks_short_to_a_muxer() {
    let mut stalled = Vec::new();
    for (picture, slots) in [(38_000, 7), (50_000, 10), (60_000, 11), (70_000, 14)] {
        let film = Arc::new(fragmented_in_order(6, 25, picture, 300, [1, 0]));
        let pool = Some((16 << 10, slots, u64::from(slots) << 14));
        for (what, shape) in [("mp4mux", Shape::Remux), ("mkvmux", Shape::RemuxMkv)] {
            for pulled in [false, true] {
                if !play_on(&film, (shape, pulled, None), pool).ended {
                    stalled.push((what, picture, slots, pulled));
                }
            }
        }
    }
    assert!(stalled.is_empty(), "{stalled:#?}");
}
