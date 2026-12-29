//! Matroska and MP4 files in memory through the open, the readers and the elements, pushed, pulled
//! and sought, `main` is the harness.
//! Run with `cargo bench -p profluens-containers --bench mkv_mp4_demux_throughput -- [case/way]`.
//!
//! `PF_BENCH_DIR` names a directory of more files. `PF_BENCH_CONTROL=ctl,ack` names the two pipes
//! of `perf stat -D -1 --control fifo:ctl,ack`, which then counts the last play of each way alone.
//! `out` folds what was put out, so two builds that differ in it did not do the same work.

#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // bench fixtures and pipes

use std::alloc::{GlobalAlloc, Layout, System};
use std::fs::File;
use std::hint::black_box;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use profluens_containers::mkv::{MatroskaReader, PTS_NONE};
use profluens_containers::mp4::Mp4Reader;
use profluens_core::batch::Inputs;
use profluens_core::clock::{Clock, MockClock};
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::fetch::drive_slice_log;
use profluens_core::format::OfferDesc;
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::log::DebugSpec;
use profluens_core::memory::{EXACT_MAX, Pool};
use profluens_core::pipeline::{Pipeline, SeekMode, Serves};
use profluens_core::pull::Ask;
use profluens_core::time::Timestamp;
use profluens_probe::{Caps, OpenAt, Opened, Want, parts, pipeline as build};

#[path = "mkv_mp4_demux_throughput/made.rs"]
mod made;

use made::Stored;

const ROUNDS: usize = 5;
const CHUNK: usize = 64 << 10;
const SEEKS: u32 = 32;
/// Buffers between two seeks.
const PLAYED: u64 = 16;

static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);
static ALLOCATED: AtomicU64 = AtomicU64::new(0);
static LIVE: AtomicU64 = AtomicU64::new(0);
static PEAK: AtomicU64 = AtomicU64::new(0);

struct CountingAlloc;

fn grown(octets: usize) {
    ALLOCATIONS.fetch_add(1, Relaxed);
    ALLOCATED.fetch_add(octets as u64, Relaxed);
    let live = LIVE.fetch_add(octets as u64, Relaxed) + octets as u64;
    PEAK.fetch_max(live, Relaxed);
}

// SAFETY: every call forwards to `System` unchanged, the counts are bookkeeping only.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        grown(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        grown(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as u64, Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // a move holds both for a moment
        grown(new_size);
        LIVE.fetch_sub(layout.size() as u64, Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Way {
    Open,
    Read,
    Push,
    Pull,
    Seek,
}

const WAYS: [(Way, &str); 5] = [
    (Way::Open, "open"),
    (Way::Read, "read"),
    (Way::Push, "push"),
    (Way::Pull, "pull"),
    (Way::Seek, "seek"),
];

/// What a play read and put out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Tally {
    reads: u64,
    octets_read: u64,
    units: u64,
    octets: u64,
    fold: u64,
}

impl Tally {
    fn unit(&mut self, pad: u64, pts: u64, data: &[u8]) {
        self.units += 1;
        self.octets += data.len() as u64;
        let first = u64::from(black_box(data).first().copied().unwrap_or(0));
        let word = pts ^ (pad << 56) ^ ((data.len() as u64) << 24) ^ first;
        self.fold = (self.fold ^ word).wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(23);
    }
}

type Shared = Arc<Mutex<Tally>>;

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
static SINK: ElementDesc = desc("countsink", &SINK_PADS, &[]);
const OUT: SrcPad = SrcPad(0);
const IN: SinkPad = SinkPad(0);

struct MemSrc {
    file: Arc<[u8]>,
    pull: bool,
    at: usize,
    tally: Shared,
}

impl Element for MemSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        ctx.publish_serves(Serves::FILE);
        if self.pull {
            ctx.offer_ranges(OUT);
        }
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        if ctx.pulled(OUT) {
            while let Some(Ask { offset, len, tag, mut buf }) = ctx.next_ask(OUT) {
                let from = offset.min(self.file.len() as u64) as usize;
                let size = (len as usize).min(self.file.len() - from).min(buf.memory.capacity());
                buf.memory.as_mut_full()[..size].copy_from_slice(&self.file[from..from + size]);
                buf.memory.set_len(size);
                let mut tally = self.tally.lock().expect("one thread plays");
                tally.reads += 1;
                tally.octets_read += size as u64;
                ctx.serve(OUT, tag, buf);
            }
            return Ok(if ctx.asks_over(OUT) { Flow::Eos } else { Flow::Ok });
        }
        if self.at == self.file.len() {
            return Ok(Flow::Eos);
        }
        let Some(mut buf) = ctx.try_alloc() else { return Ok(Flow::Ok) };
        let size = CHUNK.min(buf.memory.capacity()).min(self.file.len() - self.at);
        buf.memory.as_mut_full()[..size].copy_from_slice(&self.file[self.at..self.at + size]);
        buf.memory.set_len(size);
        ctx.out(OUT).push(buf);
        self.at += size;
        let mut tally = self.tally.lock().expect("one thread plays");
        tally.reads += 1;
        tally.octets_read += size as u64;
        Ok(Flow::Ok)
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if matches!(event, Event::FlushStart) && !ctx.pulled(OUT) {
            let to_byte = ctx.seek_target().map_or(0, |target| target.to_byte);
            self.at = to_byte.min(self.file.len() as u64) as usize;
        }
        Ok(())
    }
}

