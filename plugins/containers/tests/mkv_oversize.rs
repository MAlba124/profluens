//! Frames past the demuxer's sized pool budget go out whole, pulled and pushed, in order and
//! with their stamps and key flags. Each pass puts out at most one, so a consumer that takes
//! nothing holds a bounded count of them.

#![cfg(all(feature = "mkv_demux", feature = "mkv_mux"))]
// Tests own their fixtures and their recordings.
#![allow(clippy::disallowed_methods)]

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use profluens_containers::mkv::ebml::{self, id};
use profluens_containers::mkv::{MatroskaWriter, MkvDemux, TrackConfig};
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
use profluens_core::memory::SIZED_TOP;
use profluens_core::pipeline::{Pipeline, SeekMode};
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

/// Picture `number` of `size` bytes, one NAL unit.
fn picture(number: usize, size: u32) -> Vec<u8> {
    let byte = |at: u32| 1 + ((number as u32 * 7 + at) % 251) as u8;
    let mut frame: Vec<u8> = (0..size).map(byte).collect();
    frame[..4].copy_from_slice(&(size - 4).to_be_bytes());
    frame[4] = if number.is_multiple_of(10) { 0x65 } else { 0x41 };
    frame
}

/// [`movie`] with picture `laced` in a Xiph lace of one frame, a block read whole.
fn movie_laced(sizes: &[u32], laced: Option<usize>) -> Vec<u8> {
    movie_with(sizes, laced, None)
}

/// [`movie_laced`] with Clusters cut past `cluster_bytes`, the writer's own cap without.
fn movie_with(sizes: &[u32], laced: Option<usize>, cluster_bytes: Option<u64>) -> Vec<u8> {
    let video = TrackConfig::video(1, "V_MPEG4/ISO/AVC", AVCC.to_vec(), 128, 96);
    let mut writer = MatroskaWriter::new(vec![video]);
    writer.enable_cues();
    if let Some(bytes) = cluster_bytes {
        writer.set_cluster_bytes_max(bytes);
    }
    let mut file = Vec::new();
    writer.write_header(&mut file).unwrap();
    for (number, &size) in sizes.iter().enumerate() {
        let key = number % 10 == 0;
        let mut frame = picture(number, size);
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
        inputs: if sinks.is_empty() { InputPolicy::None } else { InputPolicy::Any },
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
    /// The largest ask served.
    largest: Arc<AtomicU32>,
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
            self.largest.fetch_max(len, Ordering::Relaxed);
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
    /// Takes every buffer and keeps those this long to the end.
    Keep(u32),
    /// Takes nothing.
    Nothing,
}

struct Sink {
    take: Take,
    held: Option<Buffer>,
    kept: Vec<Buffer>,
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
            } else if self.take == Take::Keep(buf.memory.len() as u32) {
                self.kept.push(buf);
            }
        }
        Ok(Flow::Ok)
    }
}

struct Played {
    took: Vec<Taken>,
    /// Every group exited.
    ended: bool,
    /// Passes ran on to the last turn with neither an end nor a rest.
    spun: bool,
    /// Buffers the demuxer put out, its codec head among them.
    out: u64,
    /// The warnings of a sample refused for its size.
    warnings: Vec<String>,
    /// The largest read the demuxer asked.
    largest: u32,
}

fn play(
    file: &Arc<Vec<u8>>,
    demux: MkvDemux,
    pulled: bool,
    pool: (usize, u32, u64),
    take: Take,
) -> Played {
    play_seeking(file, demux, pulled, (pool, take), None)
}

