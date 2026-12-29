//! Benchmarks startup, seeking, scrubbing, and frame reframing replicating fhs-core/streamer.
//! Measures cold (POSIX_FADV_DONTNEED) and warm performance alongside the raw NVMe pread floor.

#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::fmt;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use profluens_codec_parsers::config::{self, NalCodec, NalPrefix};
use profluens_core::batch::Inputs;
use profluens_core::buffer::{Buffer, BufferFlags};
use profluens_core::bus::BusMessage;
use profluens_core::command::{CommandError, Control};
use profluens_core::counters::TapHandle;
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::fetch::Fetch;
use profluens_core::format::{ConstraintDesc, FieldDesc, OfferDesc};
use profluens_core::id::{ElementId, SinkPad};
use profluens_core::level::Limit;
use profluens_core::pipeline::{SeekMode, SeekPlan};
use profluens_core::time::Timestamp;
use profluens_probe::pipeline::{demuxer, route};
use profluens_probe::{Caps, OpenAt, OpenError, Opened, TrackKind, Want};

const POOL_SLOT_BYTES: usize = 128 << 10;
const POOL_SLOTS: u32 = 1024;
const SINK_SLOT_BYTES: usize = 4 << 10;
const SINK_LINK_LIMIT: Timestamp = Timestamp::from_secs(6);
const BUFFER_TARGET_NS: u64 = 2_000_000_000;
const SCRUB_HOLD_MS: u64 = 150;
const REFRAME_LIMIT: u64 = 2000;

static WILDCARD_OFFERS: [OfferDesc; 1] = [OfferDesc::wildcard()];
const fn any_field(field: &'static str) -> FieldDesc {
    FieldDesc { field, allowed: ConstraintDesc::Any, preferred: None }
}
static PICTURE_FIELDS: [FieldDesc; 3] = [
    any_field(profluens_video::format::FIELD_WIDTH),
    any_field(profluens_video::format::FIELD_HEIGHT),
    any_field("duration"),
];
static STREAMER_VIDEO_OFFERS: [OfferDesc; 2] =
    [OfferDesc::wildcard(), OfferDesc { family: "h264/annexb", fields: &PICTURE_FIELDS }];
static STORED_VIDEO_OFFERS: [OfferDesc; 10] = [
    OfferDesc::any("h264/avcc"),
    OfferDesc::any("h265/hvcc"),
    OfferDesc { family: "h264/annexb", fields: &PICTURE_FIELDS },
    OfferDesc::any("h265/annexb"),
    OfferDesc::any("av1"),
    OfferDesc::any("vp9"),
    OfferDesc::any("vp8"),
    OfferDesc::any("mpeg4/asp"),
    OfferDesc::any("mpeg2"),
    OfferDesc::any("bytes"),
];
static STREAMER_PADS: [PadDesc; 3] = [
    PadDesc { name: "video", offers: &STREAMER_VIDEO_OFFERS },
    PadDesc { name: "audio", offers: &WILDCARD_OFFERS },
    PadDesc { name: "text", offers: &WILDCARD_OFFERS },
];
static STORED_PADS: [PadDesc; 3] = [
    PadDesc { name: "video", offers: &STORED_VIDEO_OFFERS },
    PadDesc { name: "audio", offers: &WILDCARD_OFFERS },
    PadDesc { name: "text", offers: &WILDCARD_OFFERS },
];
static STREAMER_DESC: ElementDesc = ElementDesc {
    name: "bench_streamer_sink",
    sinks: &STREAMER_PADS,
    srcs: &[],
    props: &[],
    sched: SchedHint::Active,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: None,
    io: false,
    couplings: &[],
};
static STORED_DESC: ElementDesc = ElementDesc {
    name: "bench_stored_sink",
    sinks: &STORED_PADS,
    srcs: &[],
    props: &[],
    sched: SchedHint::Active,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: None,
    io: false,
    couplings: &[],
};

#[derive(Debug)]
enum BenchError {
    /// Runs that failed or warned, each told on stderr.
    Damaged {
        count: usize,
    },
    Io(std::io::Error),
    Open(String),
    Pipeline(String),
    Timeout(&'static str),
}

impl BenchError {
    /// The file is at fault, not a mark the bench waited for.
    fn is_damage(&self) -> bool {
        matches!(self, BenchError::Damaged { .. })
    }
}

impl fmt::Display for BenchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BenchError::Damaged { count } => {
                write!(
                    formatter,
                    "damaged input, {count} warnings or failed runs, some is left out"
                )
            }
            BenchError::Io(err) => write!(formatter, "io error {err}"),
            BenchError::Open(msg) => write!(formatter, "open error {msg}"),
            BenchError::Pipeline(msg) => write!(formatter, "pipeline error {msg}"),
            BenchError::Timeout(what) => write!(formatter, "timeout waiting for {what}"),
        }
    }
}

