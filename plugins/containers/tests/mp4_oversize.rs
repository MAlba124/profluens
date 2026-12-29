//! Samples past the demuxer's sized pool budget go out whole, pulled and pushed, in order and
//! with their stamps and key flags. Each pass puts out at most one, so a consumer that takes
//! nothing holds a bounded count of them.

#![cfg(all(feature = "mp4_demux", feature = "mp4_mux"))]
// Tests own their fixtures and their recordings.
#![allow(clippy::disallowed_methods)]

use std::sync::{Arc, Mutex};

use profluens_containers::mp4::Mp4Demux;
use profluens_containers::mp4::reader::Limits;
use profluens_containers::mp4::writer::{self, Entry, Table, TrackMoov};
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
/// lib/probe's demuxer pool.
const OPEN_POOL: (usize, u32, u64) = (128 << 10, 1024, 64 << 20);
/// A quarter past the small budget.
const LARGE: u32 = (BUDGET + BUDGET / 4) as u32;
const SMALL: u32 = 300;
const FRAME_TICKS: i64 = 90_000 / 25;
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

/// One H.264 track of a picture each of `sizes`, an IDR every ten. Each picture is one NAL unit
/// whose bytes are its own.
fn movie(sizes: &[u32]) -> Vec<u8> {
    let head = writer::video_head(1, Entry::Avc(AVCC.to_vec()), 128, 96);
    let mut table = Table::new(1).unwrap();
    let mut file = Vec::new();
    writer::ftyp(&mut file, false);
    let patch = writer::mdat_head(&mut file);
    for (number, &size) in sizes.iter().enumerate() {
        let key = number % 10 == 0;
        let pts = number as i64 * FRAME_TICKS;
        let row = writer::Sample { size, pts, hint: FRAME_TICKS as u32, sync: key };
        table.push(1, row, Some(file.len() as u64)).unwrap();
        if size == 0 {
            continue;
        }
        let from = file.len();
        let byte = |at: u32| 1 + ((number as u32 * 7 + at) % 251) as u8;
        file.extend((0..size).map(byte));
        file[from..from + 4].copy_from_slice(&(size - 4).to_be_bytes());
        file[from + 4] = if key { 0x65 } else { 0x41 };
    }
    let mdat_len = file.len() as u64 - (patch as u64 - 8);
    file[patch..patch + 8].copy_from_slice(&mdat_len.to_be_bytes());
    let mut dts = vec![0i64; table.len()];
    writer::decode_times(
        head.handler,
        head.timescale,
        &table.pts,
        &table.hints,
        None,
        None,
        &mut dts,
    );
    let (edit, media_duration) = writer::progressive_edit(&head, &table, &dts, 0, 0);
    let track = TrackMoov { head: &head, edit, table: Some(&table), dts: &dts, media_duration };
    writer::moov(&mut file, &[track], false);
    file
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
    /// Each range asked, its offset and length.
    asks: Arc<Mutex<Vec<(u64, u32)>>>,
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
            self.asks.lock().unwrap().push((offset, len));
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
    /// The warnings of a sample refused for its size or its place.
    warnings: Vec<String>,
    asks: Vec<(u64, u32)>,
}

fn play(
    file: &Arc<Vec<u8>>,
    demux: Mp4Demux,
    pulled: bool,
    pool: (usize, u32, u64),
    take: Take,
) -> Played {
    let clock = MockClock::starting_at(Timestamp::from_secs(1));
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let mut pipeline = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
    let asks = Arc::new(Mutex::new(Vec::new()));
    let src = pipeline.add(Src { data: Arc::clone(file), pulled, at: 0, asks: Arc::clone(&asks) });
    let demux = pipeline.add(demux);
    let (slot, slots, bytes) = pool;
    pipeline.set_element_pool_bytes(demux, slot, slots, bytes);
    pipeline.link(src.src(SrcPad(0)), demux.sink(Mp4Demux::IN)).expect("src -> demux");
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
            && ["past what", "past the end"].iter().any(|what| error.to_string().contains(what))
        {
            warnings.push(error.to_string());
        }
    }
    let took = std::mem::take(&mut *took.lock().unwrap());
    let asks = std::mem::take(&mut *asks.lock().unwrap());
    Played { took, ended, out, warnings, asks }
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
    let played = play(file, Mp4Demux::new(file.to_vec()), pulled, ROOMY_POOL, Take::All);
    assert!(played.ended && played.warnings.is_empty(), "{:?}", played.warnings);
    played.took
}

/// A picture past the budget in the middle of the track. It was dropped with a warning.
#[test]
fn a_sample_past_the_budget_mid_track_goes_out_whole_pulled_and_pushed() {
    let mut sizes = vec![SMALL; 30];
    sizes[13] = LARGE;
    let file = Arc::new(movie(&sizes));
    for pulled in [true, false] {
        let want = roomy(&file, pulled);
        assert_eq!(want.len(), sizes.len(), "pulled {pulled}, the roomy run");
        let played = play(&file, Mp4Demux::new(file.to_vec()), pulled, SMALL_POOL, Take::All);
        assert!(played.ended, "pulled {pulled}");
        assert_eq!(lens(&played.took), lens(&want), "pulled {pulled}, every sample out");
        assert!(played.took == want, "pulled {pulled}, the bytes, stamps and flags as roomy");
        assert!(played.warnings.is_empty(), "pulled {pulled}, {:?}", played.warnings);
    }
}

