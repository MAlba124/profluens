//! Films played through the demuxer the open picks and the decoder the registry picks, held to
//! what ffmpeg decodes of them, picture by picture and sample by sample. Skips without ffmpeg.
//! `PF_DECODED_DIR=dir` plays every file below `dir` too and prints a line a track.
//!
//! `fixtures/decoded.txt` names each difference that is known and why it stands. One not named
//! fails, and one named that is gone fails, so a fix takes its line out.

#![cfg(feature = "video")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use profluens_core::batch::Inputs;
use profluens_core::buffer::BufferFlags;
use profluens_core::bus::BusMessage;
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::fetch::drive_file_log;
use profluens_core::format::{FixedFormat, OfferDesc, Value};
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core_elements::flow::Queue;
use profluens_probe::pipeline::{demuxer, route};
use profluens_probe::{Caps, Kind, OpenAt, Opened, TrackDesc, TrackKind, Want};
use profluens_registry::{Elements, decoder_for};

const DECODERS: &[Elements] = &[
    profluens_opus::ELEMENTS,
    profluens_libflac::ELEMENTS,
    profluens_dav1d::ELEMENTS,
    profluens_libav::ELEMENTS,
];

/// The largest step between two decodes of the same lossy sound, the builds round apart.
const ROUNDING: f32 = 2.0 / 32_768.0;

static ANY: [OfferDesc; 1] = [OfferDesc::wildcard()];
static SINKS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &ANY }];
static KEEP: ElementDesc = ElementDesc {
    name: "keep",
    sinks: &SINKS,
    srcs: &[],
    props: &[],
    sched: SchedHint::Active,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: None,
    io: false,
    couplings: &[],
};

/// How the bytes of a run of buffers read, a picture's shape or a sound's.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Shape {
    /// The pixel or the sample format.
    kind: String,
    /// Width and height, or rate and channels.
    sides: (i64, i64),
}

#[derive(Default)]
struct Kept {
    /// Each picture with its shape and stamp.
    pictures: Vec<(Shape, Option<u64>, Vec<u8>)>,
    /// The sound put end to end, with the first stamp and shape.
    sound: Vec<u8>,
    sound_shape: Option<Shape>,
    sound_from: Option<u64>,
    turns: usize,
}

struct Keep {
    video: bool,
    shape: Shape,
    kept: Arc<Mutex<Kept>>,
}

fn shape_of(ctx: &Ctx, format: &FixedFormat, video: bool) -> Shape {
    let field = |name: &str| ctx.field_id(name).and_then(|id| format.get(id));
    let int = |name: &str| match field(name) {
        Some(Value::Int(value)) => value,
        _ => 0,
    };
    let name = |name: &str| match field(name) {
        Some(Value::Id(id)) => ctx.value_name(id).unwrap_or_default().to_string(),
        _ => String::new(),
    };
    match video {
        true => Shape { kind: name("pixfmt"), sides: (int("width"), int("height")) },
        false => Shape { kind: name("sample"), sides: (int("rate"), int("channels")) },
    }
}

impl Element for Keep {
    fn desc(&self) -> &'static ElementDesc {
        &KEEP
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if let Event::FormatChange(format) = event {
            self.shape = shape_of(ctx, format, self.video);
        }
        Ok(())
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let mut kept = self.kept.lock().unwrap();
        while let Some(buf) = inputs.pop() {
            if buf.flags.contains(BufferFlags::HEADER)
                || buf.flags.contains(BufferFlags::DECODE_ONLY)
            {
                continue;
            }
            let bytes = buf.memory.data();
            if self.video {
                kept.pictures.push((self.shape.clone(), buf.pts.nanos(), bytes.to_vec()));
                continue;
            }
            if kept.sound_shape.as_ref() != Some(&self.shape) {
                kept.turns += usize::from(kept.sound_shape.is_some());
                kept.sound_shape = Some(self.shape.clone());
            }
            if kept.sound.is_empty() {
                kept.sound_from = buf.pts.nanos();
            }
            kept.sound.extend_from_slice(bytes);
        }
        Ok(Flow::Ok)
    }
}