impl From<std::io::Error> for BenchError {
    fn from(err: std::io::Error) -> Self {
        BenchError::Io(err)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SinkMode {
    StartAndSeek,
    ReframeAnnexB(NalCodec),
    ReframeStored(NalCodec),
}

struct SinkShared {
    lock: Mutex<SinkSnapshot>,
    ready: Condvar,
    hold_after_first: AtomicBool,
    target_pts_ns: AtomicU64,
    frame_limit: AtomicU64,
}

#[derive(Default, Clone, Copy)]
struct SinkSnapshot {
    flush_gen: u64,
    flush_at: Option<Instant>,
    first_video_at: Option<Instant>,
    first_video_pts: Option<u64>,
    target_video_at: Option<Instant>,
    buffered_2s_at: Option<Instant>,
    video_frames: u64,
    audio_frames: u64,
    text_frames: u64,
    lead_frames: u64,
    reframed_bytes: u64,
    finished: bool,
    finished_at: Option<Instant>,
}

impl SinkShared {
    fn new(hold_after_first: bool, frame_limit: u64) -> Arc<Self> {
        Arc::new(Self {
            lock: Mutex::new(SinkSnapshot::default()),
            ready: Condvar::new(),
            hold_after_first: AtomicBool::new(hold_after_first),
            target_pts_ns: AtomicU64::new(0),
            frame_limit: AtomicU64::new(frame_limit),
        })
    }

    fn reset_for_seek(&self, target_ns: u64, hold_after_first: bool) -> u64 {
        self.hold_after_first.store(hold_after_first, Ordering::Release);
        self.target_pts_ns.store(target_ns, Ordering::Release);
        let mut guard = self.lock.lock().unwrap_or_else(|poison| poison.into_inner());
        let expected_gen = guard.flush_gen + 1;
        guard.first_video_at = None;
        guard.first_video_pts = None;
        guard.target_video_at = None;
        guard.buffered_2s_at = None;
        guard.lead_frames = 0;
        expected_gen
    }

    fn wait_until(
        &self,
        timeout: Duration,
        predicate: impl Fn(&SinkSnapshot) -> bool,
    ) -> Option<SinkSnapshot> {
        let deadline = Instant::now() + timeout;
        let mut guard = self.lock.lock().unwrap_or_else(|poison| poison.into_inner());
        loop {
            if predicate(&guard) {
                return Some(*guard);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let (next_guard, wait_res) = self
                .ready
                .wait_timeout(guard, remaining)
                .unwrap_or_else(|poison| poison.into_inner());
            guard = next_guard;
            if wait_res.timed_out() {
                return predicate(&guard).then_some(*guard);
            }
        }
    }
}

struct BenchSink {
    shared: Arc<SinkShared>,
    mode: SinkMode,
    holding: bool,
    done: bool,
    nal_len_size: u8,
    nal_ranges: Vec<(usize, usize)>,
    out_scratch: Vec<u8>,
}

impl BenchSink {
    const VIDEO: SinkPad = SinkPad(0);
    const AUDIO: SinkPad = SinkPad(1);
    const TEXT: SinkPad = SinkPad(2);

    fn new(shared: Arc<SinkShared>, mode: SinkMode) -> Self {
        Self {
            shared,
            mode,
            holding: false,
            done: false,
            nal_len_size: 4,
            nal_ranges: Vec::with_capacity(16),
            out_scratch: Vec::with_capacity(256 << 10),
        }
    }

    fn handle_video(&mut self, buf: &Buffer, now: Instant) -> bool {
        if buf.flags.contains(BufferFlags::HEADER) {
            if let SinkMode::ReframeStored(codec) = self.mode {
                let syntax = match codec {
                    NalCodec::H264 => profluens_codec_parsers::rap::NalSyntax::Avc,
                    NalCodec::H265 => profluens_codec_parsers::rap::NalSyntax::Hevc,
                };
                let parsed_len =
                    profluens_codec_parsers::rap::length_size(syntax, buf.memory.data());
                if matches!(parsed_len, 1 | 2 | 4) {
                    self.nal_len_size = parsed_len;
                }
            }
            return false;
        }
        let mut bytes_processed = 0u64;
        match self.mode {
            SinkMode::StartAndSeek => {}
            SinkMode::ReframeAnnexB(codec) => {
                let data = buf.memory.data();
                let scan = config::scan_unit(codec, data, &mut self.nal_ranges);
                if self.out_scratch.len() < scan.kept_len {
                    self.out_scratch.resize(scan.kept_len, 0);
                }
                let written = config::kept_bytes(
                    data,
                    &self.nal_ranges,
                    NalPrefix::Length,
                    0,
                    &mut self.out_scratch[..scan.kept_len],
                );
                bytes_processed = written as u64;
            }
            SinkMode::ReframeStored(codec) => {
                let data = buf.memory.data();
                let mut kept_len = 0usize;
                profluens_codec_parsers::prefixed::for_each(data, self.nal_len_size, |from, to| {
                    let nal = &data[from..to];
                    if !nal.is_empty() && !is_param_set(codec, nal[0]) {
                        kept_len += 4 + nal.len();
                    }
                });
                bytes_processed = kept_len as u64;
            }
        }
        let pts = buf.pts.nanos().unwrap_or(0);
        let limit = self.shared.frame_limit.load(Ordering::Relaxed);
        let target = self.shared.target_pts_ns.load(Ordering::Relaxed);
        let hold = self.shared.hold_after_first.load(Ordering::Acquire);
        let mut guard = self.shared.lock.lock().unwrap_or_else(|poison| poison.into_inner());
        if guard.finished {
            self.done = true;
            return true;
        }
        guard.video_frames += 1;
        guard.reframed_bytes += bytes_processed;
        if guard.first_video_at.is_none() {
            guard.first_video_at = Some(now);
            guard.first_video_pts = Some(pts);
            if hold {
                self.holding = true;
            }
            self.shared.ready.notify_all();
        }
        if guard.target_video_at.is_none() {
            if pts >= target {
                guard.target_video_at = Some(now);
                self.shared.ready.notify_all();
            } else {
                guard.lead_frames += 1;
            }
        }
        if guard.buffered_2s_at.is_none()
            && let Some(first_pts) = guard.first_video_pts
            && pts.saturating_sub(first_pts) >= BUFFER_TARGET_NS
        {
            guard.buffered_2s_at = Some(now);
            self.shared.ready.notify_all();
        }
        if limit > 0 && guard.video_frames >= limit {
            self.done = true;
            guard.finished = true;
            guard.finished_at = Some(now);
            self.shared.ready.notify_all();
            return true;
        }
        false
    }
}

fn is_param_set(codec: NalCodec, first_byte: u8) -> bool {
    matches!(
        codec.kind(first_byte),
        config::NalKind::Vps | config::NalKind::Sps | config::NalKind::Pps
    )
}

impl Element for BenchSink {
    fn desc(&self) -> &'static ElementDesc {
        match self.mode {
            SinkMode::ReframeStored(_) => &STORED_DESC,
            _ => &STREAMER_DESC,
        }
    }

    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        if self.done {
            return Ok(Flow::Eos);
        }
        if self.holding {
            return Ok(Flow::Ok);
        }
        let now = Instant::now();
        while let Some(buf) = inputs.pop() {
            if self.handle_video(&buf, now) {
                return Ok(Flow::Eos);
            }
            if self.holding {
                return Ok(Flow::Ok);
            }
        }
        while let Some(buf) = ctx.pop_input_on(Self::VIDEO) {
            if self.handle_video(&buf, now) {
                return Ok(Flow::Eos);
            }
            if self.holding {
                return Ok(Flow::Ok);
            }
        }
        let mut audio_count = 0u64;
        while ctx.pop_input_on(Self::AUDIO).is_some() {
            audio_count += 1;
        }
        let mut text_count = 0u64;
        while ctx.pop_input_on(Self::TEXT).is_some() {
            text_count += 1;
        }
        if audio_count > 0 || text_count > 0 {
            let mut guard = self.shared.lock.lock().unwrap_or_else(|poison| poison.into_inner());
            guard.audio_frames += audio_count;
            guard.text_frames += text_count;
        }
        Ok(Flow::Ok)
    }

    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if let Event::FlushStart = event {
            self.holding = false;
            self.done = false;
            let mut guard = self.shared.lock.lock().unwrap_or_else(|poison| poison.into_inner());
            guard.flush_gen += 1;
            guard.flush_at = Some(Instant::now());
            guard.first_video_at = None;
            guard.first_video_pts = None;
            guard.target_video_at = None;
            guard.buffered_2s_at = None;
            guard.lead_frames = 0;
            self.shared.ready.notify_all();
        }
        if let Event::Eos = event {
            self.done = true;
            let mut guard = self.shared.lock.lock().unwrap_or_else(|poison| poison.into_inner());
            if !guard.finished {
                guard.finished = true;
                guard.finished_at = Some(Instant::now());
            }
            self.shared.ready.notify_all();
        }
        Ok(())
    }
}