struct CountSink {
    pad: u64,
    tally: Shared,
}

impl Element for CountSink {
    fn desc(&self) -> &'static ElementDesc {
        &SINK
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let mut tally = self.tally.lock().expect("one thread plays");
        while let Some(buf) = inputs.pop() {
            tally.unit(self.pad, buf.pts.0, buf.memory.data());
        }
        Ok(Flow::Ok)
    }
}

/// The open the player makes, its reads counted.
fn open(file: &[u8], tally: &mut Tally) -> Opened {
    let mut needs = Vec::with_capacity(64);
    let mut at = OpenAt::new(file.len() as u64, Want::PLAYBACK, Caps::default());
    let opened = drive_slice_log(&mut at, file, &mut needs).expect("the file opens");
    tally.reads += needs.len() as u64;
    tally.octets_read += needs.iter().map(|need| need.len as u64).sum::<u64>();
    opened
}

fn read(file: &[u8], opened: &Opened, tally: &mut Tally) {
    match opened.index().parts() {
        parts::Index::Mp4(tables) => {
            let mut reader = Mp4Reader::shared(Arc::clone(tables));
            let pool = Pool::new(CHUNK);
            let mut drain = |reader: &mut Mp4Reader| {
                while let Some(sample) = reader.next_sample() {
                    tally.unit(sample.track_index as u64, sample.pts as u64, sample.payload.data());
                }
            };
            for piece in file.chunks(CHUNK) {
                let mut memory = pool.acquire();
                memory.as_mut_full()[..piece.len()].copy_from_slice(piece);
                memory.set_len(piece.len());
                reader.push(memory);
                drain(&mut reader);
            }
            reader.finish();
            drain(&mut reader);
        }
        _ => {
            let mut reader = MatroskaReader::new();
            for piece in file.chunks(CHUNK) {
                reader.push(piece).expect("the file reads");
                while let Some(frame) = reader.next_frame() {
                    let pts = if frame.pts_ns == PTS_NONE { u64::MAX } else { frame.pts_ns };
                    tally.unit(frame.track_number, pts, &frame.data);
                    reader.recycle(frame.data);
                }
            }
        }
    }
}

/// The file through `memsrc ! demux ! countsink...` a pass at a time, on this thread.
fn play(file: &Arc<[u8]>, opened: &Opened, way: Way, tally: &Shared) -> Result<(), Error> {
    let clock = MockClock::new();
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let mut pipeline = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
    let src = pipeline.add(MemSrc {
        file: Arc::clone(file),
        pull: way != Way::Push,
        at: 0,
        tally: Arc::clone(tally),
    });
    pipeline.set_element_pool(src, CHUNK, 8);
    let demux = build::demuxer_from_source(&mut pipeline, src, OUT, opened, false, EXACT_MAX)
        .expect("the demuxer builds");
    for (pad, added) in pipeline.preroll()?.srcs.iter().enumerate() {
        let sink = pipeline.add(CountSink { pad: pad as u64, tally: Arc::clone(tally) });
        pipeline.link(demux.src(added.pad), sink.sink(IN))?;
    }
    let mut run = pipeline.step(shared)?;
    let control = pipeline.control();
    let seeks = if way == Way::Seek { SEEKS } else { 0 };
    let (mut sought, mut next_at) = (0, PLAYED);
    loop {
        if sought < seeks && tally.lock().expect("one thread plays").units >= next_at {
            // all over the file, the last near its end
            let part = if sought + 1 == seeks { 990 } else { u64::from(sought * 377 % 980) };
            let mode = [SeekMode::Keyframe, SeekMode::Accurate][sought as usize % 2];
            control
                .seek(Timestamp(opened.duration_ns / 1000 * part), mode)
                .expect("the pipeline seeks");
            sought += 1;
            next_at = tally.lock().expect("one thread plays").units + PLAYED;
        }
        let mut idle = true;
        for group in 0..run.groups() {
            if run.ready(group) {
                run.pass(group)?;
                idle = false;
            }
        }
        if idle {
            match run.next_deadline() {
                Some(at) if at > clock.now() => clock.advance(Timestamp(at.0 - clock.now().0)),
                Some(_) => {}
                None => break,
            }
        }
    }
    run.finish().map(drop)
}