fn opened(path: &Path) -> Result<Opened, String> {
    let file = File::open(path).unwrap();
    let len = file.metadata().unwrap().len();
    let mut machine = OpenAt::new(len, Want::ALL, Caps::default());
    drive_file_log(&mut machine, &file, &mut Vec::new()).map_err(|error| error.to_string())
}

struct Track {
    desc: TrackDesc,
    /// None where no decoder takes the family.
    kept: Option<Kept>,
}

struct Played {
    tracks: Vec<Track>,
    warnings: Vec<String>,
    end: Result<(), String>,
}

fn play(path: &Path, film: &Opened) -> Result<Played, String> {
    let text = |error: &dyn std::fmt::Display| error.to_string();
    let mut pipeline = profluens_reactor::pipeline();
    pipeline.set_select_all(false);
    let file = File::open(path).unwrap();
    let demux = demuxer(&mut pipeline, file, path, film, false).map_err(|error| text(&error))?;
    pipeline.preroll().map_err(|error| text(&error))?;
    let mut parts = Vec::new();
    for desc in film.tracks.iter() {
        if !matches!(desc.kind, TrackKind::Audio | TrackKind::Video) {
            continue;
        }
        let video = desc.kind == TrackKind::Video;
        let raw = matches!(desc.family, "audio/raw" | "video/raw");
        let make = decoder_for(DECODERS, desc.family).and_then(|found| found.make_default);
        if make.is_none() && !raw {
            parts.push((*desc, None));
            continue;
        }
        let out = route(&pipeline, demux, film, desc).ok_or("a track without a pad")?;
        let mut from = demux.src(out.pad(&mut pipeline, demux).map_err(|error| text(&error))?);
        if let Some(make) = make.filter(|_| !raw) {
            // a decoder that is not active is no branch of its own
            let queue = pipeline.add(Queue::new());
            pipeline.link(from, queue.sink(Queue::IN)).map_err(|error| text(&error))?;
            let decoder = pipeline.add_boxed(make());
            pipeline
                .link(queue.src(Queue::OUT), decoder.sink(SinkPad(0)))
                .map_err(|error| text(&error))?;
            from = decoder.src(SrcPad(0));
        }
        let kept = Arc::new(Mutex::new(Kept::default()));
        let keep = Keep { video, shape: Shape::default(), kept: Arc::clone(&kept) };
        let sink = pipeline.add(keep);
        pipeline.link(from, sink.sink(SinkPad(0))).map_err(|error| text(&error))?;
        parts.push((*desc, Some(kept)));
    }
    if parts.iter().all(|(_, kept)| kept.is_none()) {
        return Ok(Played {
            tracks: parts.into_iter().map(|(desc, _)| Track { desc, kept: None }).collect(),
            warnings: Vec::new(),
            end: Ok(()),
        });
    }
    let end = pipeline.run().map_err(|error| text(&error));
    let mut warnings = Vec::new();
    while let Some(message) = pipeline.bus().try_recv() {
        if let BusMessage::Warning { error, .. } | BusMessage::Error { error, .. } = message {
            warnings.push(error.to_string());
        }
    }
    drop(pipeline);
    let tracks = parts.into_iter().map(|(desc, kept)| Track {
        desc,
        kept: kept.map(|kept| std::mem::take(&mut *kept.lock().unwrap())),
    });
    Ok(Played { tracks: tracks.collect(), warnings, end })
}

fn ffmpeg_name(kind: &str) -> &str {
    match kind {
        "i420" => "yuv420p",
        "p010" => "p010le",
        "i422" => "yuv422p",
        "i422_10" => "yuv422p10le",
        "gray8" => "gray",
        "gray10" => "gray10le",
        other => other,
    }
}

fn ffmpeg(path: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    ffmpeg_by(&[], path, args)
}

/// `decoder` are the options ahead of the input.
fn ffmpeg_by(decoder: &[&str], path: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = Command::new("ffmpeg")
        .env_remove("LD_LIBRARY_PATH")
        .args(["-v", "error", "-nostdin", "-noautorotate", "-threads", "1"])
        .args(decoder)
        .arg("-i")
        .arg(path)
        .args(args)
        .arg("-")
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| error.to_string())?;
    if out.stdout.is_empty() {
        let said = String::from_utf8_lossy(&out.stderr);
        return Err(format!("ffmpeg gives nothing, {}", said.lines().next().unwrap_or("silent")));
    }
    Ok(out.stdout)
}

