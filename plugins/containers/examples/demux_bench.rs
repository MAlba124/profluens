//! Times a file through its demuxer, opened as the player opens it, with every track linked to a
//! sink that drops what it gets. On one thread, the reads timed apart from the demuxing.
//!     cargo run --release -p profluens-containers --example demux_bench -- FILE...
//!     [--mode push|pull|ordered|file] [--chunk N] [--runs N] [--check]
//! pull, the default, is how the player reads Matroska and MP4. ordered pulls as from a disk that
//! seeks. file reads through filesrc and the reactor on the threads a player has, so its demux
//! time is the whole run's and its reads are not counted. Compare its CPU time, which is steadier.
//! --stored takes H.264 and HEVC units as stored, as a VA-API decoder linked straight to the
//! demuxer does. The player of lib/play has a PlaybackBuffer between them and gets Annex B.
//! --hold keeps the last N buffers of each track, as a slow consumer does.
//! --check hashes what comes out in place of timing it, to compare two builds. The buffers with
//! their side data, format changes, tags and the final index are in it. Gaps, bus messages and the
//! order of the tracks to each other are not. A pushed run may publish another index than
//! a pulled one, so compare one mode.
//! The peak is the most the process held for any file so far, so compare one file a process.

// A command line tool, not an element. It allocates and reads the file it is given.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::collections::VecDeque;
use std::fmt;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use profluens_core::batch::Inputs;
use profluens_core::buffer::Buffer;
use profluens_core::clock::{Clock, MockClock};
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::fetch::{FileError, drive_file};
use profluens_core::format::OfferDesc;
use profluens_core::id::{ElementId, SinkPad, SrcPad};
use profluens_core::io::IoError;
use profluens_core::log::DebugSpec;
use profluens_core::memory::EXACT_MAX;
use profluens_core::pipeline::{Pipeline, Serves};
use profluens_core::pull::Ask;
use profluens_core::sched::Outcome;
use profluens_core::time::Timestamp;
use profluens_core_elements::io::FileSrc;
use profluens_probe::pipeline::{BuildError, Out, demuxer_from_source, route};
use profluens_probe::{Caps, OpenAt, OpenError, Opened, Want};

#[path = "common/damage.rs"]
mod damage;

const USAGE: &str = "usage: demux_bench FILE... [--mode push|pull|ordered|file] [--chunk N] [--runs N] [--check] [--stored] [--hold N]";
/// The pool filesrc gets, the pipeline's default. Pulled ranges come from the demuxer's own.
const SRC_SLOTS: u32 = 64;
const SRC_SLOT: usize = 128 << 10;
const STALL_LOOK: Duration = Duration::from_millis(200);

#[derive(Debug)]
enum BenchError {
    Run(damage::RunError),
    Usage,
    File(std::io::Error),
    Open(FileError<OpenError>),
    Build(BuildError),
    Pipeline(Error),
    /// Nothing is left to run and a group has not ended.
    Unended,
}

impl fmt::Display for BenchError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BenchError::Run(error) => write!(out, "{error}"),
            BenchError::Usage => out.write_str(USAGE),
            BenchError::File(error) => write!(out, "file, {error}"),
            BenchError::Open(error) => write!(out, "open, {error}"),
            BenchError::Build(error) => write!(out, "build, {error}"),
            BenchError::Pipeline(error) => write!(out, "pipeline, {error}"),
            BenchError::Unended => out.write_str("a group did not end"),
        }
    }
}

impl std::error::Error for BenchError {}

impl From<damage::RunError> for BenchError {
    fn from(error: damage::RunError) -> BenchError {
        BenchError::Run(error)
    }
}

impl From<Error> for BenchError {
    fn from(error: Error) -> BenchError {
        BenchError::Pipeline(error)
    }
}

/// Where the demuxer gets its bytes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Push,
    Pull,
    /// Pulled, the source reading one range after another.
    Ordered,
    /// The real file source.
    File,
}

