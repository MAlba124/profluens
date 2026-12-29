//! What a Matroska muxer holds keeps its upstream's slots, in the interleave queues of
//! `mkvmuxn` and in the open Cluster of both muxers. A pool too small for that hold sent nothing
//! more and the run hung. Stepped on a mock clock so a timed way out shows in the elapsed time.

#![cfg(all(feature = "mkv_demux", feature = "mkv_mux"))]
// Test fixtures allocate freely.
#![allow(clippy::disallowed_methods)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use profluens_containers::mkv::mux_multi::{self, WAIT_NS, short_free};
use profluens_containers::mkv::{MatroskaReader, MkvMux};
use profluens_core::batch::Inputs;
use profluens_core::buffer::{Buffer, BufferFlags};
use profluens_core::clock::{Clock, MockClock};
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::format::{ConstraintDesc, FieldDesc, OfferDesc, ValueDesc};
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::memory::Pool;
use profluens_core::pipeline::Pipeline;
use profluens_core::time::Timestamp;

static FIELDS: [FieldDesc; 4] = [
    FieldDesc { field: "width", allowed: ConstraintDesc::Any, preferred: None },
    FieldDesc { field: "height", allowed: ConstraintDesc::Any, preferred: None },
    FieldDesc { field: "rate", allowed: ConstraintDesc::Any, preferred: None },
    FieldDesc { field: "channels", allowed: ConstraintDesc::Any, preferred: None },
];
static SRC_OFFERS: [OfferDesc; 3] = [
    OfferDesc { family: "h264/avcc", fields: &FIELDS },
    OfferDesc { family: "h264/annexb", fields: &FIELDS },
    OfferDesc { family: "aac", fields: &FIELDS },
];
static ONE_PAD: [PadDesc; 1] = [PadDesc { name: "src_0", offers: &SRC_OFFERS }];
static MORE_PADS: [PadDesc; 8] = [const { PadDesc { name: "src", offers: &SRC_OFFERS } }; 8];

const fn src_desc(name: &'static str, srcs: &'static [PadDesc]) -> ElementDesc {
    ElementDesc {
        name,
        sinks: &[],
        srcs,
        props: &[],
        sched: SchedHint::Active,
        inputs: InputPolicy::None,
        latency: LatencyDesc::NONE,
        make_default: None,
        io: false,
        couplings: &[],
    }
}

static SRC_DESC: ElementDesc = src_desc("tracksrc", &ONE_PAD);
static DEMUX_DESC: ElementDesc = src_desc("pusheddemux", &MORE_PADS);

/// The slot of each source's pool, a frame past it takes its bytes of the budget.
const SLOT: usize = 8192;

#[derive(Clone)]
struct Frame {
    pts: u64,
    key: bool,
    bytes: Vec<u8>,
}

type Fields = Vec<(&'static str, ValueDesc)>;

struct Track {
    family: &'static str,
    fields: Fields,
    head: Vec<u8>,
}

/// Sends each pad's head, then `script` one frame a pass, all on its one pool unless `pictures`
/// says otherwise. Two pads or more are a pushed demuxer. A dry pool wakes it only when a slot
/// comes back.
struct Src {
    tracks: Vec<Track>,
    script: Vec<(usize, Frame)>,
    at: usize,
    heads: usize,
    /// Frames sent ahead of every head past the first pad's.
    late_heads: usize,
    /// Frame `.0` waits for the flag, looked at each ms, as a live sparse track.
    stall: Option<(usize, Arc<AtomicBool>)>,
    done: Option<Arc<AtomicBool>>,
    /// Working slots taken before each frame and let go once it is out, as an encoder's own.
    keep: usize,
    kept: Vec<Buffer>,
    pictures: Pictures,
    /// Unbounded, for the pictures not of the source's own.
    apart: Pool,
    /// Sends each frame no sooner than its stamp at this many times real time.
    rate: Option<u64>,
    /// Holds paced frames until a multiple of this, ns, as a network hands them over.
    burst: u64,
}

impl Src {
    fn new(tracks: Vec<Track>, script: Vec<(usize, Frame)>) -> Self {
        Self {
            tracks,
            script,
            at: 0,
            heads: 0,
            late_heads: 0,
            stall: None,
            done: None,
            keep: 0,
            kept: Vec::new(),
            pictures: Pictures::Own,
            apart: Pool::new(SLOT),
            rate: None,
            burst: 1,
        }
    }

    fn emit(ctx: &mut Ctx, pad: usize, bytes: &[u8], frame: Option<&Frame>) -> bool {
        let taken = match bytes.len() > SLOT {
            true => ctx.try_alloc_sized(bytes.len()).expect("a frame within the budget"),
            false => ctx.try_alloc(),
        };
        let Some(mut buf) = taken else {
            return false;
        };
        buf.memory.as_mut_full()[..bytes.len()].copy_from_slice(bytes);
        buf.memory.set_len(bytes.len());
        if let Some(frame) = frame {
            buf.pts = Timestamp::from_nanos(frame.pts);
            buf.flags = if frame.key { BufferFlags::KEYFRAME } else { BufferFlags::DELTA };
        }
        ctx.out(SrcPad(pad as u32)).push(buf);
        true
    }
}

impl Element for Src {
    fn desc(&self) -> &'static ElementDesc {
        if self.tracks.len() == 1 { &SRC_DESC } else { &DEMUX_DESC }
    }
    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        for (pad, track) in self.tracks.iter().enumerate() {
            ctx.announce_format(SrcPad(pad as u32), track.family, &track.fields);
        }
        Ok(())
    }
    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        while self.heads < self.tracks.len() && (self.heads == 0 || self.at >= self.late_heads) {
            let head = self.tracks[self.heads].head.clone();
            if !Self::emit(ctx, self.heads, &head, None) {
                return Ok(Flow::Ok);
            }
            self.heads += 1;
        }
        if self.at >= self.script.len() {
            self.kept.clear();
            if let Some(done) = &self.done {
                done.store(true, Ordering::Release);
            }
            return Ok(Flow::Eos);
        }
        if let Some((index, flag)) = &self.stall
            && self.at == *index
            && !flag.load(Ordering::Acquire)
        {
            ctx.wake_within(Duration::from_millis(1));
            return Ok(Flow::Ok);
        }
        while self.kept.len() < self.keep {
            let Some(buf) = ctx.try_alloc() else {
                return Ok(Flow::Ok);
            };
            self.kept.push(buf);
        }
        let (pad, frame) = self.script[self.at].clone();
        let due = self.rate.map_or(0, |rate| (frame.pts / rate).next_multiple_of(self.burst));
        let now = ctx.steady();
        if now < due {
            ctx.wake_within(Duration::from_nanos(due - now));
            return Ok(Flow::Ok);
        }
        let apart = match self.pictures {
            Pictures::Own => false,
            Pictures::Apart => pad == 0,
            Pictures::Mixed => pad == 0 && self.at % 2 == 0,
        };
        if apart {
            let memory = self.apart.try_acquire_sized(frame.bytes.len());
            let mut memory = memory.expect("a size it serves").expect("an unbounded pool");
            memory.as_mut_full()[..frame.bytes.len()].copy_from_slice(&frame.bytes);
            memory.set_len(frame.bytes.len());
            let mut buf = ctx.buffer_of(memory);
            buf.pts = Timestamp::from_nanos(frame.pts);
            buf.flags = if frame.key { BufferFlags::KEYFRAME } else { BufferFlags::DELTA };
            ctx.out(SrcPad(0)).push(buf);
            self.at += 1;
            return Ok(Flow::Ok);
        }
        if Self::emit(ctx, pad, &frame.bytes, Some(&frame)) {
            self.kept.clear();
            self.at += 1;
        }
        Ok(Flow::Ok)
    }
}