/// The `-map` of a track, the nth of its kind but for covers.
fn map_of(film: &Opened, desc: &TrackDesc) -> String {
    let ahead = film.tracks.iter().take_while(|other| other.id != desc.id);
    let nth = ahead.filter(|other| other.kind == desc.kind).count();
    match (film.kind, desc.kind) {
        (Kind::Mp4, _) => format!("0:i:{}", desc.id),
        (_, TrackKind::Video) => format!("0:V:{nth}"),
        _ => format!("0:a:{nth}"),
    }
}

/// The checksum of ffmpeg's framecrc, an Adler-32 that starts at 0.
fn adler(bytes: &[u8]) -> u32 {
    let (mut low, mut high) = (0u32, 0u32);
    for chunk in bytes.chunks(5552) {
        for octet in chunk {
            low += u32::from(*octet);
            high += low;
        }
        (low, high) = (low % 65_521, high % 65_521);
    }
    high << 16 | low
}

/// Stamp in ns, size and checksum of each picture of a framecrc.
fn rows(text: &str) -> Vec<(i64, usize, u32)> {
    let base = text.lines().find_map(|line| line.strip_prefix("#tb 0: ")).unwrap_or("1/1");
    let (num, den) = base.trim().split_once('/').expect("a time base");
    let (num, den): (i128, i128) = (num.parse().unwrap(), den.parse().unwrap());
    let fields = |line: &str| {
        let fields: Vec<&str> = line.split(',').map(str::trim).collect();
        let pts: i128 = fields[2].parse().unwrap();
        let crc = u32::from_str_radix(fields[5].trim_start_matches("0x"), 16).unwrap();
        ((pts * num * 1_000_000_000 / den) as i64, fields[4].parse().unwrap(), crc)
    };
    text.lines().filter(|line| !line.starts_with('#') && !line.is_empty()).map(fields).collect()
}

/// Stamp in ns, size and checksum of each picture kept, its luma alone with `luma`.
fn kept_rows(kept: &Kept, luma: bool) -> Vec<(i64, usize, u32)> {
    let row = |(shape, pts, bytes): &(Shape, Option<u64>, Vec<u8>)| {
        let end = if luma { (shape.sides.0 * shape.sides.1) as usize } else { bytes.len() };
        let part = &bytes[..end.min(bytes.len())];
        (pts.map_or(-1, |pts| pts as i64), part.len(), adler(part))
    };
    kept.pictures.iter().map(row).collect()
}

fn pictures(path: &Path, map: &str, kept: &Kept) -> Result<String, String> {
    let kind = kept.pictures.first().map_or("i420", |(shape, _, _)| &shape.kind[..]);
    let head = ["-map", map, "-fps_mode", "passthrough", "-noautoscale", "-enc_time_base", "demux"];
    let asked = |more: &[&str]| {
        let text = ffmpeg(path, &[&head[..], more, &["-f", "framecrc"]].concat())?;
        Ok::<_, String>(rows(std::str::from_utf8(&text).expect("text")))
    };
    let same = |ours: &[(i64, usize, u32)], theirs: &[(i64, usize, u32)]| {
        ours.iter().zip(theirs).filter(|(a, b)| (a.1, a.2) == (b.1, b.2)).count()
    };
    let (mut ours, mut theirs) = (kept_rows(kept, false), asked(&["-pix_fmt", ffmpeg_name(kind)])?);
    let mut of = "all";
    // a 4:4:4 picture is made 4:2:0 in more than one way, its luma is as decoded
    if kind == "i420" && same(&ours, &theirs) == 0 {
        (ours, theirs) = (kept_rows(kept, true), asked(&["-vf", "extractplanes=y"])?);
        of = "luma";
    }
    let mut wrong = Vec::new();
    if ours.len() != theirs.len() {
        wrong.push(format!("{} pictures, theirs {}", ours.len(), theirs.len()));
    }
    let mut pairs = ours.iter().zip(&theirs).enumerate();
    if let Some((at, (one, other))) = pairs.clone().find(|(_, (a, b))| (a.1, a.2) != (b.1, b.2)) {
        let held = ours.iter().filter(|a| theirs.iter().any(|b| (a.1, a.2) == (b.1, b.2))).count();
        let same = same(&ours, &theirs);
        wrong.push(format!(
            "{of} of picture {at} is {one:?} of {other:?}, {same} the same, {held} of ours in theirs"
        ));
    }
    let lead = ours.first().zip(theirs.first()).map_or(0, |(a, b)| a.0 - b.0);
    // a stamp of theirs is in the ticks of the stream
    if let Some((at, (one, other))) = pairs.find(|(_, (a, b))| (a.0 - b.0 - lead).abs() > 1_000_000)
    {
        wrong.push(format!("picture {at} at {} of {}, lead {lead}", one.0, other.0));
    }
    let shape = kept.pictures.first().map(|(shape, _, _)| shape.clone()).unwrap_or_default();
    match wrong.is_empty() {
        true => Ok(format!("{} {of} {shape:?} lead {lead}", ours.len())),
        false => Err(wrong.join(", ")),
    }
}