struct Args {
    paths: Vec<String>,
    mode: Mode,
    chunk: usize,
    runs: usize,
    check: bool,
    stored: bool,
    hold: usize,
}

fn parse_args(mut given: impl Iterator<Item = String>) -> Result<Args, BenchError> {
    let mut args = Args {
        paths: Vec::new(),
        mode: Mode::Pull,
        chunk: SRC_SLOT,
        runs: 5,
        check: false,
        stored: false,
        hold: 0,
    };
    while let Some(arg) = given.next() {
        let mut number = || {
            let value = given.next().and_then(|value| value.parse().ok());
            value.filter(|count: &usize| *count > 0).ok_or(BenchError::Usage)
        };
        match arg.as_str() {
            "--chunk" => args.chunk = number()?,
            "--runs" => args.runs = number()?,
            "--check" => args.check = true,
            "--stored" => args.stored = true,
            "--hold" => args.hold = number()?,
            "--mode" => match given.next().as_deref() {
                Some("push") => args.mode = Mode::Push,
                Some("pull") => args.mode = Mode::Pull,
                Some("ordered") => args.mode = Mode::Ordered,
                Some("file") => args.mode = Mode::File,
                _ => return Err(BenchError::Usage),
            },
            _ if arg.starts_with("--") => return Err(BenchError::Usage),
            _ => args.paths.push(arg),
        }
    }
    if args.paths.is_empty() { Err(BenchError::Usage) } else { Ok(args) }
}

/// Written by the elements of one run, in file mode from several threads.
#[derive(Default)]
struct Tally {
    read_ns: AtomicU64,
    read_bytes: AtomicU64,
    reads: AtomicU64,
    samples: AtomicU64,
    sample_bytes: AtomicU64,
    /// The hashes of the sinks, summed as each ends.
    hash: AtomicU64,
}

static BYTES: [OfferDesc; 1] = [OfferDesc::any("bytes")];

static ANY: [OfferDesc; 1] = [OfferDesc::wildcard()];
/// The stored families ahead of the Annex B ones. One that takes any family asks for Annex B.
static STORED: [OfferDesc; 4] = [
    OfferDesc::any("h264/avcc"),
    OfferDesc::any("h264/annexb"),
    OfferDesc::any("h265/hvcc"),
    OfferDesc::any("h265/annexb"),
];
static STORED_PADS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &STORED }];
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

static SRC: ElementDesc = desc("benchsrc", &[], &SRC_PADS);
static SINK: ElementDesc = desc("benchsink", &SINK_PADS, &[]);
static STORED_SINK: ElementDesc = desc("storedsink", &STORED_PADS, &[]);
const OUT: SrcPad = SrcPad(0);

struct BenchSrc {
    file: File,
    len: u64,
    mode: Mode,
    chunk: usize,
    at: u64,
    tally: Arc<Tally>,
}

impl BenchSrc {
    /// Fills `buf` with up to `want` bytes from `from`, fewer at the end of the file.
    fn fill(&self, buf: &mut Buffer, from: u64, want: usize) -> Result<usize, Error> {
        let start = Instant::now();
        let want = want.min(buf.memory.capacity());
        let mut got = 0;
        while got < want {
            match self.file.read_at(&mut buf.memory.as_mut_full()[got..want], from + got as u64) {
                Ok(0) => break,
                Ok(count) => got += count,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => {
                    let kind = IoError::Os(error.raw_os_error().unwrap_or(0));
                    return Err(Error::Io { what: "read the file", kind });
                }
            }
        }
        buf.memory.set_len(got);
        self.tally.read_bytes.fetch_add(got as u64, Ordering::Relaxed);
        self.tally.reads.fetch_add(1, Ordering::Relaxed);
        self.tally.read_ns.fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
        Ok(got)
    }
}