static WILD: [OfferDesc; 1] = [OfferDesc::wildcard()];
static HOLD_SINKS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &WILD }];
static HOLD_SRCS: [PadDesc; 1] = [PadDesc { name: "src", offers: &WILD }];
static HOLD_DESC: ElementDesc = ElementDesc {
    name: "hold",
    sinks: &HOLD_SINKS,
    srcs: &HOLD_SRCS,
    props: &[],
    sched: SchedHint::Active,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: None,
    io: false,
    couplings: &[],
};

/// A queue that sends in batches of `depth`, so slots go out where the mux cannot see them. A
/// codec head at its front goes at once, the mux writes no header without it.
struct Hold {
    depth: usize,
    held: std::collections::VecDeque<Buffer>,
}

impl Element for Hold {
    fn desc(&self) -> &'static ElementDesc {
        &HOLD_DESC
    }
    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(buf) = inputs.pop() {
            match self.held.is_empty() && buf.pts.nanos().is_none() {
                true => ctx.out(SrcPad(0)).push(buf),
                false => self.held.push_back(buf),
            }
        }
        if self.held.len() >= self.depth {
            while let Some(buf) = self.held.pop_front() {
                ctx.out(SrcPad(0)).push(buf);
            }
        }
        Ok(Flow::Ok)
    }
    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        match event {
            Event::FormatChange(format) => ctx.forward_format(SrcPad(0), format.clone()),
            Event::Eos => {
                while let Some(buf) = self.held.pop_front() {
                    ctx.out(SrcPad(0)).push(buf);
                }
            }
            Event::Gap { .. } => ctx.push_event(SrcPad(0), event.clone()),
            _ => {}
        }
        Ok(())
    }
}

static SINK_OFFERS: [OfferDesc; 1] = [OfferDesc::any("bytes")];
static SINK_PADS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &SINK_OFFERS }];
static SINK_DESC: ElementDesc = ElementDesc {
    name: "collect",
    sinks: &SINK_PADS,
    srcs: &[],
    props: &[],
    sched: SchedHint::Active,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: None,
    io: false,
    couplings: &[],
};

struct Collect {
    bytes: Arc<Mutex<Vec<u8>>>,
}

impl Element for Collect {
    fn desc(&self) -> &'static ElementDesc {
        &SINK_DESC
    }
    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let mut file = self.bytes.lock().unwrap();
        while let Some(buf) = inputs.pop() {
            file.extend_from_slice(buf.memory.data());
        }
        Ok(Flow::Ok)
    }
    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if let Event::Patch { offset, data } = event {
            let mut file = self.bytes.lock().unwrap();
            let at = *offset as usize;
            file[at..at + data.len()].copy_from_slice(data.data());
        }
        Ok(())
    }
}

/// One source, its pool's slots and the depth of a [`Hold`] behind each of its pads, 0 for none.
struct Feed {
    src: Src,
    slots: u32,
    hold: usize,
}