fn samples(bytes: &[u8], kind: &str) -> Vec<f32> {
    let of_32 = |octets: &[u8; 4]| i32::from_le_bytes(*octets) as f32 / 2_147_483_648.0;
    match kind {
        "s16" => {
            let each = bytes.as_chunks().0.iter();
            each.map(|octets| f32::from(i16::from_le_bytes(*octets)) / 32_768.0).collect()
        }
        "s24" => {
            let each = bytes.as_chunks::<3>().0.iter();
            each.map(|&[low, mid, high]| of_32(&[0, low, mid, high])).collect()
        }
        "s32" => bytes.as_chunks().0.iter().map(of_32).collect(),
        "u8" => bytes.iter().map(|octet| (f32::from(*octet) - 128.0) / 128.0).collect(),
        _ => bytes.as_chunks().0.iter().map(|octets| f32::from_le_bytes(*octets)).collect(),
    }
}

fn furthest(ours: &[f32], theirs: &[f32]) -> f32 {
    ours.iter().zip(theirs).map(|(one, other)| (one - other).abs()).fold(0.0, f32::max)
}

/// How far ours starts past theirs in frames, by the stretch of theirs one in ours matches.
fn lag(ours: &[f32], theirs: &[f32], channels: usize) -> Option<i64> {
    let frames = ours.len() / channels;
    let from = (frames / 2).min(20_000);
    let stretch = &ours[from * channels..(from + 512.min(frames - from)) * channels];
    if stretch.iter().all(|one| one.abs() < 0.001) {
        return None;
    }
    let count = (theirs.len() / channels).saturating_sub(stretch.len() / channels);
    (0..=count)
        .find(|at| furthest(stretch, &theirs[at * channels..]) < ROUNDING * 4.0)
        .map(|at| at as i64 - from as i64)
}

fn sound(path: &Path, map: &str, family: &str, kept: &Kept) -> Result<String, String> {
    let Some(shape) = &kept.sound_shape else { return Err("no sound".into()) };
    let (codec, format) = match &shape.kind[..] {
        "u8" => ("pcm_u8", "u8"),
        "s16" => ("pcm_s16le", "s16le"),
        "s24" => ("pcm_s24le", "s24le"),
        "s32" => ("pcm_s32le", "s32le"),
        _ => ("pcm_f32le", "f32le"),
    };
    // the library ours is built from, FFmpeg's own rounds apart
    let decoder: &[&str] = if family == "opus" { &["-c:a", "libopus"] } else { &[] };
    let theirs = ffmpeg_by(decoder, path, &["-map", map, "-c:a", codec, "-f", format])?;
    let channels = (shape.sides.1 as usize).max(1);
    let (ours, theirs) = (samples(&kept.sound, &shape.kind), samples(&theirs, &shape.kind));
    let frames = (ours.len() / channels, theirs.len() / channels);
    let apart = furthest(&ours, &theirs);
    let told = format!("{shape:?} {frames:?} apart {apart:.6} from {:?}", kept.sound_from);
    if frames.0 == frames.1 && apart <= ROUNDING && kept.turns == 0 {
        return Ok(told);
    }
    let lag = lag(&ours, &theirs, channels);
    Err(format!("{told} lag {lag:?} turns {}", kept.turns))
}

struct Line {
    track: String,
    held: Result<String, String>,
}