impl Element for BenchSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC
    }

    fn preroll(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        ctx.publish_serves(Serves::FILE);
        Ok(())
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        ctx.publish_serves(Serves::FILE);
        if self.mode != Mode::Push {
            ctx.offer_ranges(OUT);
            ctx.serve_in_order(OUT, self.mode == Mode::Ordered);
        }
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        if ctx.pulled(OUT) {
            while let Some(Ask { offset, len, tag, mut buf }) = ctx.next_ask(OUT) {
                self.fill(&mut buf, offset, len as usize)?;
                ctx.serve(OUT, tag, buf);
            }
            return Ok(if ctx.asks_over(OUT) { Flow::Eos } else { Flow::Ok });
        }
        if self.at >= self.len {
            return Ok(Flow::Eos);
        }
        let Some(mut buf) = ctx.try_alloc() else {
            return Ok(Flow::Ok);
        };
        let got = self.fill(&mut buf, self.at, self.chunk)?;
        if got == 0 {
            return Ok(Flow::Eos);
        }
        buf.pts = if self.at == 0 { Timestamp::ZERO } else { Timestamp::NONE };
        ctx.out(OUT).push(buf);
        self.at += got as u64;
        Ok(Flow::Ok)
    }
}

struct BenchSink {
    tally: Arc<Tally>,
    check: bool,
    hash: u64,
    stored: bool,
    hold: usize,
    held: VecDeque<Buffer>,
}

/// FNV-1a a word at a time, `bytes` ending in a word padded with zeros.
fn hashed(mut hash: u64, words: [u64; 5], bytes: &[u8]) -> u64 {
    let mut take = |word: u64| hash = (hash ^ word).wrapping_mul(0x100_0000_01B3).rotate_left(29);
    words.into_iter().for_each(&mut take);
    let (whole, rest) = bytes.as_chunks::<8>();
    whole.iter().for_each(|word| take(u64::from_le_bytes(*word)));
    let mut last = [0; 8];
    last[..rest.len()].copy_from_slice(rest);
    take(u64::from_le_bytes(last));
    hash
}

