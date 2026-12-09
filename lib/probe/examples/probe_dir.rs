//! Opens every video file under a directory with `OpenAt` and times it. `--cold` evicts the
//! page cache of each file before a pass, `-v` prints one line a file. `--ring` opens them over
//! one io_uring with `OpenBatch`, the `--threads` list then naming its depths. `--waves` opens
//! batches of files in lockstep on one thread, each round's reads sorted by their device byte,
//! the list naming the batch sizes, `--no-sort` keeping the inode order.

// App-side harness setup.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::fs::File;
use std::os::fd::AsFd;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use profluens_core::fetch::{Fetch, FileError, Need, Step, drive_file_log};
use profluens_probe::{BatchError, Caps, Kind, OpenAt, OpenBatch, OpenError, Want};

const VIDEO_EXT: &[&str] = &[
    "mkv", "mka", "webm", "mp4", "m4v", "m4a", "mov", "avi", "ts", "m2ts", "mts", "mpg", "mpeg",
    "vob", "flv", "ogv", "ogg",
];

struct Entry {
    path: PathBuf,
    len: u64,
    inode: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Outcome {
    Opened { kind: Kind, tracks: u16, duration_ns: u64 },
    Refused,
    Io,
    NoOpen,
}

#[derive(Clone, Copy)]
struct Probed {
    outcome: Outcome,
    reads: u32,
    bytes: u64,
    elapsed: Duration,
}

struct Args {
    root: PathBuf,
    threads: Vec<usize>,
    passes: usize,
    cold: bool,
    verbose: bool,
    all_files: bool,
    want: Want,
    order: Order,
    window: usize,
    engine: Engine,
    readahead: bool,
    sparse: bool,
    diff: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Engine {
    Pread,
    Ring,
    Waves { sort: bool },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Order {
    Inode,
    Path,
}

fn main() {
    let Some(args) = parse_args() else {
        println!(
            "usage: probe_dir [--cold] [-v] [--all-files] [--want tracks|all] [--threads 1,4,16] \
             [--passes N] [--order inode|path] [--window KiB] [--ring | --waves | --no-sort] [--readahead] [--sparse] [--diff] <dir>"
        );
        return;
    };

    let walk_start = Instant::now();
    let mut entries = Vec::new();
    collect(&args.root, args.all_files, &mut entries);
    let walk_elapsed = walk_start.elapsed();
    match args.order {
        Order::Inode => entries.sort_unstable_by_key(|entry| entry.inode),
        Order::Path => entries.sort_unstable_by(|left, right| left.path.cmp(&right.path)),
    }
    if entries.is_empty() {
        println!("no files under {}", args.root.display());
        return;
    }
    let total_len: u64 = entries.iter().map(|entry| entry.len).sum();
    println!(
        "{} files, {:.1} GiB, walked in {:.1} ms",
        entries.len(),
        total_len as f64 / f64::from(1u32 << 30),
        walk_elapsed.as_secs_f64() * 1e3
    );

    let mut last: Vec<Probed> = Vec::new();
    println!(
        "{:>8}{:>6}{:>12}{:>12}{:>10}{:>12}",
        match args.engine {
            Engine::Pread => "threads",
            Engine::Ring => "depth",
            Engine::Waves { .. } => "batch",
        },
        "pass",
        "wall ms",
        "files/s",
        "reads",
        "MiB asked"
    );
    for &threads in &args.threads {
        for pass in 0..args.passes {
            if args.cold {
                evict(&entries);
            }
            let start = Instant::now();
            let caps = caps(args.window, args.sparse);
            let probed = match args.engine {
                Engine::Ring => ring_pass(&entries, threads, args.want, caps),
                Engine::Pread => run_pass(&entries, threads, args.want, caps, args.readahead),
                Engine::Waves { sort } => wave_pass(&entries, threads, args.want, caps, sort),
            };
            let wall = start.elapsed();
            let reads: u64 = probed.iter().map(|probe| u64::from(probe.reads)).sum();
            let bytes: u64 = probed.iter().map(|probe| probe.bytes).sum();
            println!(
                "{threads:>8}{pass:>6}{:>12.1}{:>12.0}{reads:>10}{:>12.1}",
                wall.as_secs_f64() * 1e3,
                entries.len() as f64 / wall.as_secs_f64().max(f64::MIN_POSITIVE),
                bytes as f64 / f64::from(1u32 << 20)
            );
            last = probed;
        }
    }
    report(&entries, &last, args.verbose, args.engine == Engine::Pread);
    if args.diff {
        diff_sparse(&entries, args.window);
    }
}

/// A track as both opens must agree on it, the fields a sparse head leaves unknown apart.
#[derive(PartialEq, Debug)]
struct Agreed {
    track: profluens_probe::TrackDesc,
    head: Vec<u8>,
    language: String,
    title: String,
}

fn agreed(opened: &profluens_probe::Opened) -> Vec<Agreed> {
    opened
        .tracks
        .iter()
        .map(|track| {
            let mut plain = *track;
            (plain.bitrate, plain.frame_ns) = (0, 0);
            (plain.head, plain.language, plain.title) = Default::default();
            Agreed {
                track: plain,
                head: opened.codec_head(track).to_vec(),
                language: opened.language(track).to_string(),
                title: opened.title(track).to_string(),
            }
        })
        .collect()
}

/// Opens every file whole and sparse and prints where the two differ, outside the timed passes.
fn diff_sparse(entries: &[Entry], window: usize) {
    let open = |entry: &Entry, sparse: bool| {
        let file = File::open(&entry.path).ok()?;
        let mut machine = OpenAt::new(entry.len, Want::TRACKS, caps(window, sparse));
        let mut log = Vec::new();
        Some((drive_file_log(&mut machine, &file, &mut log), log))
    };
    let (mut same, mut differ, mut mp4) = (0, 0, 0);
    let (mut bitrate_lost, mut bitrate_kept, mut frame_differs, mut tracks) = (0, 0, 0, 0);
    let (mut whole_bytes, mut sparse_bytes, mut whole_reads, mut sparse_reads) = (0u64, 0u64, 0, 0);
    for entry in entries {
        let (Some((whole, whole_log)), Some((sparse, sparse_log))) =
            (open(entry, false), open(entry, true))
        else {
            continue;
        };
        if !matches!(&whole, Ok(opened) if opened.kind == Kind::Mp4) {
            continue;
        }
        mp4 += 1;
        whole_bytes += whole_log.iter().map(|need| need.len as u64).sum::<u64>();
        sparse_bytes += sparse_log.iter().map(|need| need.len as u64).sum::<u64>();
        whole_reads += whole_log.len();
        sparse_reads += sparse_log.len();
        let (Ok(whole), Ok(sparse)) = (whole, sparse) else {
            differ += 1;
            println!("  one open failed  {}", entry.path.display());
            continue;
        };
        for (left, right) in whole.tracks.iter().zip(&sparse.tracks) {
            tracks += 1;
            match (left.bitrate, right.bitrate) {
                (0, _) => {}
                (stated, kept) if stated == kept => bitrate_kept += 1,
                _ => bitrate_lost += 1,
            }
            frame_differs += usize::from(left.frame_ns != right.frame_ns);
        }
        if agreed(&whole) == agreed(&sparse) && whole.duration_ns == sparse.duration_ns {
            same += 1;
        } else {
            differ += 1;
            println!(
                "  differs  {} reads {}  {}",
                whole_log.len(),
                sparse_log.len(),
                entry.path.display()
            );
        }
    }
    println!("\nsparse against whole over {mp4} MP4 files: {same} agree, {differ} differ");
    println!(
        "reads {whole_reads} -> {sparse_reads}, MiB {:.1} -> {:.1}",
        whole_bytes as f64 / f64::from(1u32 << 20),
        sparse_bytes as f64 / f64::from(1u32 << 20)
    );
    println!(
        "{tracks} tracks: bitrate kept {bitrate_kept}, lost {bitrate_lost}, frame duration differs {frame_differs}"
    );
}

/// One file of a wave batch.
struct WaveSlot {
    input: usize,
    file: File,
    machine: OpenAt,
    reads: u32,
    bytes: u64,
}

/// A read a wave makes, ordered by where it lies on the device.
#[derive(Clone, Copy)]
struct WaveRead {
    key: u64,
    slot: u32,
    need: Need,
}

/// Batches of `batch` files in input order. Each round polls every open machine to its next
/// Need, then reads them all in device order, files past their extents last in input order.
fn wave_pass(entries: &[Entry], batch: usize, want: Want, caps: Caps, sort: bool) -> Vec<Probed> {
    let mut probed =
        vec![
            Probed { outcome: Outcome::NoOpen, reads: 0, bytes: 0, elapsed: Duration::ZERO };
            entries.len()
        ];
    let mut slots: Vec<WaveSlot> = Vec::with_capacity(batch);
    let mut wave: Vec<WaveRead> = Vec::with_capacity(batch);
    for (chunk_index, chunk) in entries.chunks(batch).enumerate() {
        slots.clear();
        for (offset, entry) in chunk.iter().enumerate() {
            let Ok(file) = File::open(&entry.path) else { continue };
            let _ = profluens_reactor::fadvise(
                file.as_raw_fd(),
                0,
                0,
                profluens_reactor::POSIX_FADV_RANDOM,
            );
            let machine = OpenAt::new(entry.len, want, caps);
            let input = chunk_index * batch + offset;
            slots.push(WaveSlot { input, file, machine, reads: 0, bytes: 0 });
        }
        let mut live: Vec<bool> = vec![true; slots.len()];
        loop {
            wave.clear();
            for (slot_index, slot) in slots.iter_mut().enumerate() {
                if !live[slot_index] {
                    continue;
                }
                let outcome = loop {
                    match slot.machine.poll() {
                        Ok(Step::Need(need)) if need.len == 0 => slot.machine.filled(0),
                        Ok(Step::Need(need)) => {
                            let key = if sort {
                                match profluens_reactor::physical(slot.file.as_fd(), need.at) {
                                    Ok(Some(at)) => at,
                                    _ => u64::MAX - batch as u64 + slot_index as u64,
                                }
                            } else {
                                slot_index as u64
                            };
                            wave.push(WaveRead { key, slot: slot_index as u32, need });
                            break None;
                        }
                        Ok(Step::Done(opened)) => {
                            break Some(Outcome::Opened {
                                kind: opened.kind,
                                tracks: opened.tracks.len() as u16,
                                duration_ns: opened.duration_ns,
                            });
                        }
                        Err(_) => break Some(Outcome::Refused),
                    }
                };
                if let Some(outcome) = outcome {
                    live[slot_index] = false;
                    probed[slot.input] = Probed {
                        outcome,
                        reads: slot.reads,
                        bytes: slot.bytes,
                        elapsed: Duration::ZERO,
                    };
                }
            }
            if wave.is_empty() {
                break;
            }
            if sort {
                wave.sort_unstable_by_key(|read| read.key);
            }
            for read in &wave {
                let slot = &mut slots[read.slot as usize];
                match read_full(&slot.file, read.need.at, slot.machine.buf()) {
                    Ok(count) => {
                        slot.machine.filled(count);
                        slot.reads += 1;
                        slot.bytes += count as u64;
                    }
                    Err(_) => {
                        live[read.slot as usize] = false;
                        probed[slot.input].outcome = Outcome::Io;
                    }
                }
            }
        }
    }
    probed
}

fn read_full(file: &File, at: u64, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut got = 0;
    while got < buf.len() {
        match file.read_at(&mut buf[got..], at + got as u64) {
            Ok(0) => break,
            Ok(count) => got += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(got)
}

/// One thread, one ring, `depth` files in flight. A file's elapsed is when it finished.
fn ring_pass(entries: &[Entry], depth: usize, want: Want, caps: Caps) -> Vec<Probed> {
    let mut probed =
        vec![
            Probed { outcome: Outcome::NoOpen, reads: 0, bytes: 0, elapsed: Duration::ZERO };
            entries.len()
        ];
    let mut reactor =
        match profluens_reactor::OsReactor::files(profluens_reactor::Want::Uring, 2 * depth) {
            Ok(reactor) => reactor,
            Err(error) => {
                eprintln!("no io_uring: {error}");
                return probed;
            }
        };
    let paths: Vec<&Path> = entries.iter().map(|entry| entry.path.as_path()).collect();
    let mut batch = OpenBatch::new(depth, want, caps);
    let start = Instant::now();
    batch.run(&mut reactor, &paths, |input, result, reads| {
        let outcome = match result {
            Ok(opened) => Outcome::Opened {
                kind: opened.kind,
                tracks: opened.tracks.len() as u16,
                duration_ns: opened.duration_ns,
            },
            Err(BatchError::Fetch(_)) => Outcome::Refused,
            Err(BatchError::Open(_)) => Outcome::NoOpen,
            Err(_) => Outcome::Io,
        };
        probed[input] =
            Probed { outcome, reads: reads.needs, bytes: reads.bytes, elapsed: start.elapsed() };
    });
    probed
}

fn caps(window: usize, sparse_moov: bool) -> Caps {
    Caps { window, sparse_moov, ..Caps::default() }
}

fn parse_args() -> Option<Args> {
    let mut args = Args {
        root: PathBuf::new(),
        threads: vec![1, 4, 16],
        passes: 1,
        cold: false,
        verbose: false,
        all_files: false,
        want: Want::TRACKS,
        order: Order::Inode,
        window: Caps::default().window,
        engine: Engine::Pread,
        readahead: false,
        sparse: false,
        diff: false,
    };
    let mut root = None;
    let mut iter = std::env::args().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--cold" => args.cold = true,
            "--ring" => args.engine = Engine::Ring,
            "--waves" => args.engine = Engine::Waves { sort: true },
            "--no-sort" => args.engine = Engine::Waves { sort: false },
            "--readahead" => args.readahead = true,
            "--sparse" => args.sparse = true,
            "--diff" => args.diff = true,
            "-v" => args.verbose = true,
            "--all-files" => args.all_files = true,
            "--want" => {
                args.want = match iter.next()?.as_str() {
                    "all" => Want::ALL,
                    "tracks" => Want::TRACKS,
                    _ => return None,
                }
            }
            "--threads" => {
                args.threads =
                    iter.next()?.split(',').filter_map(|part| part.trim().parse().ok()).collect();
                if args.threads.is_empty() || args.threads.contains(&0) {
                    return None;
                }
            }
            "--passes" => args.passes = iter.next()?.parse().ok().filter(|&count| count > 0)?,
            "--order" => {
                args.order = match iter.next()?.as_str() {
                    "inode" => Order::Inode,
                    "path" => Order::Path,
                    _ => return None,
                }
            }
            "--window" => {
                args.window = iter.next()?.parse::<usize>().ok().filter(|&kib| kib > 0)? << 10
            }
            "-h" | "--help" => return None,
            other => root = Some(PathBuf::from(other)),
        }
    }
    args.root = root?;
    Some(args)
}

/// Workers take the next file index from a shared counter, each keeps its results locally.
fn run_pass(
    entries: &[Entry],
    threads: usize,
    want: Want,
    caps: Caps,
    readahead: bool,
) -> Vec<Probed> {
    let next = AtomicUsize::new(0);
    let mut probed =
        vec![
            Probed { outcome: Outcome::NoOpen, reads: 0, bytes: 0, elapsed: Duration::ZERO };
            entries.len()
        ];
    let parts: Vec<Vec<(usize, Probed)>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut local = Vec::new();
                    let mut log: Vec<Need> = Vec::with_capacity(16);
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(entry) = entries.get(index) else { break };
                        local.push((index, probe_one(entry, want, caps, readahead, &mut log)));
                    }
                    local
                })
            })
            .collect();
        handles.into_iter().filter_map(|handle| handle.join().ok()).collect()
    });
    for (index, result) in parts.into_iter().flatten() {
        probed[index] = result;
    }
    probed
}