/// A first picture whose buffer is the whole budget, held behind the codec head that waited for
/// room beside it. A pulled run stopped there with no error.
#[test]
fn a_first_sample_that_takes_the_whole_budget_goes_out_behind_its_codec_head() {
    for (pool, size) in [(SMALL_POOL, 240 << 10), (SMALL_POOL, 256 << 10), (DEFAULT_POOL, 8 << 20)]
    {
        let mut sizes = vec![SMALL; 12];
        (sizes[0], sizes[1]) = (size, size);
        let file = Arc::new(movie(&sizes));
        for pulled in [true, false] {
            let played = play(&file, Mp4Demux::new(file.to_vec()), pulled, pool, Take::All);
            assert!(played.ended, "pulled {pulled}, {size}, took {:?}", lens(&played.took));
            assert!(played.took == roomy(&file, pulled), "pulled {pulled}, {size}");
            assert!(played.warnings.is_empty(), "pulled {pulled}, {:?}", played.warnings);
        }
    }
}

/// Two pictures past the budget in a row, the first kept by the consumer until the end.
#[test]
fn two_samples_past_the_budget_reach_a_consumer_that_holds_the_first() {
    let mut sizes = vec![SMALL; 24];
    (sizes[10], sizes[11]) = (LARGE, LARGE + 1000);
    let file = Arc::new(movie(&sizes));
    for pulled in [true, false] {
        let want = roomy(&file, pulled);
        let demux = Mp4Demux::new(file.to_vec());
        let played = play(&file, demux, pulled, SMALL_POOL, Take::HoldFirstLarge);
        assert!(played.ended, "pulled {pulled}, took {:?}", lens(&played.took));
        assert!(played.took == want, "pulled {pulled}, took {:?}", lens(&played.took));
    }
}

/// A track of pictures past the budget into a consumer that takes nothing rests with no more out
/// than the consumer's group takes into its input, the link holds and the demuxer stages, one a
/// batch.
#[test]
fn a_consumer_that_takes_nothing_holds_a_bounded_count_of_large_samples() {
    let sizes = vec![LARGE; 40];
    let file = Arc::new(movie(&sizes));
    for pulled in [true, false] {
        let played = play(&file, Mp4Demux::new(file.to_vec()), pulled, SMALL_POOL, Take::Nothing);
        // the codec head beside them
        let large = played.out.saturating_sub(1);
        assert!(large >= 1, "pulled {pulled}, nothing out");
        let most = (INLINE_INPUT_CAP + QUEUE_CAP + 1) as u64;
        assert!(large <= most, "pulled {pulled}, {large} out");
    }
}

/// A 20 MiB picture through the pipeline's default pool and lib/probe's.
#[test]
fn a_20_mib_sample_goes_out_through_the_default_pool_and_lib_opens() {
    let mut sizes = vec![SMALL; 12];
    sizes[5] = 20 << 20;
    let file = Arc::new(movie(&sizes));
    for pulled in [true, false] {
        for pool in [DEFAULT_POOL, OPEN_POOL] {
            let played = play(&file, Mp4Demux::new(file.to_vec()), pulled, pool, Take::All);
            assert!(played.ended, "pulled {pulled}, {pool:?}");
            assert_eq!(lens(&played.took)[5], 20 << 20, "pulled {pulled}, {pool:?}");
            assert_eq!(played.took.len(), sizes.len(), "pulled {pulled}, {pool:?}");
        }
    }
}

/// `file` with the size its `stsz` states of the picture `number` turned to `size`.
fn sized(mut file: Vec<u8>, number: usize, size: u32) -> Vec<u8> {
    let stsz = file.windows(4).rposition(|kind| kind == b"stsz").expect("an stsz");
    let row = stsz + 4 + 12 + 4 * number;
    file[row..row + 4].copy_from_slice(&size.to_be_bytes());
    file
}

/// The table states a last picture of 200 MiB in a file of some KiB. Its buffer was taken before
/// the read told that the file ends ahead of it.
#[test]
fn a_sample_past_the_end_of_the_file_is_dropped_before_a_buffer_is_taken_for_it() {
    const STATED: u32 = 200 << 20;
    let mut sizes = [SMALL; 12];
    // a size of its own, else the table states one for all
    sizes[11] = SMALL + 1;
    let file = Arc::new(sized(movie(&sizes), 11, STATED));
    let played = play(&file, Mp4Demux::new(file.to_vec()), true, SMALL_POOL, Take::All);
    assert!(played.ended);
    assert_eq!(lens(&played.took), vec![SMALL as usize; 11]);
    assert_eq!(played.warnings.len(), 1, "{:?} {:?}", played.warnings, played.asks);
    assert!(played.warnings[0].contains(&STATED.to_string()), "{:?}", played.warnings);
    let most = played.asks.iter().map(|ask| ask.1).max();
    assert!(most.is_some_and(|most| u64::from(most) <= BUDGET), "{:?}", played.asks);
}