/// `perf stat` at the other end of two pipes, counting between `enable` and `disable`.
struct Counter {
    control: File,
    ack: File,
}

impl Counter {
    fn new() -> Option<Self> {
        let paths = std::env::var("PF_BENCH_CONTROL").ok()?;
        let (control, ack) = paths.split_once(',').expect("two pipes by a comma");
        let control = File::options().write(true).open(control).expect("the control pipe opens");
        Some(Self { control, ack: File::open(ack).expect("the ack pipe opens") })
    }

    fn say(&mut self, word: &[u8]) {
        self.control.write_all(word).expect("perf reads");
        let mut ack = [0u8; 5];
        self.ack.read_exact(&mut ack).expect("perf answers");
    }
}

fn once(file: &Arc<[u8]>, opened: Option<&Opened>, way: Way) -> Tally {
    let mut tally = Tally::default();
    match (way, opened) {
        (Way::Open, _) => {
            black_box(open(file, &mut tally));
        }
        (Way::Read, Some(opened)) => read(file, opened, &mut tally),
        (_, Some(opened)) => {
            let shared = Shared::default();
            play(file, opened, way, &shared).expect("the file plays");
            tally = *shared.lock().expect("one thread plays");
        }
        (_, None) => unreachable!("only an open goes without one"),
    }
    tally
}

fn bench(name: &str, file: &Arc<[u8]>, filter: &str, counter: &mut Option<Counter>) {
    for (way, called) in WAYS {
        let label = format!("{name}/{called}");
        if !label.contains(filter) {
            continue;
        }
        let opened = (way != Way::Open).then(|| open(file, &mut Tally::default()));
        let mut best = f64::MAX;
        for round in 0..ROUNDS {
            let last = round + 1 == ROUNDS;
            let (calls, octets, live) =
                (ALLOCATIONS.load(Relaxed), ALLOCATED.load(Relaxed), LIVE.load(Relaxed));
            PEAK.store(live, Relaxed);
            counter.iter_mut().filter(|_| last).for_each(|counter| counter.say(b"enable\n"));
            let from = Instant::now();
            let tally = once(file, opened.as_ref(), way);
            best = best.min(from.elapsed().as_secs_f64());
            counter.iter_mut().filter(|_| last).for_each(|counter| counter.say(b"disable\n"));
            if last {
                println!(
                    "{label:<28} {:8.3} ms units {} octets {} reads {} read {} allocs {} allocated {} \
                     peak {} out {:016x}",
                    best * 1e3,
                    tally.units,
                    tally.octets,
                    tally.reads,
                    tally.octets_read,
                    ALLOCATIONS.load(Relaxed) - calls,
                    ALLOCATED.load(Relaxed) - octets,
                    PEAK.load(Relaxed) - live,
                    tally.fold,
                );
            }
        }
    }
}

type Make = fn() -> Vec<u8>;

const MADE: [(&str, Make); 7] = [
    ("tiny_fragments", || made::tiny_fragments(200_000)),
    ("rows_past_mdats", || made::rows_past_mdats(32, 1_390_000)),
    ("many_samples", || made::many_samples(500_000)),
    ("small_blocks", || made::small_blocks(500_000, Stored::Plain)),
    ("stripped", || made::small_blocks(200_000, Stored::Stripped)),
    ("zlib_lines", || made::small_blocks(100_000, Stored::Zlib)),
    ("laced", || made::laced(50_000)),
];

fn main() {
    let filter = std::env::args().skip(1).find(|arg| !arg.starts_with("--")).unwrap_or_default();
    let case = filter.split('/').next().unwrap_or_default();
    let mut counter = Counter::new();
    for (name, make) in MADE.iter().filter(|(name, _)| name.contains(case)) {
        bench(name, &Arc::from(make()), &filter, &mut counter);
    }
    let Some(dir) = std::env::var_os("PF_BENCH_DIR") else { return };
    let entries = std::fs::read_dir(dir).expect("PF_BENCH_DIR is a directory");
    let mut paths: Vec<_> = entries.map(|entry| entry.expect("it lists").path()).collect();
    paths.sort_unstable();
    for path in paths {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if name.contains(case) {
            let file = Arc::from(std::fs::read(&path).expect("the file reads"));
            bench(&name, &file, &filter, &mut counter);
        }
    }
}