/// [`play`] with a seek to a time before the pass of a number.
fn play_seeking(
    file: &Arc<Vec<u8>>,
    demux: MkvDemux,
    pulled: bool,
    (pool, take): ((usize, u32, u64), Take),
    seek: Option<(usize, Timestamp)>,
) -> Played {
    let clock = MockClock::starting_at(Timestamp::from_secs(1));
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let mut pipeline = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
    let largest = Arc::new(AtomicU32::new(0));
    let src =
        pipeline.add(Src { data: Arc::clone(file), pulled, at: 0, largest: Arc::clone(&largest) });
    let demux = pipeline.add(demux);
    let (slot, slots, bytes) = pool;
    pipeline.set_element_pool_bytes(demux, slot, slots, bytes);
    pipeline.link(src.src(SrcPad(0)), demux.sink(MkvDemux::IN)).expect("src -> demux");
    let added = pipeline.preroll().expect("preroll").srcs;
    assert_eq!(added.len(), 1);
    let took = Arc::new(Mutex::new(Vec::new()));
    let sink = pipeline.add(Sink { take, held: None, kept: Vec::new(), took: Arc::clone(&took) });
    pipeline
        .link(added[0].element.src(added[0].pad), sink.sink(SinkPad(0)))
        .expect("demux -> sink");
    let mut run = pipeline.step(Arc::clone(&shared)).expect("step");
    let tap = pipeline.tap_handle();
    let spun = !drive(&mut run, &clock, seek);
    let ended = (0..run.groups()).all(|at| matches!(run.outcome(at), Some(Outcome::Exit)));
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
    Played { took, ended, spun, out, warnings, largest: largest.load(Ordering::Relaxed) }
}

