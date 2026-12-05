//! Frames past the demuxer's sized pool budget go out whole, pulled and pushed, in order and
//! with their stamps and key flags. Each pass puts out at most one, so a consumer that takes
//! nothing holds a bounded count of them.

// Tests own their fixtures and their recordings.
#![allow(clippy::disallowed_methods)]

use std::sync::{Arc, Mutex};

use pf_mkv::{MatroskaWriter, MkvDemux, TrackConfig};
use profluens_core::batch::Inputs;
use profluens_core::buffer::{Buffer, BufferFlags};
use profluens_core::bus::BusMessage;
use profluens_core::clock::{Clock, MockClock};
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::format::OfferDesc;
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::log::DebugSpec;
use profluens_core::pipeline::Pipeline;
use profluens_core::pull::Ask;
use profluens_core::sched::{Outcome, Stepped};
use profluens_core::time::Timestamp;

/// The demuxer's pool, 16 slots of 16 KiB in a sized budget of 256 KiB.
const SMALL_POOL: (usize, u32, u64) = (16 << 10, 16, BUDGET);
const BUDGET: u64 = 256 << 10;
/// A pool every sample of these files fits.
const ROOMY_POOL: (usize, u32, u64) = (64 << 10, 512, 32 << 20);
/// The pipeline's default pool.
const DEFAULT_POOL: (usize, u32, u64) = (128 << 10, 64, 8 << 20);
/// A quarter past the small budget.
const LARGE: u32 = (BUDGET + BUDGET / 4) as u32;
const SMALL: u32 = 300;
/// Batches a link holds between groups, the pipeline's default.
const QUEUE_CAP: usize = 4;
/// Rows a group takes into its first member's input off a link, core's `INLINE_INPUT_CAP`.
const INLINE_INPUT_CAP: usize = 8;

/// An `avcC` of one SPS and one PPS, 128x96 Baseline.
const AVCC: [u8; 39] = [
    0x01, 0x42, 0xC0, 0x0A, 0xFF, 0xE1, 0x00, 0x17, 0x67, 0x42, 0xC0, 0x0A, 0xD9, 0x02, 0x0D, 0xB0,
    0x11, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00, 0x1E, 0x0F, 0x12, 0x26, 0x48, 0x01,
    0x00, 0x05, 0x68, 0xCB, 0x83, 0xCB, 0x20,
];

/// The EBML magic a Matroska file opens with, and a Cluster's id, where its head ends.
const CLUSTER: [u8; 4] = [0x1F, 0x43, 0xB6, 0x75];
const FRAME_NS: u64 = 40_000_000;

/// One H.264 track of a picture each of `sizes`, an IDR every ten. Each picture is one NAL unit
/// whose bytes are its own.
fn movie(sizes: &[u32]) -> Vec<u8> {
    movie_laced(sizes, None)
}

/// [`movie`] with picture `laced` in a Xiph lace of one frame, a block read whole.
fn movie_laced(sizes: &[u32], laced: Option<usize>) -> Vec<u8> {
    let video = TrackConfig::video(1, "V_MPEG4/ISO/AVC", AVCC.to_vec(), 128, 96);
    let mut writer = MatroskaWriter::new(vec![video]);
    writer.enable_cues();
    let mut file = Vec::new();
    writer.write_header(&mut file).unwrap();
    for (number, &size) in sizes.iter().enumerate() {
        let key = number % 10 == 0;
        let byte = |at: u32| 1 + ((number as u32 * 7 + at) % 251) as u8;
        let mut frame: Vec<u8> = (0..size).map(byte).collect();
        frame[..4].copy_from_slice(&(size - 4).to_be_bytes());
        frame[4] = if key { 0x65 } else { 0x41 };
        if laced == Some(number) {
            // the lace's count of frames less one, its flags set once the block is written
            frame.insert(0, 0);
        }
        writer.write_frame(&mut file, 1, number as u64 * FRAME_NS, &frame, key).unwrap();
    }
    writer.finalize(&mut file);
    if let Some(number) = laced {
        let size = sizes[number];
        let mut lead = vec![0u8];
        lead.extend_from_slice(&(size - 4).to_be_bytes());
        lead.push(if number % 10 == 0 { 0x65 } else { 0x41 });
        lead.extend((5..32).map(|at| 1 + ((number as u32 * 7 + at) % 251) as u8));
        let at = file.windows(lead.len()).position(|word| word == lead).expect("the block");
        file[at - 1] |= 0x02;
    }
    file
}