impl Element for BenchSink {
    fn desc(&self) -> &'static ElementDesc {
        if self.stored { &STORED_SINK } else { &SINK }
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let (mut samples, mut bytes) = (0, 0);
        while let Some(buf) = inputs.pop() {
            samples += 1;
            bytes += buf.memory.len() as u64;
            if self.check {
                let (data, flags) = (buf.memory.data(), u64::from(buf.flags.0));
                let words = [buf.pts.0, buf.dts.0, buf.duration.0, flags, data.len() as u64];
                self.hash = hashed(self.hash, words, data);
                let side = buf.memory.side();
                if !side.is_empty() {
                    self.hash = hashed(self.hash, [side.len() as u64; 5], side);
                }
            }
            if self.hold > 0 {
                self.held.truncate(self.hold - 1);
                self.held.push_front(buf);
            }
        }
        self.tally.samples.fetch_add(samples, Ordering::Relaxed);
        self.tally.sample_bytes.fetch_add(bytes, Ordering::Relaxed);
        Ok(Flow::Ok)
    }

    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        match event {
            Event::Eos => {
                self.tally.hash.fetch_add(self.hash, Ordering::Relaxed);
            }
            Event::FormatChange(format) if self.check => {
                let fields = format!("{:?} {:?}", format.family, format.fields());
                self.hash = hashed(self.hash, [1; 5], fields.as_bytes());
            }
            Event::Tags(tags) if self.check => {
                for (key, value) in tags.iter() {
                    self.hash = hashed(self.hash, [2; 5], key.as_bytes());
                    self.hash = hashed(self.hash, [3; 5], value.as_bytes());
                }
                for picture in tags.pictures() {
                    self.hash = hashed(self.hash, [4; 5], picture.data.data());
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// The pad of every track, the streams the demuxer describes, then the pads it always has.
fn outs(pipeline: &Pipeline, demux: ElementId, opened: &Opened) -> Vec<Out> {
    let streams = (0..pipeline.streams(demux).len()).map(|at| Out::Stream(at as u32));
    let fixed = opened.tracks.iter().filter_map(|track| route(pipeline, demux, opened, track));
    streams.chain(fixed.filter(|out| matches!(out, Out::Pad(_)))).collect()
}

#[derive(Default)]
struct Timed {
    open_ns: u64,
    build_ns: u64,
    drive_ns: u64,
    read_ns: u64,
}

fn run(path: &str, args: &Args, tally: &Arc<Tally>) -> Result<(Timed, String), BenchError> {
    let file = File::open(path).map_err(BenchError::File)?;
    let len = file.metadata().map_err(BenchError::File)?.len();
    let start = Instant::now();
    let opened = drive_file(&mut OpenAt::new(len, Want::PLAYBACK, Caps::default()), &file)
        .map_err(BenchError::Open)?;
    let open_ns = start.elapsed().as_nanos() as u64;

    let start = Instant::now();
    let clock = MockClock::new();
    let on_clock: Arc<dyn Clock> = Arc::new(clock.clone());
    let mut pipeline = match args.mode {
        Mode::File => profluens_reactor::pipeline(),
        _ => Pipeline::with(DebugSpec::default(), false, Arc::clone(&on_clock)),
    };
    pipeline.set_select_all(false);
    let (mode, chunk) = (args.mode, args.chunk);
    let (src, pad) = match mode {
        Mode::File => (pipeline.add(FileSrc::new(path)), FileSrc::OUT),
        _ => {
            let src =
                pipeline.add(BenchSrc { file, len, mode, chunk, at: 0, tally: Arc::clone(tally) });
            pipeline.set_element_pool(src, chunk.max(SRC_SLOT), SRC_SLOTS);
            (src, OUT)
        }
    };
    let demux = demuxer_from_source(&mut pipeline, src, pad, &opened, false, EXACT_MAX)
        .map_err(BenchError::Build)?;
    pipeline.preroll()?;
    let outs = outs(&pipeline, demux, &opened);
    for (at, out) in outs.iter().enumerate() {
        let family = match out {
            Out::Stream(stream) => {
                pipeline.streams(demux).get(*stream as usize).map(|info| info.codec)
            }
            Out::Pad(_) => None,
        };
        let nal = family.is_some_and(|family| STORED.iter().any(|offer| offer.family == family));
        let pad = out.pad(&mut pipeline, demux)?;
        let sink = pipeline.add(BenchSink {
            tally: Arc::clone(tally),
            check: args.check,
            hash: at as u64,
            stored: args.stored && nal,
            hold: args.hold,
            held: VecDeque::new(),
        });
        pipeline.link(demux.src(pad), sink.sink(SinkPad(0)))?;
    }
    let label = format!("{} {} tracks", opened.kind.label(), outs.len());
    let tap = pipeline.tap_handle();
    let hash_index = || {
        if let Some(index) = tap.index(demux).filter(|_| args.check) {
            let text = format!("{index:?}");
            tally.hash.fetch_add(hashed(0, [5; 5], text.as_bytes()), Ordering::Relaxed);
        }
    };
    if args.mode == Mode::File {
        let build_ns = start.elapsed().as_nanos() as u64;
        pipeline.set_stall_look(Some(STALL_LOOK));
        let start = Instant::now();
        let ran = pipeline.run();
        let drive_ns = start.elapsed().as_nanos() as u64;
        damage::outcome(ran, pipeline.bus())?;
        hash_index();
        // filesrc counts none of its reads here, the file is read once
        tally.read_bytes.store(len, Ordering::Relaxed);
        return Ok((Timed { open_ns, build_ns, drive_ns, read_ns: 0 }, label));
    }
    let mut run = pipeline.step(on_clock)?;
    let build_ns = start.elapsed().as_nanos() as u64;

    let start = Instant::now();
    loop {
        let mut idle = true;
        for group in 0..run.groups() {
            if run.ready(group) {
                idle = false;
                run.pass(group)?;
            }
        }
        if !idle {
            continue;
        }
        match run.next_deadline() {
            Some(at) if at > clock.now() => clock.advance(Timestamp(at.0 - clock.now().0)),
            Some(_) => {}
            None => break,
        }
    }
    let drive_ns = start.elapsed().as_nanos() as u64;
    // kept by the run and given by finish
    let _ = run.check_stall();
    let ended = (0..run.groups()).all(|group| run.outcome(group) == Some(Outcome::Exit));
    let ran = run.finish();
    damage::outcome(ran.map(|_| ()), pipeline.bus())?;
    if !ended {
        return Err(BenchError::Unended);
    }
    hash_index();
    let read_ns = tally.read_ns.load(Ordering::Relaxed);
    Ok((Timed { open_ns, build_ns, drive_ns, read_ns }, label))
}

/// User and system time of the process, to the 10 ms a tick of /proc takes.
fn cpu_ms() -> u64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let after = stat.rsplit(')').next().unwrap_or_default();
    let ticks =
        after.split_whitespace().skip(11).take(2).filter_map(|word| word.parse::<u64>().ok());
    ticks.sum::<u64>() * 10
}

/// The most the process held resident, over every file so far.
fn peak_mb() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let line = status.lines().find_map(|line| line.strip_prefix("VmHWM:"));
    let kb = line.and_then(|line| line.split_whitespace().next()?.parse::<u64>().ok());
    kb.unwrap_or(0) >> 10
}

fn median(runs: &[Timed], of: impl Fn(&Timed) -> u64) -> f64 {
    let mut values: Vec<u64> = runs.iter().map(of).collect();
    values.sort_unstable();
    values[values.len() / 2] as f64
}

fn bench(path: &str, args: &Args) -> Result<(), BenchError> {
    if args.check {
        let tally = Arc::new(Tally::default());
        let (_, label) = run(path, args, &tally)?;
        let of = |cell: &AtomicU64| cell.load(Ordering::Relaxed);
        println!("{:016x} {:>8} samples  {label}  {path}", of(&tally.hash), of(&tally.samples));
        return Ok(());
    }
    let mut runs = Vec::new();
    let mut cpu_before = 0;
    let (mut tally, mut label) = (Arc::new(Tally::default()), String::new());
    // the first run warms the page cache and is not counted
    for turn in 0..=args.runs {
        tally = Arc::new(Tally::default());
        let (timed, kind) = run(path, args, &tally)?;
        label = kind;
        match turn {
            0 => cpu_before = cpu_ms(),
            _ => runs.push(timed),
        }
    }
    let count = |cell: &AtomicU64| cell.load(Ordering::Relaxed) as f64;
    let demux_ns = median(&runs, |timed| timed.drive_ns - timed.read_ns);
    let name = path.rsplit('/').next().unwrap_or(path);
    println!(
        "{label:<16} open {:>8.2} ms  build {:>7.2} ms  read {:>7.1} ms  demux {:>7.1} ms  \
         {:>6.0} ns/sample  {:>6.1} GB/s  {:>8} samples {:>7.0} B avg  {:>6} reads  {:>5.1}% out  cpu {:>5} ms  peak {:>4} MB  {name}",
        median(&runs, |timed| timed.open_ns) / 1e6,
        median(&runs, |timed| timed.build_ns) / 1e6,
        median(&runs, |timed| timed.read_ns) / 1e6,
        demux_ns / 1e6,
        demux_ns / count(&tally.samples).max(1.0),
        count(&tally.read_bytes) / demux_ns.max(1.0),
        count(&tally.samples),
        count(&tally.sample_bytes) / count(&tally.samples).max(1.0),
        count(&tally.reads),
        100.0 * count(&tally.sample_bytes) / count(&tally.read_bytes).max(1.0),
        (cpu_ms() - cpu_before) / args.runs as u64,
        peak_mb(),
    );
    Ok(())
}

fn main() -> ExitCode {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::from(2);
        }
    };
    let mut code = ExitCode::SUCCESS;
    for path in &args.paths {
        if let Err(error) = bench(path, &args) {
            println!("FAILED {error}  {path}");
            code = ExitCode::FAILURE;
        }
    }
    code
}