/// Passes the groups of `run` in turn until nothing is left to do. False when they ran on to the
/// last turn.
fn drive(run: &mut Stepped, clock: &MockClock, seek: Option<(usize, Timestamp)>) -> bool {
    for turn in 0..200_000 {
        if let Some((_, to)) = seek.filter(|(at, _)| *at == turn) {
            run.control().seek(to, SeekMode::Keyframe).expect("a seek");
        }
        run.service();
        let groups = run.groups();
        if let Some(group) =
            (0..groups).map(|step| (turn + step) % groups).find(|at| run.ready(*at))
        {
            run.pass(group).expect("pass");
            continue;
        }
        let Some(to) = run.next_deadline() else { return true };
        clock.advance(Timestamp(to.0.saturating_sub(clock.now().0).max(1)));
    }
    false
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

/// A picture a little past the pool's sized top, the most a pooled buffer holds.
const PAST_TOP: u32 = SIZED_TOP as u32 + 4096;
/// A Cluster cap that keeps a GOP of these files in one Cluster.
const ONE_CLUSTER: u64 = 64 << 20;

/// Twelve pictures, the sixth [`PAST_TOP`] with four more after it in its Cluster.
fn past_top_movie() -> (Vec<u32>, Arc<Vec<u8>>) {
    let mut sizes = vec![SMALL; 12];
    sizes[5] = PAST_TOP;
    let file = Arc::new(movie_with(&sizes, None, Some(ONE_CLUSTER)));
    (sizes, file)
}

/// A pulled picture past the pool's sized top, not at its Cluster's end, was walked past as
/// damage with the rest of its Cluster.
#[test]
fn a_frame_past_the_sized_top_goes_out_whole_pulled() {
    let (sizes, file) = past_top_movie();
    let played = play(&file, demuxer(&file), true, DEFAULT_POOL, Take::All);
    assert!(played.ended);
    let want: Vec<usize> = sizes.iter().map(|size| *size as usize).collect();
    assert_eq!(lens(&played.took), want, "every picture out");
    for (number, (pts, _, data)) in played.took.iter().enumerate() {
        let mut stored = picture(number, sizes[number]);
        // a NAL unit goes out behind a start code
        stored[..4].copy_from_slice(&[0, 0, 0, 1]);
        assert!(*data == stored, "picture {number}, the bytes as stored");
        assert_eq!(*pts, Some(number as u64 * FRAME_NS), "picture {number}");
    }
    assert!(played.warnings.is_empty(), "{:?}", played.warnings);
}

/// A size bit flipped past the sized top lands a block's end inside its Cluster where no
/// element starts. The walk resyncs at the next Cluster as for any damage, and reads only the
/// few octets at that end, never the block's claimed bytes.
#[test]
fn a_block_whose_size_claims_past_the_sized_top_is_damage_and_not_read() {
    let mut sizes = vec![SMALL; 20];
    sizes[2] = 3 << 20;
    sizes[3..10].fill(5 << 19);
    let mut file = movie_with(&sizes, None, Some(ONE_CLUSTER));
    let lead = picture(2, sizes[2]);
    let body = file.windows(16).position(|word| word == &lead[..16]).expect("picture 2") - 4;
    assert_eq!((file[body - 5], file[body - 4]), (0xA3, 0x10), "a 4 octet size under 16 MiB");
    // 3 MiB claims 19 MiB, its end within pictures 3 to 9
    file[body - 4] |= 0x01;
    let file = Arc::new(file);
    let played = play(&file, demuxer(&file), true, DEFAULT_POOL, Take::All);
    assert!(played.ended);
    let kept: Vec<u64> = (0..20).filter(|number| *number < 2 || *number >= 10).collect();
    let want = vec![SMALL as usize; kept.len()];
    assert_eq!(lens(&played.took), want, "the pictures before it and from the next Cluster");
    let stamps: Vec<_> = played.took.iter().map(|taken| taken.0).collect();
    let kept_stamps: Vec<_> = kept.iter().map(|number| Some(number * FRAME_NS)).collect();
    assert_eq!(stamps, kept_stamps);
    assert!(played.largest < SIZED_TOP as u32, "a read of {} bytes", played.largest);
}

/// A pulled picture past the sized top and the demuxer's exact buffer ceiling is refused as one
/// past it under the sized top is, dropped with a warning and the next marked, unread.
#[test]
fn a_frame_past_the_sized_top_and_the_exact_ceiling_is_refused_unread() {
    let (_, file) = past_top_movie();
    let mut want = play(&file, demuxer(&file), true, DEFAULT_POOL, Take::All).took;
    want.remove(5);
    want[5].1 |= BufferFlags::DISCONT;
    let demux = demuxer(&file).exact_max(1 << 20);
    let played = play(&file, demux, true, DEFAULT_POOL, Take::All);
    assert!(played.ended);
    assert_eq!(lens(&played.took), lens(&want));
    assert!(played.took == want, "the next marked and the rest as with room");
    let told = played.warnings.iter().filter(|warning| warning.contains(&PAST_TOP.to_string()));
    assert_eq!((told.count(), played.warnings.len()), (1, 1), "{:?}", played.warnings);
    assert!(played.largest < SIZED_TOP as u32, "a read of {} bytes", played.largest);
}

/// The push reader holds a block before it sees where it ends, so one past the sized top is
/// damage there and its Cluster's rest is walked past.
#[test]
fn a_pushed_block_past_the_sized_top_is_damage() {
    let (_, file) = past_top_movie();
    let played = play(&file, demuxer(&file), false, DEFAULT_POOL, Take::All);
    assert!(played.ended);
    assert_eq!(lens(&played.took), [SMALL as usize; 7], "five before it, two in the next Cluster");
}

/// A declared size this far past the sized top, 40 MiB.
const CLAIMED: u64 = 40 << 20;

/// The head of a file of [`movie`]'s track, no Cues, its Segment of unknown size.
fn head() -> Vec<u8> {
    let video = TrackConfig::video(1, "V_MPEG4/ISO/AVC", AVCC.to_vec(), 128, 96);
    let mut head = Vec::new();
    MatroskaWriter::new(vec![video]).write_header(&mut head).unwrap();
    head
}

/// A SimpleBlock of picture `number` of `size` bytes, its size `claimed` octets, the picture's
/// own without.
fn simple_block(out: &mut Vec<u8>, (number, size): (usize, u32), claimed: Option<u64>) {
    let frame = picture(number, size);
    out.push(id::SIMPLE_BLOCK[0]);
    ebml::write_size_fixed(out, claimed.unwrap_or(frame.len() as u64 + 4), 4);
    out.push(0x81);
    out.extend_from_slice(&(number as i16 * 40).to_be_bytes());
    out.push(0x80);
    out.extend_from_slice(&frame);
}

/// A Cluster's body of pictures 0 and 1 and a third whose size claims [`CLAIMED`], the file
/// ending 1 MiB into it past the walk's first windows, and how far the third's declared end
/// lies past the body.
fn claiming_body() -> (Vec<u8>, u64) {
    let mut body = Vec::new();
    ebml::write_uint(&mut body, id::TIMESTAMP, 0);
    simple_block(&mut body, (0, SMALL), None);
    simple_block(&mut body, (1, SMALL), None);
    let at = body.len() as u64;
    simple_block(&mut body, (2, 1 << 20), Some(CLAIMED));
    (body.clone(), at + 5 + CLAIMED - body.len() as u64)
}

/// Pictures 0 and 1 out of `file`, the declared block never read.
fn claim_unread(file: Vec<u8>) {
    let file = Arc::new(file);
    let played = play(&file, demuxer(&file), true, DEFAULT_POOL, Take::All);
    assert!(played.ended);
    assert_eq!(lens(&played.took), [SMALL as usize; 2], "the pictures before it");
    assert!(played.largest < SIZED_TOP as u32, "a read of {} bytes", played.largest);
}

/// A sized Cluster declared to end where a block it holds the start of declares its own end, in
/// a file far shorter. Both sizes ending together are no proof the bytes are there.
#[test]
fn a_cluster_ending_with_a_claimed_block_past_the_file_is_not_read() {
    let (body, past) = claiming_body();
    let mut file = head();
    file.extend_from_slice(id::CLUSTER);
    ebml::write_size_fixed(&mut file, body.len() as u64 + past, 8);
    file.extend_from_slice(&body);
    claim_unread(file);
}

/// The same with a sized Segment and an unknown-size Cluster.
#[test]
fn a_segment_ending_with_a_claimed_block_past_the_file_is_not_read() {
    let (body, past) = claiming_body();
    let open_head = head();
    let size_at = open_head.windows(4).position(|word| word == id::SEGMENT).expect("a Segment") + 4;
    assert_eq!(open_head[size_at], 0xFF, "an unknown size");
    let mut tail = open_head[size_at + 1..].to_vec();
    tail.extend_from_slice(id::CLUSTER);
    ebml::write_unknown_size(&mut tail);
    tail.extend_from_slice(&body);
    let mut file = open_head[..size_at].to_vec();
    ebml::write_size_fixed(&mut file, tail.len() as u64 + past, 8);
    file.extend_from_slice(&tail);
    claim_unread(file);
}

/// A finalized file cut inside a picture past the sized top that ends its sized Cluster.
#[test]
fn a_file_cut_inside_a_large_block_that_ends_its_cluster_is_not_read_past_the_cut() {
    let mut sizes = vec![SMALL; 12];
    sizes[5] = PAST_TOP;
    let mut file = movie(&sizes);
    let lead = picture(5, PAST_TOP);
    let at = file.windows(16).position(|word| word == &lead[..16]).expect("picture 5");
    file.truncate(at + (PAST_TOP / 2) as usize);
    let file = Arc::new(file);
    let played = play(&file, demuxer(&file), true, DEFAULT_POOL, Take::All);
    assert!(played.ended);
    assert_eq!(lens(&played.took), [SMALL as usize; 5], "the pictures before it");
    assert!(played.largest < SIZED_TOP as u32, "a read of {} bytes", played.largest);
}

/// A Cluster's body of a Timestamp and picture 0, then picture 1 [`PAST_TOP`].
fn large_second() -> Vec<u8> {
    let mut body = Vec::new();
    ebml::write_uint(&mut body, id::TIMESTAMP, 0);
    simple_block(&mut body, (0, SMALL), None);
    simple_block(&mut body, (1, PAST_TOP), None);
    body
}

/// Pulled, the pictures of `file` are `want` long.
fn pulled_lens(file: Vec<u8>, want: &[u32]) {
    let file = Arc::new(file);
    let played = play(&file, demuxer(&file), true, DEFAULT_POOL, Take::All);
    assert!(played.ended);
    let want: Vec<usize> = want.iter().map(|size| *size as usize).collect();
    assert_eq!(lens(&played.took), want);
}

/// A large block whose last octet is there, the file cut inside the next Cluster's id.
#[test]
fn a_large_block_the_file_ends_after_goes_out_though_cut_in_the_next_id() {
    let mut file = head();
    file.extend_from_slice(id::CLUSTER);
    ebml::write_unknown_size(&mut file);
    file.extend_from_slice(&large_second());
    file.extend_from_slice(&id::CLUSTER[..2]);
    pulled_lens(file, &[SMALL, PAST_TOP]);
}

/// A PrevSize after a large block in a sized Cluster, RFC 9559 placing it nowhere in particular.
#[test]
fn a_large_block_a_prev_size_follows_goes_out() {
    let mut body = large_second();
    ebml::write_uint(&mut body, id::PREV_SIZE, 300);
    simple_block(&mut body, (2, SMALL), None);
    let mut file = head();
    file.extend_from_slice(id::CLUSTER);
    ebml::write_size_fixed(&mut file, body.len() as u64, 8);
    file.extend_from_slice(&body);
    pulled_lens(file, &[SMALL, PAST_TOP, SMALL]);
}

/// How a picture lies in its Cluster. All but a SimpleBlock are read whole.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stored {
    Simple,
    /// A Xiph lace of one frame.
    Laced,
    Group,
}