fn evict_file(path: &Path) -> Result<(), BenchError> {
    let file = File::open(path)?;
    profluens_reactor::fadvise(file.as_raw_fd(), 0, 0, profluens_reactor::POSIX_FADV_DONTNEED)?;
    Ok(())
}

fn read_exact_at(file: &File, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut got = 0usize;
    while got < buf.len() {
        match file.read_at(&mut buf[got..], offset + got as u64) {
            Ok(0) => break,
            Ok(bytes) => got += bytes,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(got)
}

fn percentile(sorted: &[f64], pct: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn bench_nvme_floor(path: &Path) -> Result<(), BenchError> {
    let file = File::open(path)?;
    let len = file.metadata()?.len();
    println!(
        "=== 1. NVMe + LUKS Hardware Floor ({}, {:.1} MiB) ===",
        display_name(path),
        len as f64 / 1048576.0
    );
    if len < (64 << 20) {
        println!("  file too small for NVMe floor sweep");
        return Ok(());
    }
    let sizes: &[usize] = &[4 << 10, 64 << 10, 256 << 10, 1 << 20, 2 << 20, 4 << 20];
    let samples = 12usize;
    let mut buf = vec![0u8; 4 << 20];
    println!(
        "  {:>10} {:>10} {:>10} {:>10} {:>12}",
        "size", "cold p50", "cold p90", "warm p50", "cold MiB/s"
    );
    for &size in sizes {
        let mut cold_ms = Vec::with_capacity(samples);
        let mut warm_ms = Vec::with_capacity(samples);
        let stride = (len - size as u64) / (samples as u64 + 1);
        for index in 0..samples {
            let offset = (stride * (index as u64 + 1)) & !4095u64;
            profluens_reactor::fadvise(
                file.as_raw_fd(),
                offset,
                size as u64,
                profluens_reactor::POSIX_FADV_DONTNEED,
            )?;
            let started = Instant::now();
            let got = read_exact_at(&file, offset, &mut buf[..size])?;
            let elapsed = started.elapsed().as_secs_f64() * 1e3;
            if got == size {
                cold_ms.push(elapsed);
            }
            let started_warm = Instant::now();
            let _ = read_exact_at(&file, offset, &mut buf[..size])?;
            warm_ms.push(started_warm.elapsed().as_secs_f64() * 1e3);
        }
        cold_ms.sort_by(f64::total_cmp);
        warm_ms.sort_by(f64::total_cmp);
        let p50_cold = percentile(&cold_ms, 0.50);
        let p90_cold = percentile(&cold_ms, 0.90);
        let p50_warm = percentile(&warm_ms, 0.50);
        let mib_s = (size as f64 / 1048576.0) / (p50_cold / 1e3).max(1e-9);
        println!(
            "  {:>7} KiB {:>7.3} ms {:>7.3} ms {:>7.3} ms {:>10.1}",
            size >> 10,
            p50_cold,
            p90_cold,
            p50_warm,
            mib_s
        );
    }
    let seq_bytes = (64usize << 20).min(len as usize);
    let chunk = 1usize << 20;
    profluens_reactor::fadvise(
        file.as_raw_fd(),
        0,
        seq_bytes as u64,
        profluens_reactor::POSIX_FADV_DONTNEED,
    )?;
    let started = Instant::now();
    let mut at = 0u64;
    while (at as usize) < seq_bytes {
        let want = chunk.min(seq_bytes - at as usize);
        let got = read_exact_at(&file, at, &mut buf[..want])?;
        if got == 0 {
            break;
        }
        at += got as u64;
    }
    let elapsed = started.elapsed().as_secs_f64();
    println!(
        "  sequential cold 64 MiB (1 MiB preads): {:.2} ms ({:.0} MiB/s)\n",
        elapsed * 1e3,
        (at as f64 / 1048576.0) / elapsed.max(1e-9)
    );
    Ok(())
}

fn streamer_sniff(file: &File, len: u64) -> Result<bool, BenchError> {
    let mut prefix = [0u8; profluens_probe::sniff::PREFIX_LEN];
    let got = read_exact_at(file, 0, &mut prefix)?;
    let slice = &prefix[..got];
    if profluens_probe::sniff::probe(slice).is_err() {
        return Ok(false);
    }
    let mut machine =
        OpenAt::new(len, Want::TRACKS, Caps { window: slice.len(), ..Caps::default() });
    let Ok(profluens_core::fetch::Step::Need(_)) = machine.poll() else {
        return Ok(false);
    };
    let buf = machine.buf();
    let copy_len = buf.len().min(slice.len());
    buf[..copy_len].copy_from_slice(&slice[..copy_len]);
    machine.filled(copy_len);
    match machine.poll() {
        Err(OpenError::Unknown(_) | OpenError::Unsupported(_)) => Ok(false),
        _ => Ok(true),
    }
}

struct ProbeTiming {
    elapsed_ms: f64,
    reads: usize,
    bytes: u64,
    needs: Vec<profluens_core::fetch::Need>,
    opened: Opened,
}

fn run_open(path: &Path, want: Want, cold: bool) -> Result<ProbeTiming, BenchError> {
    if cold {
        evict_file(path)?;
    }
    let started = Instant::now();
    let file = File::open(path)?;
    let len = file.metadata()?.len();
    let mut machine = OpenAt::new(len, want, Caps::default());
    let mut needs = Vec::new();
    let mut opened = profluens_core::fetch::drive_file_log(&mut machine, &file, &mut needs)
        .map_err(|err| BenchError::Open(err.to_string()))?;
    opened.shed_head();
    let elapsed_ms = started.elapsed().as_secs_f64() * 1e3;
    let bytes: u64 = needs.iter().map(|need| need.len as u64).sum();
    Ok(ProbeTiming { elapsed_ms, reads: needs.len(), bytes, needs, opened })
}

fn bench_startup_probe(path: &Path) -> Result<Arc<Opened>, BenchError> {
    evict_file(path)?;
    let sniff_start = Instant::now();
    let sniff_file = File::open(path)?;
    let len = sniff_file.metadata()?.len();
    let _ = streamer_sniff(&sniff_file, len)?;
    let cold_sniff_ms = sniff_start.elapsed().as_secs_f64() * 1e3;
    let probe_after_sniff_start = Instant::now();
    let probe_file = sniff_file.try_clone()?;
    let probe_len = probe_file.metadata()?.len();
    let mut machine = OpenAt::new(probe_len, Want::ALL, Caps::default());
    let mut after_needs = Vec::new();
    let mut after_opened =
        profluens_core::fetch::drive_file_log(&mut machine, &probe_file, &mut after_needs)
            .map_err(|err| BenchError::Open(err.to_string()))?;
    after_opened.shed_head();
    let probe_after_sniff_ms = probe_after_sniff_start.elapsed().as_secs_f64() * 1e3;

    let cold_all = run_open(path, Want::ALL, true)?;
    let warm_all = run_open(path, Want::ALL, false)?;
    let cold_playback = run_open(path, Want::PLAYBACK, true)?;
    let warm_playback = run_open(path, Want::PLAYBACK, false)?;
    let want_no_hdr = Want { hdr10plus: false, ..Want::ALL };
    let cold_no_hdr = run_open(path, want_no_hdr, true)?;
    let want_index_only = Want { index: true, ..Want::TRACKS };
    let cold_index_only = run_open(path, want_index_only, true)?;
    let warm_index_only = run_open(path, want_index_only, false)?;

    let opened = &cold_all.opened;
    println!(
        "  [probe] kind={} tracks={} dur={:.1}s chapters={} meta={}",
        opened.kind.label(),
        opened.tracks.len(),
        opened.duration_ns as f64 / 1e9,
        opened.chapter_track().samples.len(),
        meta_label(opened.meta().parts())
    );
    println!(
        "    current sniff + probe (cold)   : sniff {:>6.2} ms + probe {:>6.2} ms = {:>6.2} ms ({} reads, {:.0} KiB)",
        cold_sniff_ms,
        probe_after_sniff_ms,
        cold_sniff_ms + probe_after_sniff_ms,
        after_needs.len() + 1,
        (profluens_probe::sniff::PREFIX_LEN as u64
            + after_needs.iter().map(|n| n.len as u64).sum::<u64>()) as f64
            / 1024.0
    );
    println!(
        "    single-pass Want::ALL  (cold/w): {:>6.2} ms / {:>6.2} ms ({} reads, {:.0} KiB)",
        cold_all.elapsed_ms,
        warm_all.elapsed_ms,
        cold_all.reads,
        cold_all.bytes as f64 / 1024.0
    );
    println!(
        "    single-pass PLAYBACK   (cold/w): {:>6.2} ms / {:>6.2} ms ({} reads, {:.0} KiB)",
        cold_playback.elapsed_ms,
        warm_playback.elapsed_ms,
        cold_playback.reads,
        cold_playback.bytes as f64 / 1024.0
    );
    println!(
        "    single-pass no-hdr10+  (cold)  : {:>6.2} ms ({} reads, {:.0} KiB)",
        cold_no_hdr.elapsed_ms,
        cold_no_hdr.reads,
        cold_no_hdr.bytes as f64 / 1024.0
    );
    println!(
        "    single-pass index-only (cold/w): {:>6.2} ms / {:>6.2} ms ({} reads, {:.0} KiB)",
        cold_index_only.elapsed_ms,
        warm_index_only.elapsed_ms,
        cold_index_only.reads,
        cold_index_only.bytes as f64 / 1024.0
    );
    print!("    Want::ALL reads: ");
    for (idx, need) in cold_all.needs.iter().enumerate() {
        if idx > 0 {
            print!(", ");
        }
        print!("@{}({}K)", need.at, need.len.div_ceil(1024));
    }
    println!();
    Ok(Arc::new(cold_all.opened))
}

fn meta_label(meta: &profluens_probe::parts::Meta) -> &'static str {
    match meta {
        profluens_probe::parts::Meta::None => "none",
        profluens_probe::parts::Meta::Mkv(mkv) if !mkv.chapters.is_empty() => "mkv+chapters",
        profluens_probe::parts::Meta::Mkv(mkv) if !mkv.pictures.is_empty() => "mkv+pics",
        profluens_probe::parts::Meta::Mkv(_) => "mkv",
        profluens_probe::parts::Meta::Moov(_) => "moov",
        profluens_probe::parts::Meta::Ogg(_) => "ogg",
        profluens_probe::parts::Meta::Bare { .. } => "bare",
    }
}

struct BuiltPipe {
    ctl: Arc<Control>,
    tap: TapHandle,
    demux: ElementId,
    filesrc: Option<ElementId>,
    shared: Arc<SinkShared>,
    /// Gives how many times the run warned or failed.
    thread: Option<thread::JoinHandle<usize>>,
    preroll_ms: f64,
    run_started: Instant,
}

impl BuiltPipe {
    fn read_bytes(&self) -> u64 {
        let src = self.filesrc.and_then(|id| self.tap.snapshot(id)).map_or(0, |s| s.bytes_out);
        let demux = self.tap.snapshot(self.demux).map_or(0, |s| s.bytes_in);
        src.max(demux)
    }

    fn stop(mut self) -> Result<(), BenchError> {
        match self.shutdown() {
            0 => Ok(()),
            count => Err(BenchError::Damaged { count }),
        }
    }

    fn shutdown(&mut self) -> usize {
        self.ctl.stop();
        self.thread.take().map_or(0, |handle| handle.join().unwrap_or(1))
    }
}

impl Drop for BuiltPipe {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

fn build_streamer_pipe(
    path: &Path,
    opened: &Opened,
    held: bool,
    sink_mode: SinkMode,
    hold_after_first: bool,
    frame_limit: u64,
) -> Result<BuiltPipe, BenchError> {
    let started = Instant::now();
    let file = File::open(path)?;
    let mut pipeline = profluens_reactor::pipeline();
    pipeline.set_select_all(false);
    pipeline.set_pool(POOL_SLOT_BYTES, POOL_SLOTS);
    let demux = demuxer(&mut pipeline, file, path, opened, held)
        .map_err(|err| BenchError::Pipeline(err.to_string()))?;
    let shared = SinkShared::new(hold_after_first, frame_limit);
    let sink_el = BenchSink::new(Arc::clone(&shared), sink_mode);
    let sink_id = pipeline.add(sink_el);
    pipeline.set_element_pool(sink_id, SINK_SLOT_BYTES, 1);
    pipeline
        .set_link_limit(sink_id, Limit::time(SINK_LINK_LIMIT))
        .map_err(|err| BenchError::Pipeline(err.to_string()))?;
    pipeline.preroll().map_err(|err| BenchError::Pipeline(err.to_string()))?;

    let video_track = opened.tracks.iter().find(|track| track.kind == TrackKind::Video);
    let audio_track = opened.tracks.iter().find(|track| track.kind == TrackKind::Audio);
    let text_track = opened.tracks.iter().find(|track| track.kind == TrackKind::Text);
    for (track_opt, pad) in [
        (video_track, BenchSink::VIDEO),
        (audio_track, BenchSink::AUDIO),
        (text_track, BenchSink::TEXT),
    ] {
        if let Some(track) = track_opt
            && let Some(out) = route(&pipeline, demux, opened, track)
        {
            let src_pad =
                out.pad(&mut pipeline, demux).map_err(|e| BenchError::Pipeline(e.to_string()))?;
            pipeline
                .link(demux.src(src_pad), sink_id.sink(pad))
                .map_err(|e| BenchError::Pipeline(e.to_string()))?;
        }
    }
    let filesrc = pipeline.link_into(demux, SinkPad(0)).map(|(_, el, _)| el);
    let ctl = pipeline.control();
    let tap = pipeline.tap_handle();
    let preroll_ms = started.elapsed().as_secs_f64() * 1e3;
    let run_started = Instant::now();
    let thread = Some(thread::spawn(move || {
        let ran = pipeline.run();
        let mut count = 0;
        while let Some(message) = pipeline.bus().try_recv() {
            if let BusMessage::Warning { error: error @ Error::ElementFailed { .. }, .. } = message
            {
                eprintln!("  warning, {error}");
                count += 1;
            }
        }
        ran.inspect_err(|error| eprintln!("  the run failed, {error}"))
            .map_or(count + 1, |()| count)
    }));
    Ok(BuiltPipe { ctl, tap, demux, filesrc, shared, thread, preroll_ms, run_started })
}

fn bench_pipeline_start(path: &Path, opened: &Opened) -> Result<(), BenchError> {
    for (label, cold) in [("cold", true), ("warm", false)] {
        if cold {
            evict_file(path)?;
        }
        let pipe = build_streamer_pipe(path, opened, false, SinkMode::StartAndSeek, false, 0)?;
        let run_start = pipe.run_started;
        let snap = pipe
            .shared
            .wait_until(Duration::from_secs(10), |s| s.buffered_2s_at.is_some() || s.finished)
            .ok_or(BenchError::Timeout("start 2s buffer"))?;
        let first_ms = snap
            .first_video_at
            .map_or(0.0, |at| at.saturating_duration_since(run_start).as_secs_f64() * 1e3);
        let buf2s_ms = snap
            .buffered_2s_at
            .map_or(0.0, |at| at.saturating_duration_since(run_start).as_secs_f64() * 1e3);
        let read_kib = pipe.read_bytes() as f64 / 1024.0;
        println!(
            "  [start {label}] preroll {:>5.2} ms | first video {:>6.2} ms | 2s buf {:>6.2} ms | read {:.0} KiB",
            pipe.preroll_ms, first_ms, buf2s_ms, read_kib
        );
        pipe.stop()?;
    }

    if opened.duration_ns > 10_000_000_000 {
        evict_file(path)?;
        let target_ns = opened.duration_ns * 3 / 10;
        let pipe = build_streamer_pipe(path, opened, true, SinkMode::StartAndSeek, false, 0)?;
        let run_start = pipe.run_started;
        let bytes_before_seek = pipe.read_bytes();
        let mut carried = None;
        for _ in 0..200 {
            match pipe.ctl.seek_when_ready(Timestamp(target_ns), SeekMode::Keyframe) {
                Some(Ok(SeekPlan::Seek { .. })) => {
                    carried = Some(());
                    break;
                }
                _ => thread::sleep(Duration::from_millis(1)),
            }
        }
        let seek_issued_bytes = pipe.read_bytes();
        if carried.is_some() {
            let snap = pipe
                .shared
                .wait_until(Duration::from_secs(10), |s| {
                    s.flush_gen >= 1 && s.first_video_at.is_some()
                })
                .ok_or(BenchError::Timeout("resume seek"))?;
            let first_ms = snap
                .first_video_at
                .map_or(0.0, |at| at.saturating_duration_since(run_start).as_secs_f64() * 1e3);
            let total_kib = pipe.read_bytes() as f64 / 1024.0;
            println!(
                "  [resume 30% cold, held=true] preroll {:>5.2} ms | first video {:>6.2} ms | pre-seek {:.0} KiB | total {:.0} KiB",
                pipe.preroll_ms,
                first_ms,
                (seek_issued_bytes - bytes_before_seek) as f64 / 1024.0,
                total_kib
            );
        }
        pipe.stop()?;
    }
    Ok(())
}

fn issue_seek(ctl: &Control, to: Timestamp, mode: SeekMode) -> Result<SeekPlan, BenchError> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match ctl.seek_when_ready(to, mode) {
            Some(Ok(
                plan @ (SeekPlan::Seek { .. } | SeekPlan::Skip { .. } | SeekPlan::Unseekable),
            )) => {
                return Ok(plan);
            }
            Some(Err(CommandError::Finished)) => {
                return Err(BenchError::Pipeline("pipeline finished before seek".to_string()));
            }
            _ => {
                if Instant::now() >= deadline {
                    return Err(BenchError::Timeout("seek_when_ready"));
                }
                thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

fn bench_scrub_key(
    path: &Path,
    opened: &Opened,
    points: &[u64],
    cold_label: &str,
    cold: bool,
    hold_ms: u64,
) -> Result<(), BenchError> {
    let pipe = build_streamer_pipe(path, opened, true, SinkMode::StartAndSeek, true, 0)?;
    let _ = issue_seek(&pipe.ctl, Timestamp(points[0]), SeekMode::Key)?;
    let _ = pipe
        .shared
        .wait_until(Duration::from_secs(5), |s| s.flush_gen >= 1 && s.first_video_at.is_some());

    if !cold {
        for &target_ns in points {
            let expected_gen = pipe.shared.reset_for_seek(target_ns, true);
            if matches!(
                issue_seek(&pipe.ctl, Timestamp(target_ns), SeekMode::Key)?,
                SeekPlan::Seek { .. }
            ) {
                let _ = pipe.shared.wait_until(Duration::from_secs(5), |s| {
                    s.flush_gen >= expected_gen && s.first_video_at.is_some()
                });
            }
        }
    }

    let mut scrub_ms = Vec::new();
    let mut flush_ms = Vec::new();
    let mut decode_ms = Vec::new();
    let mut scrub_at_key_kib = Vec::new();
    let mut scrub_after_hold_kib = Vec::new();
    for &target_ns in points {
        if cold {
            evict_file(path)?;
        }
        let expected_gen = pipe.shared.reset_for_seek(target_ns, true);
        let before_bytes = pipe.read_bytes();
        let started = Instant::now();
        match issue_seek(&pipe.ctl, Timestamp(target_ns), SeekMode::Key)? {
            SeekPlan::Seek { .. } => {}
            SeekPlan::Skip { .. } | SeekPlan::Unseekable | SeekPlan::Deferred => continue,
        }
        let snap = pipe
            .shared
            .wait_until(Duration::from_secs(5), |s| {
                s.flush_gen >= expected_gen && s.first_video_at.is_some()
            })
            .ok_or(BenchError::Timeout("scrub keyframe"))?;
        let at_key_bytes = pipe.read_bytes().saturating_sub(before_bytes);
        let total = snap
            .first_video_at
            .map_or(0.0, |at| at.saturating_duration_since(started).as_secs_f64() * 1e3);
        let to_flush = snap
            .flush_at
            .map_or(0.0, |at| at.saturating_duration_since(started).as_secs_f64() * 1e3);
        let after_flush = match (snap.flush_at, snap.first_video_at) {
            (Some(flushed), Some(first)) => {
                first.saturating_duration_since(flushed).as_secs_f64() * 1e3
            }
            _ => 0.0,
        };
        scrub_ms.push(total);
        flush_ms.push(to_flush);
        decode_ms.push(after_flush);
        scrub_at_key_kib.push(at_key_bytes as f64 / 1024.0);
        if hold_ms > 0 {
            thread::sleep(Duration::from_millis(hold_ms));
        }
        let after_hold_bytes = pipe.read_bytes().saturating_sub(before_bytes);
        scrub_after_hold_kib.push(after_hold_bytes as f64 / 1024.0);
    }
    pipe.stop()?;
    scrub_ms.sort_by(f64::total_cmp);
    flush_ms.sort_by(f64::total_cmp);
    decode_ms.sort_by(f64::total_cmp);
    scrub_at_key_kib.sort_by(f64::total_cmp);
    scrub_after_hold_kib.sort_by(f64::total_cmp);
    println!(
        "  [scrub Key  {cold_label:<10}] p50 {:>5.2} ms (flush {:>4.2} + read {:>4.2}) | p90 {:>5.2} ms | read@key {:>6.0} KiB | +{hold_ms:>3}ms {:>6.0} KiB",
        percentile(&scrub_ms, 0.50),
        percentile(&flush_ms, 0.50),
        percentile(&decode_ms, 0.50),
        percentile(&scrub_ms, 0.90),
        percentile(&scrub_at_key_kib, 0.50),
        percentile(&scrub_after_hold_kib, 0.50),
    );
    Ok(())
}

fn bench_accurate_seeks(path: &Path, opened: &Opened, points: &[u64]) -> Result<(), BenchError> {
    let pipe = build_streamer_pipe(path, opened, true, SinkMode::StartAndSeek, false, 0)?;
    let _ = issue_seek(&pipe.ctl, Timestamp(points[0]), SeekMode::Keyframe)?;
    let _ = pipe
        .shared
        .wait_until(Duration::from_secs(5), |s| s.flush_gen >= 1 && s.first_video_at.is_some());
    let mut acc_first_ms = Vec::new();
    let mut acc_target_ms = Vec::new();
    let mut acc_lead = Vec::new();
    let mut acc_kib = Vec::new();
    for &raw_target in points {
        let target_ns = raw_target + 1_300_000_000;
        evict_file(path)?;
        let expected_gen = pipe.shared.reset_for_seek(target_ns, false);
        let before_bytes = pipe.read_bytes();
        let started = Instant::now();
        match issue_seek(&pipe.ctl, Timestamp(target_ns), SeekMode::Accurate)? {
            SeekPlan::Seek { .. } => {}
            SeekPlan::Skip { .. } | SeekPlan::Unseekable | SeekPlan::Deferred => continue,
        }
        let snap = pipe
            .shared
            .wait_until(Duration::from_secs(10), |s| {
                s.flush_gen >= expected_gen && s.target_video_at.is_some()
            })
            .ok_or(BenchError::Timeout("accurate seek"))?;
        let first_ms = snap
            .first_video_at
            .map_or(0.0, |at| at.saturating_duration_since(started).as_secs_f64() * 1e3);
        let target_ms = snap
            .target_video_at
            .map_or(0.0, |at| at.saturating_duration_since(started).as_secs_f64() * 1e3);
        acc_first_ms.push(first_ms);
        acc_target_ms.push(target_ms);
        acc_lead.push(snap.lead_frames as f64);
        acc_kib.push(pipe.read_bytes().saturating_sub(before_bytes) as f64 / 1024.0);
    }
    pipe.stop()?;
    acc_first_ms.sort_by(f64::total_cmp);
    acc_target_ms.sort_by(f64::total_cmp);
    acc_lead.sort_by(f64::total_cmp);
    acc_kib.sort_by(f64::total_cmp);
    println!(
        "  [accurate   cold] first p50 {:>5.2} ms | target p50 {:>5.2} ms | lead p50 {:>3.0} fr | read p50 {:>6.0} KiB",
        percentile(&acc_first_ms, 0.50),
        percentile(&acc_target_ms, 0.50),
        percentile(&acc_lead, 0.50),
        percentile(&acc_kib, 0.50),
    );
    Ok(())
}

fn bench_seeks(path: &Path, opened: &Opened) -> Result<(), BenchError> {
    if opened.duration_ns < 20_000_000_000 {
        return Ok(());
    }
    let points: Vec<u64> = (1..=8).map(|step| opened.duration_ns * step / 10).collect();
    for (cold_label, cold, hold_ms) in
        [("cold", true, SCRUB_HOLD_MS), ("warm", false, SCRUB_HOLD_MS), ("warm-rapid", false, 0)]
    {
        bench_scrub_key(path, opened, &points, cold_label, cold, hold_ms)?;
    }
    bench_accurate_seeks(path, opened, &points)
}

fn bench_reframe(path: &Path, opened: &Opened) -> Result<(), BenchError> {
    let codec = match opened
        .tracks
        .iter()
        .find(|track| track.kind == TrackKind::Video)
        .map(|track| track.family)
    {
        Some("h264/annexb") => NalCodec::H264,
        Some("h265/annexb") => NalCodec::H265,
        _ => return Ok(()),
    };
    let mut annexb_ms = 0.0;
    let mut stored_ms = 0.0;
    let mut annexb_bytes = 0u64;
    let mut stored_bytes = 0u64;
    let mut annexb_frames = 0u64;
    let mut stored_frames = 0u64;
    for (mode, out_ms, out_bytes, out_frames) in [
        (SinkMode::ReframeAnnexB(codec), &mut annexb_ms, &mut annexb_bytes, &mut annexb_frames),
        (SinkMode::ReframeStored(codec), &mut stored_ms, &mut stored_bytes, &mut stored_frames),
    ] {
        let pipe = build_streamer_pipe(path, opened, false, mode, false, REFRAME_LIMIT)?;
        let snap = pipe
            .shared
            .wait_until(Duration::from_secs(30), |s| s.finished)
            .ok_or(BenchError::Timeout("reframe"))?;
        let end = snap.finished_at.unwrap_or_else(Instant::now);
        *out_ms = end.saturating_duration_since(pipe.run_started).as_secs_f64() * 1e3;
        *out_bytes = snap.reframed_bytes;
        *out_frames = snap.video_frames;
        pipe.stop()?;
    }
    if annexb_frames != stored_frames || annexb_bytes != stored_bytes {
        return Err(BenchError::Pipeline(format!(
            "reframe mismatch annexb ({annexb_frames} fr, {annexb_bytes} B) vs stored ({stored_frames} fr, {stored_bytes} B)"
        )));
    }
    let speedup = annexb_ms / stored_ms.max(0.001);
    println!(
        "  [reframe {annexb_frames} fr warm] annexb->avcc {:>6.2} ms ({:.1} MiB) | stored zero-copy {:>6.2} ms ({:.1} MiB) ({speedup:.2}x)",
        annexb_ms,
        annexb_bytes as f64 / 1048576.0,
        stored_ms,
        stored_bytes as f64 / 1048576.0,
    );
    Ok(())
}

fn display_name(path: &Path) -> &str {
    path.file_name().and_then(|name| name.to_str()).unwrap_or("file")
}

fn run() -> Result<(), BenchError> {
    let files: Vec<PathBuf> = std::env::args().skip(1).map(PathBuf::from).collect();
    if files.is_empty() {
        return Err(BenchError::Open("no media files, pass file paths on argv".to_string()));
    }
    if let Some(largest) = files.iter().max_by_key(|path| path.metadata().map_or(0, |m| m.len())) {
        bench_nvme_floor(largest)?;
    }
    println!("=== 2. Per-File Startup, Seek, Scrub & Reframe ===");
    let mut damaged = 0;
    for path in &files {
        let size_mib = path.metadata().map_or(0.0, |m| m.len() as f64 / 1048576.0);
        println!("\n--- {} ({:.1} MiB) ---", display_name(path), size_mib);
        let opened = match bench_startup_probe(path) {
            Ok(opened) => opened,
            Err(err) => {
                println!("  skipped ({err})");
                continue;
            }
        };
        for (what, ran) in [
            ("start", bench_pipeline_start(path, &opened)),
            ("seeks", bench_seeks(path, &opened)),
            ("reframe", bench_reframe(path, &opened)),
        ] {
            if let Err(err) = ran {
                println!("  {what} skipped ({err})");
                damaged += usize::from(err.is_damage());
            }
        }
    }
    if damaged > 0 {
        return Err(BenchError::Damaged { count: damaged });
    }
    Ok(())
}

fn main() {
    if let Err(err) = run() {
        eprintln!("stream_bench failed: {err}");
        std::process::exit(1);
    }
}