fn differences(path: &Path) -> Vec<Line> {
    let line = |track: &str, why: String| Line { track: track.into(), held: Err(why) };
    let film = match opened(path) {
        Ok(film) => film,
        Err(error) => return vec![line("open", error)],
    };
    let played = match play(path, &film) {
        Ok(played) => played,
        Err(error) => return vec![line("play", error)],
    };
    let mut lines: Vec<Line> = played
        .tracks
        .iter()
        .map(|track| {
            let map = map_of(&film, &track.desc);
            let held = match &track.kept {
                None => Err("no decoder".into()),
                Some(kept) if track.desc.kind == TrackKind::Video => pictures(path, &map, kept),
                Some(kept) => sound(path, &map, track.desc.family, kept),
            };
            Line { track: format!("{} {}", track.desc.id, track.desc.family), held }
        })
        .collect();
    if let Err(error) = &played.end {
        lines.push(line("end", error.clone()));
    }
    for warning in played.warnings {
        lines.push(line("said", warning));
    }
    lines
}

fn files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    for path in paths {
        match path.is_dir() {
            true => files(&path, out),
            false => out.push(path),
        }
    }
}

/// One line of the table, `file | track | difference | why`. The difference by how it starts.
struct Known {
    file: &'static str,
    track: &'static str,
    starts: &'static str,
}

impl Known {
    fn names(&self, file: &str) -> bool {
        self.file.strip_suffix('*').map_or(self.file == file, |start| file.starts_with(start))
    }
}

fn known() -> Vec<Known> {
    let rows = include_str!("fixtures/decoded.txt").lines();
    rows.filter(|row| !row.is_empty() && !row.starts_with('#'))
        .map(|row| {
            let fields: Vec<&str> = row.splitn(4, '|').map(str::trim).collect();
            let [file, track, starts, _why] = fields[..] else { panic!("four fields in {row}") };
            Known { file, track, starts }
        })
        .collect()
}

/// Panics with every difference not in the table and every one of the table not met.
fn hold(paths: &[PathBuf], tell: bool) {
    let table = known();
    let mut wrong = Vec::new();
    for path in paths {
        let name = path.file_name().unwrap().to_string_lossy();
        let mut met: Vec<(&Known, bool)> =
            table.iter().filter(|row| row.names(&name)).map(|row| (row, false)).collect();
        for Line { track, held } in differences(path) {
            let told = held.as_ref().unwrap_or_else(|why| why);
            if tell {
                println!(
                    "{name} | {track} | {} | {told}",
                    ["DIFFERS", "same"][usize::from(held.is_ok())]
                );
            }
            let Err(why) = held else { continue };
            let mut rows = met.iter_mut();
            match rows.find(|(row, _)| track.starts_with(row.track) && why.starts_with(row.starts))
            {
                Some((_, seen)) => *seen = true,
                None => wrong.push(format!("{name} | {track} | {why}")),
            }
        }
        for (row, _) in met.iter().filter(|(_, seen)| !seen) {
            wrong.push(format!("{name} matches now, not | {} | {}", row.track, row.starts));
        }
    }
    assert!(wrong.is_empty(), "{} of {} files\n{}", wrong.len(), paths.len(), wrong.join("\n"));
}

fn skips() -> bool {
    let found = Command::new("ffmpeg").env_remove("LD_LIBRARY_PATH").arg("-version").output();
    let missing = !found.is_ok_and(|out| out.status.success());
    if missing {
        eprintln!("skipped, no ffmpeg");
    }
    missing
}

#[test]
fn a_directory_of_films_decodes_as_ffmpeg_decodes_it() {
    let Some(dir) = std::env::var_os("PF_DECODED_DIR") else { return };
    let mut paths = Vec::new();
    files(Path::new(&dir), &mut paths);
    assert!(!paths.is_empty(), "no files below {}", dir.display());
    hold(&paths, true);
}