/// What a stepped run gave. `ended` is false when the run stalled or the budget ran out.
struct Stepped {
    file: Vec<u8>,
    ended: bool,
    passes: usize,
    /// Mock clock ns from start to end, what any timed wait shows in.
    elapsed: u64,
    /// The most buffers out of each source's pool at once.
    peak: Vec<u64>,
}

/// Runs `feeds` into `mux`, their pads on its sink pads in order, one pass at a time on a mock
/// clock for at most `budget` passes. `downstream_first` passes the last ready group, so the mux
/// looks after each buffer, else the first, so a source runs until it blocks.
fn run_stepped(
    feeds: Vec<Feed>,
    mux: Box<dyn Element>,
    budget: usize,
    downstream_first: bool,
) -> Stepped {
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let mut pipeline = Pipeline::new();
    let muxer = pipeline.add_boxed(mux);
    let sink = pipeline.add(Collect { bytes: Arc::clone(&bytes) });
    let (mut sources, mut lane) = (Vec::new(), 0u32);
    for feed in feeds {
        let pads = feed.src.tracks.len() as u32;
        let source = pipeline.add(feed.src);
        pipeline.set_element_pool(source, SLOT, feed.slots);
        for pad in 0..pads {
            let into = muxer.sink(SinkPad(lane));
            lane += 1;
            if feed.hold == 0 {
                pipeline.link(source.src(SrcPad(pad)), into).expect("src -> mux");
                continue;
            }
            let hold = pipeline.add(Hold { depth: feed.hold, held: Default::default() });
            pipeline.link(source.src(SrcPad(pad)), hold.sink(SinkPad(0))).expect("src -> hold");
            pipeline.link(hold.src(SrcPad(0)), into).expect("hold -> mux");
        }
        sources.push(source);
    }
    pipeline.link(muxer.src(SrcPad(0)), sink.sink(SinkPad(0))).expect("mux -> sink");
    let clock = MockClock::new();
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let tap = pipeline.tap_handle();
    let mut run = pipeline.step(shared).expect("step");
    let (mut peak, mut passes) = (vec![0u64; sources.len()], 0usize);
    while passes < budget && !run.running().is_empty() {
        run.service();
        let mut ready = (0..run.groups()).filter(|group| run.ready(*group));
        let next = if downstream_first { ready.next_back() } else { ready.next() };
        if let Some(group) = next {
            run.pass(group).expect("pass");
            passes += 1;
            for (most, source) in peak.iter_mut().zip(&sources) {
                let out = tap.pool_of(*source).map_or(0, |stats| stats.outstanding);
                *most = (*most).max(out);
            }
            continue;
        }
        let Some(due) = run.next_deadline() else { break };
        clock.advance(Timestamp(due.0.saturating_sub(clock.now().0).max(1)));
    }
    let ended = run.running().is_empty();
    if ended {
        run.finish().expect("the run ends clean");
    }
    let file = bytes.lock().unwrap().clone();
    Stepped { file, ended, passes, elapsed: clock.now().0, peak }
}

fn avcc_record() -> Vec<u8> {
    let sps = [0x67u8, 0x42, 0xC0, 0x1E, 0xD9];
    let pps = [0x68u8, 0xCB, 0x83, 0xCB, 0x20];
    let mut record = vec![1u8, 0x42, 0xC0, 0x1E, 0xFF, 0xE1];
    record.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    record.extend_from_slice(&sps);
    record.push(1);
    record.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    record.extend_from_slice(&pps);
    record
}

/// 125 length prefixed pictures at 25 fps, a keyframe each second.
fn pictures() -> Vec<Frame> {
    (0..125usize)
        .map(|index| {
            let key = index % 25 == 0;
            let mut body = vec![if key { 0x65u8 } else { 0x41 }];
            body.extend((0..60 + index % 40).map(|at| (at * 7 + index) as u8 | 1));
            let bytes = [&(body.len() as u32).to_be_bytes()[..], &body].concat();
            Frame { pts: index as u64 * 40_000_000, key, bytes }
        })
        .collect()
}

/// AAC frames of 1024 samples at 48 kHz, 47 a second.
fn sounds(count: usize) -> Vec<Frame> {
    (0..count)
        .map(|index| Frame {
            pts: index as u64 * 1024 * 1_000_000_000 / 48_000,
            key: true,
            bytes: vec![0x21, index as u8, 0x5A, 0xA5, (index >> 8) as u8],
        })
        .collect()
}

fn video_track() -> Track {
    let fields = vec![("width", ValueDesc::Int(320)), ("height", ValueDesc::Int(240))];
    Track { family: "h264/avcc", fields, head: avcc_record() }
}

/// In-band sets, then `frames` behind start codes. Every keyframe and every third picture has a
/// 3 byte code, which the mux copies, the rest 4 byte codes it rewrites in place.
fn annexb(frames: &[Frame]) -> (Track, Vec<Frame>) {
    let record = "0142c00affe100176742c00ad9020db0110000030001000003001e0f12264801000568cb83cb20";
    let record: Vec<u8> = (0..record.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&record[at..at + 2], 16).unwrap())
        .collect();
    let head = profluens_codec_parsers::record::nal_head_from_config(&record, false).unwrap().0;
    let fields = vec![("width", ValueDesc::Int(128)), ("height", ValueDesc::Int(96))];
    let coded = frames.iter().enumerate().map(|(index, frame)| {
        let code: &[u8] = if frame.key || index % 3 == 0 { &[0, 0, 1] } else { &[0, 0, 0, 1] };
        Frame { bytes: [code, &frame.bytes[4..]].concat(), ..frame.clone() }
    });
    (Track { family: "h264/annexb", fields, head }, coded.collect())
}