/// A demuxer of `file`, given the bytes before its first Cluster.
fn demuxer(file: &[u8]) -> MkvDemux {
    let cluster = file.windows(4).position(|word| word == CLUSTER).expect("a Cluster");
    MkvDemux::new(file[..cluster].to_vec())
}

static BYTES: [OfferDesc; 1] = [OfferDesc::any("bytes")];
static ANY: [OfferDesc; 1] = [OfferDesc::wildcard()];
static SRC_PADS: [PadDesc; 1] = [PadDesc { name: "src", offers: &BYTES }];
static ONE_SINK: [PadDesc; 1] = [PadDesc { name: "sink", offers: &ANY }];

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
        inputs: if sinks.is_empty() { InputPolicy::None } else { InputPolicy::Single },
        latency: LatencyDesc::NONE,
        make_default: None,
        io: false,
        couplings: &[],
    }
}

static SRC: ElementDesc = desc("src", &[], &SRC_PADS);
static SINK: ElementDesc = desc("sink", &ONE_SINK, &[]);

/// Serves the demuxer's asks in the order asked, or pushes the file.
struct Src {
    data: Arc<Vec<u8>>,
    pulled: bool,
    at: usize,
}

impl Element for Src {
    fn desc(&self) -> &'static ElementDesc {
        &SRC
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        if self.pulled {
            ctx.offer_ranges(SrcPad(0));
            ctx.serve_in_order(SrcPad(0), true);
        }
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        if !self.pulled {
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
        }
        while let Some(Ask { offset, len, tag, mut buf }) = ctx.next_ask(SrcPad(0)) {
            let from = (offset as usize).min(self.data.len());
            let to = (from + len as usize).min(self.data.len());
            buf.memory.as_mut_full()[..to - from].copy_from_slice(&self.data[from..to]);
            buf.memory.set_len(to - from);
            ctx.serve(SrcPad(0), tag, buf);
        }
        Ok(if ctx.asks_over(SrcPad(0)) { Flow::Eos } else { Flow::Ok })
    }
}

/// A picture taken, its stamp, flags and bytes.
type Taken = (Option<u64>, BufferFlags, Vec<u8>);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Take {
    /// Takes every buffer as it comes.
    All,
    /// Takes every buffer and keeps the first past the small budget to the end.
    HoldFirstLarge,
    /// Takes nothing.
    Nothing,
}

struct Sink {
    take: Take,
    held: Option<Buffer>,
    took: Arc<Mutex<Vec<Taken>>>,
}

impl Element for Sink {
    fn desc(&self) -> &'static ElementDesc {
        &SINK
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        if self.take == Take::Nothing {
            return Ok(Flow::Ok);
        }
        let mut took = self.took.lock().unwrap();
        while let Some(buf) = inputs.pop() {
            if buf.flags.contains(BufferFlags::HEADER) {
                continue;
            }
            took.push((buf.pts.nanos(), buf.flags, buf.memory.data().to_vec()));
            let large = buf.memory.len() > BUDGET as usize;
            if self.take == Take::HoldFirstLarge && large && self.held.is_none() {
                self.held = Some(buf);
            }
        }
        Ok(Flow::Ok)
    }
}

struct Played {
    took: Vec<Taken>,
    /// Every group exited.
    ended: bool,
    /// Buffers the demuxer put out, its codec head among them.
    out: u64,
    /// The warnings of a sample refused for its size.
    warnings: Vec<String>,
}