/// Pictures of `sizes` in one Cluster of unknown size, `large` as `stored` and the rest as
/// SimpleBlocks.
fn film(sizes: &[u32], large: usize, stored: Stored) -> Arc<Vec<u8>> {
    let mut file = head();
    file.extend_from_slice(id::CLUSTER);
    ebml::write_unknown_size(&mut file);
    ebml::write_uint(&mut file, id::TIMESTAMP, 0);
    for (number, &size) in sizes.iter().enumerate() {
        if number != large || stored == Stored::Simple {
            simple_block(&mut file, (number, size), None);
            continue;
        }
        let mut block = vec![0x81];
        block.extend_from_slice(&(number as i16 * 40).to_be_bytes());
        let flags: &[u8] = if stored == Stored::Laced { &[0x82, 0] } else { &[0] };
        block.extend_from_slice(flags);
        block.extend_from_slice(&picture(number, size));
        if stored == Stored::Laced {
            ebml::write_binary(&mut file, id::SIMPLE_BLOCK, &block);
            continue;
        }
        let mut group = Vec::new();
        ebml::write_binary(&mut group, id::BLOCK, &block);
        ebml::write_binary(&mut file, id::BLOCK_GROUP, &group);
    }
    Arc::new(file)
}

/// A picture of every sixteenth of the budget up to a quarter past it, behind `before` others.
/// Out as with room, and never a spin.
fn every_share(pool: (usize, u32, u64), stored: Stored, before: &[u32]) {
    for share in 1..=20 {
        let large = pool.2 as u32 / 16 * share;
        let sizes = [before, &[large, SMALL, large, SMALL]].concat();
        let file = film(&sizes, before.len(), stored);
        let played = play(&file, demuxer(&file), true, pool, Take::All);
        assert!(!played.spun, "{large} {stored:?} behind {} spins", before.len());
        assert!(played.ended, "{large} {stored:?} behind {} rests", before.len());
        let want: Vec<usize> = sizes.iter().map(|size| *size as usize).collect();
        assert_eq!(lens(&played.took), want, "{stored:?}");
        for (number, (_, _, data)) in played.took.iter().enumerate() {
            let stored = picture(number, sizes[number]);
            assert!(data[4..] == stored[4..], "picture {number} of {large} as stored");
        }
        assert!(played.warnings.is_empty(), "{:?}", played.warnings);
    }
}