#[test]
fn the_fixtures_decode_as_ffmpeg_decodes_them() {
    if skips() {
        return;
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut paths = Vec::new();
    for dir in ["plugins/containers/tests/fixtures/mp4", "lib/probe/tests/fixtures"] {
        files(&root.join(dir), &mut paths);
    }
    for name in ["aac", "flac", "mp3"] {
        paths.push(root.join(format!("plugins/containers/tests/fixtures/bare/{name}.mka")));
    }
    let film = |path: &PathBuf| {
        path.extension().is_some_and(|kind| {
            ["mkv", "mka", "webm", "mp4", "m4a", "mov"].iter().any(|known| kind == *known)
        })
    };
    paths.retain(film);
    assert!(paths.len() > 20, "{} fixtures", paths.len());
    hold(&paths, false);
}

/// Films ffmpeg writes, a file name and the arguments ahead of it.
const MADE: &[(&str, &str)] = &[
    ("h264_b_ac3.mkv", "-c:v libx264 -bf 3 -g 10 -c:a ac3"),
    (
        "h264_b_eac3_frag.mp4",
        "-c:v libx264 -bf 3 -g 10 -c:a eac3 -movflags frag_keyframe+delay_moov",
    ),
    ("h264_aac.mp4", "-c:v libx264 -bf 0 -c:a aac"),
    ("hevc10_flac.mkv", "-c:v libx265 -pix_fmt yuv420p10le -x265-params log-level=none -c:a flac"),
    ("hevc_aac51.mp4", "-c:v libx265 -x265-params log-level=none -c:a aac -ac 6"),
    ("mpeg4_b_mp3.mkv", "-c:v mpeg4 -bf 2 -g 10 -c:a libmp3lame"),
    ("mpeg4_b_pcm24.mov", "-c:v mpeg4 -bf 2 -g 10 -c:a pcm_s24be"),
    ("ntsc_alac.mov", "-c:v mpeg4 -r 30000/1001 -c:a alac"),
    ("opus51.mka", "-vn -c:a libopus -ac 6"),
    ("opus51.mp4", "-vn -c:a libopus -ac 6"),
    ("vp8_vorbis.webm", "-c:v libvpx -deadline realtime -cpu-used 8 -g 10 -c:a libvorbis"),
    ("vp9_opus.webm", "-c:v libvpx-vp9 -deadline realtime -cpu-used 8 -g 10 -c:a libopus"),
];

/// Films cut from another of them without coding it again, a file name, the other,
/// the arguments ahead of it and behind.
const CUT: &[(&str, &str, &str, &str)] = &[
    ("cut_in_pcm.mov", "mpeg4_b_pcm24.mov", "-ss 0.25", ""),
    // copied, coded into its fragments its order varies and ffmpeg drops a picture of some
    ("h264_every.mp4", "h264_aac.mp4", "", "-movflags frag_every_frame+empty_moov"),
    // the edit starts inside a picture that is stored behind the second key
    (
        "cut_in_lead.mp4",
        "mpeg4_b_mp3.mkv",
        "-ss 0.46",
        "-an -movflags dash+delay_moov+frag_keyframe",
    ),
];

const SOURCES: &str = "-f lavfi -i testsrc2=size=64x48:rate=25:duration=1.2 -f lavfi \
    -i sine=440:r=48000:d=1.2 -threads 1 -pix_fmt yuv420p";

/// False where ffmpeg is built without what `args` name.
fn write(args: &str, path: &Path) -> bool {
    let made = Command::new("ffmpeg")
        .env_remove("LD_LIBRARY_PATH")
        .args(["-v", "error", "-nostdin", "-y"])
        .args(args.split_whitespace())
        .arg(path)
        .output()
        .unwrap();
    if !made.status.success() {
        let said = String::from_utf8_lossy(&made.stderr);
        eprintln!("skipped {}, {}", path.display(), said.lines().next().unwrap_or(""));
    }
    made.status.success()
}

#[test]
fn films_ffmpeg_writes_decode_as_it_decodes_them() {
    if skips() {
        return;
    }
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("decoded");
    std::fs::create_dir_all(&dir).unwrap();
    let mut paths: Vec<PathBuf> = MADE
        .iter()
        .map(|(name, args)| (dir.join(name), format!("{SOURCES} {args}")))
        .filter_map(|(path, args)| write(&args, &path).then_some(path))
        .collect();
    for (name, whole, ahead, behind) in CUT {
        let (cut, whole) = (dir.join(name), dir.join(whole));
        if write(&format!("{ahead} -i {} -c copy {behind}", whole.display()), &cut) {
            paths.push(cut);
        }
    }
    hold(&paths, false);
}