fn audio_track() -> Track {
    let fields = vec![("rate", ValueDesc::Int(48_000)), ("channels", ValueDesc::Int(2))];
    Track { family: "aac", fields, head: vec![0x11, 0x90] }
}

fn one_track(track: Track, frames: Vec<Frame>) -> Src {
    Src::new(vec![track], frames.into_iter().map(|frame| (0, frame)).collect())
}

#[derive(Clone, Copy, Debug)]
enum Lanes {
    /// `mkvmux`, one picture track.
    Video,
    Audio,
    VideoAudio,
    /// Audio that stops after its first frame until the pictures end, as a live sparse track.
    VideoSparse,
    /// One pushed demuxer on one pool, the file stored a second of each track at a time.
    Interleaved,
    /// As `Interleaved` with Annex B pictures, some copied by the mux and some kept in place,
    /// each second's pictures first. Their sets alone build no track, so audio before the first
    /// picture would wait for the header, a hold the mux cannot write out.
    AnnexB,
}

/// What sits between each source's pool and the mux, past the mux's own hold.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Between {
    Nothing,
    /// The source takes a quarter of its pool to make each frame.
    Keeps,
    /// A queue sends in batches of a quarter of the pool.
    Queue,
}

/// Each track's frames as read back, bytes, ns and the key flag.
type Tracks = Vec<Vec<(Vec<u8>, u64, bool)>>;

/// The feeds of `lanes` on pools of `slots`, and each track's frame bytes in order.
fn lane_feeds(lanes: Lanes, slots: u32, between: Between) -> (Vec<Feed>, Vec<Vec<Vec<u8>>>) {
    let quarter = slots as usize / 4;
    let feed = |mut src: Src| {
        if between == Between::Keeps {
            src.keep = quarter;
        }
        // A quarter across the source's pads, the most kept out of the mux's sight.
        let hold = if between == Between::Queue { quarter / src.tracks.len() } else { 0 };
        Feed { src, slots, hold }
    };
    let bytes = |frames: &[Frame]| frames.iter().map(|frame| frame.bytes.clone()).collect();
    let (video, audio) = (pictures(), sounds(188));
    match lanes {
        Lanes::Video => (vec![feed(one_track(video_track(), video.clone()))], vec![bytes(&video)]),
        Lanes::Audio => (vec![feed(one_track(audio_track(), audio.clone()))], vec![bytes(&audio)]),
        Lanes::VideoAudio => (
            vec![
                feed(one_track(video_track(), video.clone())),
                feed(one_track(audio_track(), audio.clone())),
            ],
            vec![bytes(&video), bytes(&audio)],
        ),
        Lanes::VideoSparse => {
            let done = Arc::new(AtomicBool::new(false));
            let mut pictures = one_track(video_track(), video.clone());
            pictures.done = Some(Arc::clone(&done));
            let sparse: Vec<Frame> = [1_000u64, 4_800]
                .iter()
                .zip(sounds(2))
                .map(|(ms, frame)| Frame { pts: ms * 1_000_000, ..frame })
                .collect();
            let mut late = one_track(audio_track(), sparse.clone());
            late.stall = Some((1, done));
            (vec![feed(pictures), feed(late)], vec![bytes(&video), bytes(&sparse)])
        }
        Lanes::Interleaved | Lanes::AnnexB => {
            let (track, sent) = match lanes {
                Lanes::AnnexB => annexb(&video),
                _ => (video_track(), video.clone()),
            };
            let mut script = Vec::new();
            for second in 0..5u64 {
                let within = |frame: &&Frame| frame.pts / 1_000_000_000 == second;
                let sound = audio.iter().filter(within).map(|frame| (1, frame.clone()));
                let pictures = sent.iter().filter(within).map(|frame| (0, frame.clone()));
                match lanes {
                    Lanes::AnnexB => script.extend(pictures.chain(sound)),
                    _ => script.extend(sound.chain(pictures)),
                }
            }
            let src = Src::new(vec![track, audio_track()], script);
            (vec![feed(src)], vec![bytes(&video), bytes(&audio)])
        }
    }
}

fn read_tracks(file: &[u8], tracks: usize) -> Tracks {
    let mut reader = MatroskaReader::new();
    reader.push(file).expect("the output parses as Matroska");
    let mut got = vec![Vec::new(); tracks];
    while let Some(frame) = reader.next_frame() {
        let track = frame.track_number as usize - 1;
        got[track].push((frame.data, frame.pts_ns, frame.keyframe));
    }
    got
}

fn mux_of(lanes: Lanes) -> Box<dyn Element> {
    match lanes {
        Lanes::Video => Box::new(MkvMux::from_caps()),
        Lanes::Audio => Box::new(MkvMux::multi(1)),
        _ => Box::new(MkvMux::multi(2)),
    }
}