/// A pread open, readahead off unless `readahead` keeps the kernel's.
fn probe_one(
    entry: &Entry,
    want: Want,
    caps: Caps,
    readahead: bool,
    log: &mut Vec<Need>,
) -> Probed {
    log.clear();
    let start = Instant::now();
    let Ok(file) = File::open(&entry.path) else {
        return Probed { outcome: Outcome::NoOpen, reads: 0, bytes: 0, elapsed: start.elapsed() };
    };
    if !readahead {
        let _ = profluens_reactor::fadvise(
            file.as_raw_fd(),
            0,
            0,
            profluens_reactor::POSIX_FADV_RANDOM,
        );
    }
    let mut machine = OpenAt::new(entry.len, want, caps);
    let outcome = match drive_file_log(&mut machine, &file, log) {
        Ok(opened) => Outcome::Opened {
            kind: opened.kind,
            tracks: opened.tracks.len() as u16,
            duration_ns: opened.duration_ns,
        },
        Err(FileError::Fetch(_)) => Outcome::Refused,
        Err(FileError::Io { .. }) => Outcome::Io,
    };
    Probed {
        outcome,
        reads: log.len() as u32,
        bytes: log.iter().map(|need| need.len as u64).sum(),
        elapsed: start.elapsed(),
    }
}