fn play(
    file: &Arc<Vec<u8>>,
    demux: MkvDemux,
    pulled: bool,
    pool: (usize, u32, u64),
    take: Take,
) -> Played {
    let clock = MockClock::starting_at(Timestamp::from_secs(1));
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let mut pipeline = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
    let src = pipeline.add(Src { data: Arc::clone(file), pulled, at: 0 });
    let demux = pipeline.add(demux);
    let (slot, slots, bytes) = pool;
    pipeline.set_element_pool_bytes(demux, slot, slots, bytes);
    pipeline.link(src.src(SrcPad(0)), demux.sink(MkvDemux::IN)).expect("src -> demux");
    let added = pipeline.preroll().expect("preroll").srcs;
    assert_eq!(added.len(), 1);
    let took = Arc::new(Mutex::new(Vec::new()));
    let sink = pipeline.add(Sink { take, held: None, took: Arc::clone(&took) });
    pipeline
        .link(added[0].element.src(added[0].pad), sink.sink(SinkPad(0)))
        .expect("demux -> sink");
    let mut run = pipeline.step(Arc::clone(&shared)).expect("step");
    let tap = pipeline.tap_handle();
    let ended = drive(&mut run, &clock);
    let out = tap.snapshot(demux).map_or(0, |snapshot| snapshot.buffers_out);
    run.control().stop();
    let mut warnings = Vec::new();
    while let Some(message) = pipeline.bus().try_recv() {
        if let BusMessage::Warning { error, .. } = message
            && error.to_string().contains("past what")
        {
            warnings.push(error.to_string());
        }
    }
    let took = std::mem::take(&mut *took.lock().unwrap());
    Played { took, ended, out, warnings }
}