/// The octet at its end is read ahead of a sample past the budget, and no more. A file of a
/// length known reads none.
#[test]
fn a_sample_past_the_budget_costs_one_read_of_one_octet_more() {
    let mut sizes = vec![SMALL; 30];
    sizes[13] = LARGE;
    let file = Arc::new(movie(&sizes));
    let known = Limits { file_len: Some(file.len() as u64), ..Limits::default() };
    let demux = || Mp4Demux::new(file.to_vec());
    let probes = |demux: Mp4Demux| {
        let played = play(&file, demux, true, SMALL_POOL, Take::All);
        assert_eq!(played.took.len(), sizes.len());
        let large = played.asks.iter().position(|ask| ask.1 == LARGE).expect("read once");
        let end = played.asks[large].0 + u64::from(LARGE);
        let probes = played.asks.iter().filter(|ask| ask.1 == 1).copied().collect::<Vec<_>>();
        assert!(probes.iter().all(|ask| *ask == (end - 1, 1)), "{probes:?}");
        (probes.len(), played.asks.len())
    };
    let ((probed, asked), (none, plain)) = (probes(demux()), probes(demux().limits(known)));
    assert_eq!((probed, none), (1, 0));
    assert_eq!(asked, plain + 1);
}

/// Samples past the end of the file put nothing out, an empty one among them no codec head.
#[test]
fn an_empty_sample_past_the_end_of_the_file_starts_no_pad() {
    let mut file = movie(&[SMALL, 0, SMALL + 1, SMALL]);
    let stco = file.windows(4).position(|kind| kind == b"stco").expect("an stco");
    let chunks = u32::from_be_bytes(file[stco + 8..stco + 12].try_into().unwrap()) as usize;
    for place in file[stco + 12..stco + 12 + 4 * chunks].chunks_mut(4) {
        let far = 0xF000_0000 + u32::from_be_bytes(place.try_into().unwrap());
        place.copy_from_slice(&far.to_be_bytes());
    }
    let file = Arc::new(file);
    for pulled in [true, false] {
        let played = play(&file, Mp4Demux::new(file.to_vec()), pulled, ROOMY_POOL, Take::All);
        assert!(played.ended, "pulled {pulled}");
        assert_eq!(played.out, 0, "pulled {pulled}");
    }
}

/// An empty picture puts nothing out, so the mark of the one dropped before it stays for the next.
#[test]
fn a_discontinuity_ahead_of_an_empty_sample_marks_the_one_after_it() {
    let mut sizes = vec![SMALL; 20];
    (sizes[7], sizes[8]) = (LARGE, 0);
    let file = Arc::new(movie(&sizes));
    for pulled in [true, false] {
        // as stored, a reframed picture left the mark already
        let stored = Mp4Demux::passthrough(file.to_vec());
        let mut want = play(&file, stored, pulled, ROOMY_POOL, Take::All).took;
        assert_eq!(want.len(), 19);
        want.remove(7);
        want[7].1 |= BufferFlags::DISCONT;
        let demux = Mp4Demux::passthrough(file.to_vec()).exact_max(1024);
        let played = play(&file, demux, pulled, SMALL_POOL, Take::All);
        assert!(played.took == want, "pulled {pulled}, took {:?}", lens(&played.took));
    }
}

/// A picture past what an exact buffer holds, cut to a little past [`LARGE`] here, is dropped
/// with a warning and the next picture of the track is marked a discontinuity. One past the
/// budget and within it goes out.
#[test]
fn a_sample_no_exact_buffer_holds_is_dropped_and_the_next_marked() {
    const HUGE: u32 = LARGE + (64 << 10);
    let mut sizes = vec![SMALL; 20];
    (sizes[7], sizes[12]) = (HUGE, LARGE);
    let file = Arc::new(movie(&sizes));
    for pulled in [true, false] {
        let mut want = roomy(&file, pulled);
        want.remove(7);
        want[7].1 |= BufferFlags::DISCONT;
        let demux = Mp4Demux::new(file.to_vec()).exact_max(LARGE as usize + 1024);
        let played = play(&file, demux, pulled, SMALL_POOL, Take::All);
        assert!(played.ended, "pulled {pulled}");
        assert_eq!(lens(&played.took), lens(&want), "pulled {pulled}");
        assert!(played.took == want, "pulled {pulled}, the next marked and the rest as roomy");
        let told = played.warnings.iter().filter(|warning| warning.contains(&HUGE.to_string()));
        assert_eq!((told.count(), played.warnings.len()), (1, 1), "pulled {pulled}");
    }
}