fn report(entries: &[Entry], probed: &[Probed], verbose: bool, timed: bool) {
    let mut kinds: Vec<(Kind, usize)> = Vec::new();
    let (mut refused, mut io_failed, mut no_open) = (0, 0, 0);
    for probe in probed {
        match probe.outcome {
            Outcome::Opened { kind, .. } => {
                match kinds.iter_mut().find(|(seen, _)| *seen == kind) {
                    Some((_, count)) => *count += 1,
                    None => kinds.push((kind, 1)),
                }
            }
            Outcome::Refused => refused += 1,
            Outcome::Io => io_failed += 1,
            Outcome::NoOpen => no_open += 1,
        }
    }
    kinds.sort_unstable_by_key(|&(_, count)| std::cmp::Reverse(count));
    let census: Vec<String> =
        kinds.iter().map(|(kind, count)| format!("{} {count}", kind.label())).collect();
    println!("\nopened: {}", census.join(", "));
    println!("refused {refused}, read errors {io_failed}, unopenable {no_open}");

    let mut reads_histogram = [0usize; 8];
    for probe in probed {
        reads_histogram[(probe.reads as usize).min(7)] += 1;
    }
    let histogram: Vec<String> = reads_histogram
        .iter()
        .enumerate()
        .filter(|&(_, &count)| count > 0)
        .map(|(reads, count)| format!("{reads}{}: {count}", if reads == 7 { "+" } else { "" }))
        .collect();
    println!("reads per file: {}", histogram.join(", "));

    let mut slowest: Vec<usize> = (0..probed.len()).collect();
    slowest.sort_unstable_by_key(|&index| std::cmp::Reverse(probed[index].elapsed));
    println!("\nslowest in the last pass:");
    for &index in slowest.iter().take(if timed { 10 } else { 0 }) {
        print_line(&entries[index], &probed[index]);
    }

    let failed: Vec<usize> = (0..probed.len())
        .filter(|&index| !matches!(probed[index].outcome, Outcome::Opened { .. }))
        .collect();
    if !failed.is_empty() {
        println!("\nnot opened:");
        for &index in failed.iter().take(30) {
            let entry = &entries[index];
            let why = refusal(entry);
            println!("  {}  {why}", entry.path.display());
        }
    }

    if verbose {
        println!("\nall:");
        for (entry, probe) in entries.iter().zip(probed) {
            print_line(entry, probe);
        }
    }
}