/// A picture the walk has the start of was read into two buffers of its size, joined in one. With
/// both past the budget the first went back, woke the demuxer and was taken again without end.
#[test]
fn a_frame_of_any_share_of_the_default_budget_goes_out_pulled() {
    every_share(DEFAULT_POOL, Stored::Simple, &[]);
    every_share(DEFAULT_POOL, Stored::Simple, &[600 << 10; 5]);
}

/// The first picture's codec head waited for the buffer the picture behind it held.
#[test]
fn a_frame_of_any_share_of_a_small_budget_goes_out_pulled() {
    for before in [0, 1, 12] {
        every_share(SMALL_POOL, Stored::Simple, &vec![20 << 10; before]);
    }
}

/// A block read whole waited beside the windows of the chain that held its start.
#[test]
fn a_block_read_whole_of_any_share_of_the_budget_goes_out_pulled() {
    for stored in [Stored::Laced, Stored::Group] {
        for before in [0, 1, 12] {
            every_share(SMALL_POOL, stored, &vec![20 << 10; before]);
        }
        every_share(DEFAULT_POOL, stored, &[]);
    }
}

/// A picture the pool has one buffer for and not two, beside what the consumer keeps to the end.
#[test]
fn a_frame_goes_out_through_the_last_buffer_the_consumer_leaves() {
    // the windows walked and ahead take three of the 64
    for kept in 56..=60 {
        let mut sizes = vec![SMALL; kept];
        sizes.extend([1 << 20, 200, 200]);
        let file = film(&sizes, kept, Stored::Simple);
        let played = play(&file, demuxer(&file), true, DEFAULT_POOL, Take::Keep(SMALL));
        assert!(!played.spun, "{kept} kept spins");
        assert!(played.ended, "{kept} kept, took {}", played.took.len());
        assert_eq!(played.took.len(), sizes.len(), "{kept} kept");
    }
}