/// Passes the groups of `run` in turn until nothing is left to do. Whether every group exited.
fn drive(run: &mut Stepped, clock: &MockClock) -> bool {
    for turn in 0..200_000 {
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

fn lens(took: &[Taken]) -> Vec<usize> {
    took.iter().map(|(_, _, data)| data.len()).collect()
}

/// `file` played into a sink that takes everything, through a pool every sample fits.
fn roomy(file: &Arc<Vec<u8>>, pulled: bool) -> Vec<Taken> {
    let played = play(file, demuxer(file), pulled, ROOMY_POOL, Take::All);
    assert!(played.ended && played.warnings.is_empty(), "{:?}", played.warnings);
    played.took
}

/// A frame past the budget in the middle of the track. It was dropped with a warning.
#[test]
fn a_frame_past_the_budget_mid_track_goes_out_whole_pulled_and_pushed() {
    let mut sizes = vec![SMALL; 30];
    sizes[13] = LARGE;
    let file = Arc::new(movie(&sizes));
    for pulled in [true, false] {
        let want = roomy(&file, pulled);
        assert_eq!(want.len(), sizes.len(), "pulled {pulled}, the roomy run");
        let played = play(&file, demuxer(&file), pulled, SMALL_POOL, Take::All);
        assert!(played.ended, "pulled {pulled}");
        assert_eq!(lens(&played.took), lens(&want), "pulled {pulled}, every frame out");
        assert!(played.took == want, "pulled {pulled}, the bytes, stamps and flags as roomy");
        assert!(played.warnings.is_empty(), "pulled {pulled}, {:?}", played.warnings);
    }
}

/// Two pictures past the budget in a row, the first kept by the consumer until the end.
#[test]
fn two_frames_past_the_budget_reach_a_consumer_that_holds_the_first() {
    let mut sizes = vec![SMALL; 24];
    (sizes[10], sizes[11]) = (LARGE, LARGE + 1000);
    let file = Arc::new(movie(&sizes));
    for pulled in [true, false] {
        let want = roomy(&file, pulled);
        let demux = demuxer(&file);
        let played = play(&file, demux, pulled, SMALL_POOL, Take::HoldFirstLarge);
        assert!(played.ended, "pulled {pulled}, took {:?}", lens(&played.took));
        assert!(played.took == want, "pulled {pulled}, took {:?}", lens(&played.took));
    }
}

/// A track of pictures past the budget into a consumer that takes nothing rests with no more out
/// than the consumer's group takes into its input, the link holds and the demuxer stages, one a
/// batch.
#[test]
fn a_consumer_that_takes_nothing_holds_a_bounded_count_of_large_frames() {
    let sizes = vec![LARGE; 40];
    let file = Arc::new(movie(&sizes));
    for pulled in [true, false] {
        let played = play(&file, demuxer(&file), pulled, SMALL_POOL, Take::Nothing);
        // the codec head beside them
        let large = played.out.saturating_sub(1);
        assert!(large >= 1, "pulled {pulled}, nothing out");
        let most = (INLINE_INPUT_CAP + QUEUE_CAP + 1) as u64;
        assert!(large <= most, "pulled {pulled}, {large} out");
    }
}

/// A 12 MiB picture through the pipeline's default pool, within the reader's 16 MiB a block.
#[test]
fn a_12_mib_frame_goes_out_through_the_default_pool() {
    let mut sizes = vec![SMALL; 12];
    sizes[5] = 12 << 20;
    let file = Arc::new(movie(&sizes));
    for pulled in [true, false] {
        let played = play(&file, demuxer(&file), pulled, DEFAULT_POOL, Take::All);
        assert!(played.ended, "pulled {pulled}");
        assert_eq!(lens(&played.took)[5], 12 << 20, "pulled {pulled}");
        assert_eq!(played.took.len(), sizes.len(), "pulled {pulled}");
    }
}

/// A frame past what an exact buffer holds, cut to a little past [`LARGE`] here, is dropped
/// with a warning and the next picture of the track is marked a discontinuity. One past the
/// budget and within it goes out.
#[test]
fn a_frame_no_exact_buffer_holds_is_dropped_and_the_next_marked() {
    const HUGE: u32 = LARGE + (64 << 10);
    let mut sizes = vec![SMALL; 20];
    (sizes[7], sizes[12]) = (HUGE, LARGE);
    let file = Arc::new(movie(&sizes));
    for pulled in [true, false] {
        let mut want = roomy(&file, pulled);
        want.remove(7);
        want[7].1 |= BufferFlags::DISCONT;
        let demux = demuxer(&file).exact_max(LARGE as usize + 1024);
        let played = play(&file, demux, pulled, SMALL_POOL, Take::All);
        assert!(played.ended, "pulled {pulled}");
        assert_eq!(lens(&played.took), lens(&want), "pulled {pulled}");
        assert!(played.took == want, "pulled {pulled}, the next marked and the rest as roomy");
        let told = played.warnings.iter().filter(|warning| warning.contains(&HUGE.to_string()));
        assert_eq!((told.count(), played.warnings.len()), (1, 1), "pulled {pulled}");
    }
}

/// A picture past the budget in a lace, a block the walk reads whole. Its read was dropped.
#[test]
fn a_laced_block_past_the_budget_is_read_whole_and_goes_out() {
    let mut sizes = vec![SMALL; 24];
    sizes[13] = LARGE;
    let file = Arc::new(movie_laced(&sizes, Some(13)));
    for pulled in [true, false] {
        let want = roomy(&file, pulled);
        assert_eq!(want.len(), sizes.len(), "pulled {pulled}, the roomy run");
        let played = play(&file, demuxer(&file), pulled, SMALL_POOL, Take::All);
        assert!(played.ended, "pulled {pulled}");
        assert_eq!(lens(&played.took), lens(&want), "pulled {pulled}, every frame out");
        assert!(played.took == want, "pulled {pulled}, the bytes, stamps and flags as roomy");
    }
}