fn print_line(entry: &Entry, probe: &Probed) {
    let what = match probe.outcome {
        Outcome::Opened { kind, tracks, duration_ns } => {
            format!("{:<16} {tracks:>2} tracks {:>8.1} s", kind.label(), duration_ns as f64 / 1e9)
        }
        other => format!("{other:?}"),
    };
    println!(
        "  {:>8.2} ms {:>2} reads {:>8} KiB  {what}  {}",
        probe.elapsed.as_secs_f64() * 1e3,
        probe.reads,
        probe.bytes >> 10,
        entry.path.display()
    );
}

/// Opens a failed file again for its error text, outside the timed passes.
fn refusal(entry: &Entry) -> String {
    let Ok(file) = File::open(&entry.path) else { return "cannot open".to_string() };
    let mut machine = OpenAt::new(entry.len, Want::TRACKS, Caps::default());
    let mut log = Vec::new();
    match drive_file_log(&mut machine, &file, &mut log) {
        Ok(_) => "opened on retry".to_string(),
        Err(FileError::Fetch(error)) => describe(&error),
        Err(error @ FileError::Io { .. }) => error.to_string(),
    }
}

fn describe(error: &OpenError) -> String {
    let text = error.to_string();
    // the probe error lists every supported format, keep its lead bytes only
    text.split(" match no").next().unwrap_or(&text).to_string()
}

fn evict(entries: &[Entry]) {
    for entry in entries {
        if let Ok(file) = File::open(&entry.path) {
            let _ = profluens_reactor::fadvise(
                file.as_raw_fd(),
                0,
                0,
                profluens_reactor::POSIX_FADV_DONTNEED,
            );
        }
    }
}

fn has_video_ext(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|ext| ext.to_str()) else { return false };
    VIDEO_EXT.iter().any(|known| ext.eq_ignore_ascii_case(known))
}

/// Recursive walk. Symlinked directories are not followed so a self-link cannot hang it.
fn collect(path: &Path, all_files: bool, out: &mut Vec<Entry>) {
    let Ok(read_dir) = std::fs::read_dir(path) else { return };
    for dir_entry in read_dir.flatten() {
        let Ok(file_type) = dir_entry.file_type() else { continue };
        let entry_path = dir_entry.path();
        if file_type.is_dir() {
            collect(&entry_path, all_files, out);
        } else if file_type.is_file() && (all_files || has_video_ext(&entry_path)) {
            let Ok(meta) = dir_entry.metadata() else { continue };
            out.push(Entry { path: entry_path, len: meta.len(), inode: meta.ino() });
        }
    }
}