/// The walk gave a window of the chain back for a picture the consumer's keep left no room for,
/// then read it ahead again, over and over. It rests on the pool, where a stall is seen.
#[test]
fn a_frame_with_no_room_beside_what_the_consumer_keeps_rests() {
    const KEPT: u32 = 12 << 10;
    for share in 1..=16 {
        let mut sizes = vec![KEPT; 8];
        sizes.extend([BUDGET as u32 / 16 * share, SMALL, SMALL]);
        let file = film(&sizes, 8, Stored::Simple);
        let played = play(&file, demuxer(&file), true, SMALL_POOL, Take::Keep(KEPT));
        assert!(!played.spun, "{} spins", sizes[8]);
    }
}

/// A seek before each pass of a run with two large keyframes, onto the first and past them. What
/// was asked and joined for them is let go, and the run goes on from the keyframe.
#[test]
fn a_seek_while_a_large_frame_is_read_plays_on() {
    let mut sizes = vec![SMALL; 34];
    (sizes[10], sizes[11], sizes[20]) = (9 << 19, 9 << 19, 7 << 20);
    let file = Arc::new(movie_with(&sizes, None, Some(ONE_CLUSTER)));
    for (key, before) in (1..24).flat_map(|before| [(10, before), (30, before)]) {
        let seek = Some((before, Timestamp(key as u64 * FRAME_NS)));
        let of = (DEFAULT_POOL, Take::All);
        let played = play_seeking(&file, demuxer(&file), true, of, seek);
        assert!(!played.spun && played.ended, "to {key} before pass {before}");
        let want: Vec<usize> = sizes[key..].iter().map(|size| *size as usize).collect();
        assert!(lens(&played.took).ends_with(&want), "to {key} before pass {before}");
    }
}