/// `mkvmuxn` waits on an open pad with nothing queued while it holds under 48 frames and 4 MiB
/// and leads it by a second or less, and both muxers hold an open Cluster's frames until 32.
/// Each holds its upstream's slots, so a pool too small for that wait sent nothing more and the
/// run hung. A pool held from that runs short gets its slots back at once, by a copy or a write, so
/// every pool size ends with no timed wait, also with slots kept out of the mux's sight, and a
/// pool the hold never makes short gives the same bytes as a large one.
#[test]
fn a_pool_smaller_than_the_hold_never_stalls_mkvmux() {
    const SLOTS: [u32; 16] = [1, 2, 4, 8, 16, 24, 31, 32, 47, 48, 49, 64, 96, 128, 192, 256];
    let rows = [
        Lanes::Video,
        Lanes::Audio,
        Lanes::VideoAudio,
        Lanes::VideoSparse,
        Lanes::Interleaved,
        Lanes::AnnexB,
    ];
    let mut failures = Vec::new();
    for lanes in rows {
        let want = lane_feeds(lanes, 1024, Between::Nothing).1;
        let packets: usize = want.iter().map(Vec::len).sum();
        let budget = 128 * packets;
        // A pass of the sources per packet, a ms each at the most. While the sparse lane is
        // alive the pictures that lead it by more than `LEAD_NS` wait in their link, by design
        // up to `STALL_NS` and on any pool, its link's depth and not the pool stops them.
        let stalled = if matches!(lanes, Lanes::VideoSparse) { mux_multi::STALL_NS } else { 0 };
        let paced = packets as u64 * 1_000_000 + stalled;
        for downstream_first in [false, true] {
            let feeds = lane_feeds(lanes, 1024, Between::Nothing).0;
            let reference = run_stepped(feeds, mux_of(lanes), budget, downstream_first);
            assert!(reference.ended, "{lanes:?}: the reference stalled");
            let expected = read_tracks(&reference.file, want.len());
            for (track, (got, bytes)) in expected.iter().zip(&want).enumerate() {
                let got: Vec<&Vec<u8>> = got.iter().map(|frame| &frame.0).collect();
                assert_eq!(got.len(), bytes.len(), "{lanes:?}: track {track} of the reference");
                assert!(got.iter().zip(bytes).all(|(got, sent)| *got == sent), "{lanes:?}");
            }
            let reference_peak = reference.peak.iter().copied().max().unwrap_or(0);
            let mut same = 0;
            for between in [Between::Nothing, Between::Keeps, Between::Queue] {
                for slots in SLOTS {
                    let feeds = lane_feeds(lanes, slots, between).0;
                    let run = run_stepped(feeds, mux_of(lanes), budget, downstream_first);
                    let at = format!(
                        "{lanes:?}, {between:?}, {slots} slots, downstream first {downstream_first}"
                    );
                    if !run.ended {
                        failures.push(format!(
                            "{at}: stalled after {} passes, {:?} out, {} ns",
                            run.passes, run.peak, run.elapsed
                        ));
                        continue;
                    }
                    if run.elapsed > reference.elapsed + paced {
                        failures.push(format!(
                            "{at}: {} ns on the clock, the reference took {}",
                            run.elapsed, reference.elapsed
                        ));
                    }
                    let got = read_tracks(&run.file, want.len());
                    for (track, (got, expected)) in got.iter().zip(&expected).enumerate() {
                        assert_eq!(got.len(), expected.len(), "{at}: track {track} frames");
                        for (index, (got, expected)) in got.iter().zip(expected).enumerate() {
                            assert!(got == expected, "{at}: track {track} frame {index}");
                        }
                    }
                    // The default pool runs short under the demuxer's second of audio, so the mux
                    // closes Clusters early where it once wrote the large pool's bytes.
                    let default = between == Between::Nothing && slots == 64;
                    if matches!(lanes, Lanes::Interleaved) && default {
                        assert!(run.file != reference.file, "{at}: the default pool cuts early");
                    }
                    let roomy = reference_peak < u64::from(slots) - short_free(u64::from(slots));
                    if between == Between::Nothing && roomy {
                        assert!(run.file == reference.file, "{at}: bytes differ from a large pool");
                        same += 1;
                    }
                }
            }
            if same == 0 {
                failures.push(format!(
                    "{lanes:?}, downstream first {downstream_first}: no roomy pool, {:?} out at 1024",
                    reference.peak
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{} runs failed\n{}", failures.len(), failures.join("\n"));
}

/// Which pool a pushed demuxer's pictures reach the mux from. Its sound comes from its own.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Pictures {
    Own,
    /// All from another, as past an encoder.
    Apart,
    /// Every other one, as views of the file beside copies.
    Mixed,
}

/// Each track's frames `chunk_ms` at a time, as a file stores them. Track 0 is the pictures.
fn stored(tracks: &[Vec<Frame>], chunk_ms: u64, sound_first: bool) -> Vec<(usize, Frame)> {
    let mut script: Vec<_> = tracks
        .iter()
        .enumerate()
        .flat_map(|(pad, frames)| frames.iter().map(move |frame| (pad, frame.clone())))
        .collect();
    script.sort_by_key(|(pad, frame)| {
        (frame.pts / 1_000_000 / chunk_ms, (*pad == 0) == sound_first, *pad)
    });
    script
}

/// Each track's frames in the file, how far sound was stored ahead of an earlier keyframe, which a
/// seek to it misses, and behind a later picture, ns.
fn placed(file: &[u8], tracks: usize) -> (Vec<usize>, u64, u64) {
    let mut reader = MatroskaReader::new();
    reader.push(file).expect("the output parses as Matroska");
    let (mut counts, mut picture, mut sound) = (vec![0; tracks], 0u64, 0u64);
    let (mut missed, mut late) = (0, 0);
    while let Some(frame) = reader.next_frame() {
        counts[frame.track_number as usize - 1] += 1;
        if frame.track_number > 1 {
            sound = sound.max(frame.pts_ns);
            late = late.max(picture.saturating_sub(frame.pts_ns));
            continue;
        }
        picture = picture.max(frame.pts_ns);
        if frame.keyframe {
            missed = missed.max(sound.saturating_sub(frame.pts_ns));
        }
    }
    (counts, missed, late)
}

/// One pushed demuxer, its file stored over a second of each track at a time. Held back in its
/// link the track that comes first kept the demuxer from the other for a `STALL_NS` each time.
/// Sound past a keyframe is stored behind it, whatever pools the frames come from.
#[test]
fn tracks_stored_over_a_second_apart_wait_for_no_clock() {
    let tracks = [pictures(), sounds(188)];
    for (chunk_ms, sound_first) in
        [1_500u64, 2_500, 4_000].into_iter().flat_map(|ms| [(ms, false), (ms, true)])
    {
        let script = stored(&tracks, chunk_ms, sound_first);
        for (slots, downstream_first) in
            [(1, true), (16, false), (16, true), (64, false), (64, true)]
        {
            for from in [Pictures::Own, Pictures::Apart, Pictures::Mixed] {
                let at = format!(
                    "{chunk_ms} ms, sound first {sound_first}, {slots} slots, {from:?}, \
                     downstream first {downstream_first}"
                );
                let mut src = Src::new(vec![video_track(), audio_track()], script.clone());
                src.pictures = from;
                let feeds = vec![Feed { src, slots, hold: 0 }];
                let mux = mux_of(Lanes::Interleaved);
                let run = run_stepped(feeds, mux, 128 * script.len(), downstream_first);
                assert!(run.ended, "{at}: stalled after {} passes", run.passes);
                assert!(run.elapsed < mux_multi::STALL_NS, "{at}: {} ns", run.elapsed);
                let (counts, missed, _) = placed(&run.file, 2);
                assert_eq!(counts, [125, 188], "{at}");
                assert_eq!(missed, 0, "{at}: ns of sound a seek misses");
            }
        }
    }
}

/// Seven sound tracks stored 4 s at a time are over a thousand frames of a few bytes. All are
/// copied out of the short pool and still go out in order.
#[test]
fn many_small_frames_out_of_a_short_pool_stay_in_order() {
    let mut tracks = vec![pictures()];
    tracks.extend((1..8).map(|_| sounds(188)));
    let script = stored(&tracks, 4_000, true);
    for downstream_first in [false, true] {
        let mut heads = vec![video_track()];
        heads.extend((1..8).map(|_| audio_track()));
        let feeds = vec![Feed { src: Src::new(heads, script.clone()), slots: 64, hold: 0 }];
        let mux = Box::new(MkvMux::multi(8));
        let run = run_stepped(feeds, mux, 128 * script.len(), downstream_first);
        assert!(run.ended, "stalled after {} passes", run.passes);
        assert!(run.elapsed < mux_multi::STALL_NS, "{} ns on the clock", run.elapsed);
        let (counts, missed, _) = placed(&run.file, 8);
        assert_eq!((counts[0], counts[1..].iter().sum::<usize>()), (125, 7 * 188));
        assert_eq!(missed, 0, "ns of sound a seek misses");
    }
}

/// `pictures` of `len` bytes each.
fn heavy(len: usize) -> Vec<Frame> {
    let grown = |frame: Frame| {
        let mut bytes = (len as u32 - 4).to_be_bytes().to_vec();
        bytes.push(frame.bytes[4]);
        bytes.resize(len, 1);
        Frame { bytes, ..frame }
    };
    pictures().into_iter().map(grown).collect()
}

/// Heavy pictures past an encoder, over the bytes the mux may hold of them. Their input is never
/// left in the link, the demuxer blocked behind it would send no sound.
#[test]
fn a_heavy_track_past_an_encoder_waits_for_no_clock() {
    let tracks = [heavy(60_000), sounds(235)];
    for chunk_ms in [2_500u64, 4_000] {
        let script = stored(&tracks, chunk_ms, false);
        for downstream_first in [false, true] {
            let at = format!("{chunk_ms} ms, downstream first {downstream_first}");
            let mut src = Src::new(vec![video_track(), audio_track()], script.clone());
            src.pictures = Pictures::Apart;
            let feeds = vec![Feed { src, slots: 64, hold: 0 }];
            let mux = mux_of(Lanes::Interleaved);
            let run = run_stepped(feeds, mux, 128 * script.len(), downstream_first);
            assert!(run.ended, "{at}: stalled after {} passes", run.passes);
            assert!(run.elapsed < 2 * WAIT_NS, "{at}: {} ns", run.elapsed);
            let (counts, missed, _) = placed(&run.file, 2);
            assert_eq!((counts, missed), (vec![125, 235], 0), "{at}");
        }
    }
}

/// Pictures of 30 Mb/s that come at once beside sound of its own source, at 8 times real time or in
/// bursts most of `STALL_NS` apart. They stay in their link, so the sound is not written behind.
#[test]
fn a_fast_heavy_source_stays_beside_a_slow_one() {
    let video = heavy(150_000);
    for (rate, burst, downstream_first) in
        [(8, 1, false), (8, 1, true), (1, 800_000_000, false), (1, 800_000_000, true)]
    {
        let mut sound = one_track(audio_track(), sounds(235));
        (sound.rate, sound.burst) = (Some(rate), burst);
        let feed = |src| Feed { src, slots: 2 * ROOMY, hold: 0 };
        let feeds = vec![feed(one_track(video_track(), video.clone())), feed(sound)];
        let run = run_stepped(feeds, mux_of(Lanes::VideoAudio), 200_000, downstream_first);
        assert!(run.ended, "stalled after {} passes", run.passes);
        let (counts, missed, late) = placed(&run.file, 2);
        assert_eq!(counts, [125, 235]);
        assert_eq!((missed, late), (0, 0), "ns the sound is ahead and behind");
    }
}

/// Pictures wait in their queue for a track that went silent, and the source for a buffer they
/// left no bytes for. They are copied out of the pool after [`WAIT_NS`], not at `STALL_NS`.
#[test]
fn a_queue_a_large_frame_waits_on_is_copied_out_of_the_pool() {
    let video = pictures_before_a_large_one(7_500_000);
    for downstream_first in [false, true] {
        let done = Arc::new(AtomicBool::new(false));
        let mut pictures = one_track(video_track(), video.clone());
        pictures.done = Some(Arc::clone(&done));
        let mut silent = one_track(audio_track(), sounds(2));
        silent.stall = Some((1, done));
        let feed = |src| Feed { src, slots: ROOMY, hold: 0 };
        let feeds = vec![feed(pictures), feed(silent)];
        let run = run_stepped(feeds, Box::new(MkvMux::multi(2)), 10_000, downstream_first);
        assert!(run.ended, "stalled after {} passes", run.passes);
        assert!(run.elapsed < mux_multi::STALL_NS / 2, "{} ns on the clock", run.elapsed);
        let got = read_tracks(&run.file, 2);
        assert!(got[0].iter().map(|frame| &frame.0).eq(video.iter().map(|frame| &frame.bytes)));
        assert_eq!(got[1].len(), 2);
    }
}

/// One pushed demuxer whose audio head comes only behind `lead` pictures, more than its pool has
/// slots. What waits for the header is the mux's own, so the demuxer reads on to the head and the
/// file has both tracks whole. Audio ahead of the first Annex B picture waits the same way.
#[test]
fn a_head_later_than_the_pool_is_deep_never_stalls_mkvmuxn() {
    let (video, audio) = (pictures(), sounds(188));
    let bytes = |frames: &[Frame]| frames.iter().map(|frame| frame.bytes.clone()).collect();
    let on = |pad, frames: &[Frame]| -> Vec<(usize, Frame)> {
        frames.iter().map(|frame| (pad, frame.clone())).collect()
    };
    let late_head = |lead: usize| {
        let script = [on(0, &video[..lead]), on(1, &audio), on(0, &video[lead..])].concat();
        let mut src = Src::new(vec![video_track(), audio_track()], script);
        src.late_heads = lead;
        src
    };
    let late_picture = || {
        let (track, coded) = annexb(&video);
        Src::new(vec![track, audio_track()], [on(1, &audio), on(0, &coded)].concat())
    };
    let want: Vec<Vec<Vec<u8>>> = vec![bytes(&video), bytes(&audio)];
    for downstream_first in [false, true] {
        for slots in [1, 2, 8, 16, 64, 128] {
            let leads = [50, 80, 125].map(|lead| (format!("head behind {lead}"), late_head(lead)));
            let rows = leads.into_iter().chain([("picture behind audio".into(), late_picture())]);
            for (row, src) in rows {
                let at = format!("{row}, {slots} slots, downstream first {downstream_first}");
                let feeds = vec![Feed { src, slots, hold: 0 }];
                let mux = Box::new(MkvMux::multi(2));
                let run = run_stepped(feeds, mux, 128 * 313, downstream_first);
                assert!(run.ended, "{at}: stalled after {} passes, {:?} out", run.passes, run.peak);
                for (track, (got, sent)) in read_tracks(&run.file, 2).iter().zip(&want).enumerate()
                {
                    let got: Vec<&Vec<u8>> = got.iter().map(|frame| &frame.0).collect();
                    assert_eq!(got.len(), sent.len(), "{at}: track {track} frames");
                    assert!(got.iter().zip(sent).all(|(got, sent)| *got == sent), "{at}: {track}");
                }
            }
        }
    }
}

/// Slots enough that none runs short, with them 8 MiB for the frames past [`SLOT`].
const ROOMY: u32 = 1024;

/// 20 pictures of 200 kB at 25 fps, one of `large` bytes and 5 small ones.
fn pictures_before_a_large_one(large: usize) -> Vec<Frame> {
    let sizes = std::iter::repeat_n(200_000, 20).chain([large]).chain([1000; 5]);
    let picture = |(index, len): (usize, usize)| {
        let mut bytes = (len as u32 - 4).to_be_bytes().to_vec();
        bytes.resize(len, 0x41 + index as u8);
        Frame { pts: index as u64 * 40_000_000, key: index == 0, bytes }
    };
    sizes.enumerate().map(picture).collect()
}

/// What a mux holds says nothing of the frame asked for next. Small frames in an open Cluster left
/// the pool looking roomy while the source waited for a frame that fits the budget and not what
/// they left of it, and the run hung. The mux hears the wait, with no input, on either of its
/// pools, and lets go once nothing came back for [`WAIT_NS`].
#[test]
fn a_large_frame_behind_small_ones_never_stalls_mkvmux() {
    for large in [2_000_000, 4_500_000, 6_000_000, 8 << 20] {
        let video = pictures_before_a_large_one(large);
        let audio = sounds(48);
        for (name, tracks) in [("mkvmux", 1), ("mkvmuxn", 1), ("mkvmuxn", 2)] {
            for downstream_first in [false, true] {
                let at = format!("{name}, {tracks} tracks, {large}, {downstream_first}");
                let feed = |src| Feed { src, slots: ROOMY, hold: 0 };
                let mut feeds = vec![feed(one_track(video_track(), video.clone()))];
                if tracks == 2 {
                    feeds.push(feed(one_track(audio_track(), audio.clone())));
                }
                let mux: Box<dyn Element> = match name {
                    "mkvmux" => Box::new(MkvMux::from_caps()),
                    _ => Box::new(MkvMux::multi(tracks)),
                };
                let run = run_stepped(feeds, mux, 10_000, downstream_first);
                assert!(run.ended, "{at}: stalled after {} passes", run.passes);
                assert!(run.elapsed <= 2 * WAIT_NS, "{at}: {} ns on the clock", run.elapsed);
                let got = read_tracks(&run.file, tracks);
                assert!(got[0].iter().map(|frame| &frame.0).eq(video.iter().map(|f| &f.bytes)));
                if tracks == 2 {
                    assert_eq!(got[1].len(), audio.len(), "{at}");
                }
            }
        }
    }
}

/// Two muxes hold of one pool and neither holds enough to be what the large frame waits for, so
/// both must let go.
#[test]
fn a_large_frame_is_let_in_by_every_mux_that_holds_of_the_pool() {
    let mut script = Vec::new();
    for (index, frame) in pictures_before_a_large_one(8 << 20).into_iter().enumerate() {
        script.push((index % 2, frame));
    }
    let mut pipeline = Pipeline::new();
    let source = pipeline.add(Src::new(vec![video_track(), video_track()], script.clone()));
    pipeline.set_element_pool(source, SLOT, ROOMY);
    let files: [Arc<Mutex<Vec<u8>>>; 2] = Default::default();
    for (pad, bytes) in files.iter().enumerate() {
        let mux = pipeline.add(MkvMux::multi(1));
        let sink = pipeline.add(Collect { bytes: Arc::clone(bytes) });
        pipeline.link(source.src(SrcPad(pad as u32)), mux.sink(SinkPad(0))).expect("src -> mux");
        pipeline.link(mux.src(SrcPad(0)), sink.sink(SinkPad(0))).expect("mux -> sink");
    }
    let clock = MockClock::new();
    let mut run = pipeline.step(Arc::new(clock.clone())).expect("step");
    while !run.running().is_empty() {
        run.service();
        if let Some(group) = (0..run.groups()).find(|group| run.ready(*group)) {
            run.pass(group).expect("pass");
            continue;
        }
        let due = run.next_deadline().expect("a mux hears the wait");
        clock.advance(Timestamp(due.0.saturating_sub(clock.now().0).max(1)));
    }
    run.finish().expect("the run ends clean");
    assert!(clock.now().0 <= 2 * WAIT_NS, "{} ns on the clock", clock.now().0);
    for (pad, bytes) in files.iter().enumerate() {
        let got = read_tracks(&bytes.lock().unwrap(), 1);
        let sent = script.iter().filter(|(to, _)| *to == pad).map(|(_, frame)| &frame.bytes);
        assert!(got[0].iter().map(|frame| &frame.0).eq(sent), "mux {pad}");
    }
}

fn which(tool: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|dir| dir.join(tool)).find(|candidate| candidate.is_file())
}

/// Format name, then each stream's index, codec and packet count, as ffprobe reads `file`.
fn probe(ffprobe: &std::path::Path, file: &[u8], name: &str) -> String {
    let path = std::env::temp_dir().join(format!("pf-mkv-{name}-{}.mkv", std::process::id()));
    std::fs::write(&path, file).expect("write the probed file");
    let output = std::process::Command::new(ffprobe)
        .args(["-v", "error", "-count_packets", "-show_entries"])
        .arg("format=format_name:stream=index,codec_name,nb_read_packets")
        .args(["-of", "compact=p=0"])
        .arg(&path)
        .output()
        .expect("run ffprobe");
    let _ = std::fs::remove_file(&path);
    assert!(output.status.success(), "ffprobe {name}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// A file the short pool cut early reads in ffprobe as the large pool's does.
#[test]
fn ffprobe_reads_an_early_written_file_as_the_large_pool_one() {
    let Some(ffprobe) = which("ffprobe") else {
        eprintln!("ffprobe not found, skipping the optional oracle");
        return;
    };
    let packets = 125 + 188;
    let run = |slots| {
        let feeds = lane_feeds(Lanes::Interleaved, slots, Between::Nothing).0;
        let run = run_stepped(feeds, mux_of(Lanes::Interleaved), 128 * packets, false);
        assert!(run.ended, "{slots} slots stalled");
        run.file
    };
    let (large, short) = (run(1024), run(16));
    assert!(large != short, "16 slots write ahead");
    let (want, got) = (probe(&ffprobe, &large, "large"), probe(&ffprobe, &short, "short"));
    assert_eq!(got, want, "ffprobe reads the same streams and packets");
    assert!(want.contains("matroska"), "identified as Matroska: {want}");
    assert!(want.contains("codec_name=h264") && want.contains("nb_read_packets=125"), "{want}");
    assert!(want.contains("codec_name=aac") && want.contains("nb_read_packets=188"), "{want}");
}
