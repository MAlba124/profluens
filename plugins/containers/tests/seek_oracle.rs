//! Holds every seek of the Matroska and MP4 demuxers to what straight play of the same file has,
//! by the contract in `common/seek/due.rs`. ffprobe confirms straight play where it is installed.
//! `PF_SEEK_DIR=dir` seeks in every file below `dir` too, at more targets, and `PF_SEEK_SAY=1`
//! prints every difference and not the first of each kind.
//!
//! `fixtures/seek/known.txt` names each difference that is known and why it stands. One not named
//! fails, and one named that is gone fails, so a fix takes its line out. One that hangs on how far
//! the walk had read when the seek came is named with `may` and need not show.

#![cfg(all(
    feature = "mkv_demux",
    feature = "mkv_mux",
    feature = "mp4_demux",
    feature = "mp4_mux"
))]
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

#[path = "common/oracle/mod.rs"]
mod oracle;
#[path = "common/seek/mod.rs"]
mod seek;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use profluens_core::pipeline::SeekMode;
use profluens_probe::TrackKind;

use oracle::play::NOT_CODED;
use seek::due::{Asked, faults, is_key, lands, ms};
use seek::play::{Film, Form, Jump, Ran, Stop, Track, Unit};

/// One line of the table, `file | difference | why`. The difference by words of it in their order,
/// `sound late` is of any way to seek.
struct Known {
    file: &'static str,
    words: &'static str,
    always: bool,
}

impl Known {
    fn names(&self, difference: &str) -> bool {
        let mut said = difference.split_whitespace();
        self.words.split_whitespace().all(|word| said.any(|other| other == word))
    }
}

const KNOWN: &str = include_str!("fixtures/seek/known.txt");
/// What `ffprobe_oracle.rs` knows of straight play.
const PROBED: &str = include_str!("fixtures/oracle/known.txt");

fn known(rows: &'static str) -> Vec<Known> {
    let rows = rows.lines();
    rows.filter(|row| !row.is_empty() && !row.starts_with('#'))
        .map(|row| {
            let mut fields = row.splitn(3, " | ");
            let (file, words) = (fields.next().unwrap(), fields.next().expect("a difference"));
            assert!(fields.next().is_some_and(|why| !why.is_empty()), "no reason in {row}");
            let (words, always) = match words.strip_prefix("may ") {
                Some(words) => (words, false),
                None => (words, true),
            };
            Known { file, words, always }
        })
        .collect()
}

/// How many keys a file is sought around, and jumps from one place to the next.
#[derive(Clone, Copy)]
struct Breadth {
    keys: usize,
    second: usize,
    /// One target of so many is sought in the rarer ways too.
    every: usize,
    /// Files of other kinds or that do not open are passed over.
    others: bool,
}

const FEW: Breadth = Breadth { keys: 3, second: 2, every: 3, others: false };
const MANY: Breadth = Breadth { keys: 9, second: 6, every: 1, others: true };

const MS: u64 = 1_000_000;

fn thinned<T: Copy>(all: &[T], most: usize) -> Vec<T> {
    if all.len() <= most {
        return all.to_vec();
    }
    (0..most).map(|nth| all[nth * (all.len() - 1) / (most - 1).max(1)]).collect()
}

/// The start, around each key and between two pictures behind it, around the last frame and the
/// end, and around the captions.
fn targets(film: &Film, lines: &[Vec<Unit>], breadth: Breadth) -> Vec<u64> {
    let of = |kind| film.tracks.iter().position(|track| track.kind == kind);
    let lead = of(TrackKind::Video).or(of(TrackKind::Audio)).unwrap_or(0);
    let mut shown: Vec<u64> = lines[lead].iter().filter_map(|unit| unit.pts).collect();
    shown.sort_unstable();
    let keys: Vec<u64> =
        lines[lead].iter().filter(|unit| is_key(unit)).filter_map(|unit| unit.pts).collect();
    let mut out = vec![0];
    for key in thinned(&keys, breadth.keys) {
        out.extend([key.saturating_sub(MS), key, key + MS]);
        let on = shown.partition_point(|at| *at <= key);
        if let Some(pair) = shown.get(on + 2..on + 4) {
            out.push(pair[0].midpoint(pair[1]));
        }
    }
    let last = |unit: &Unit| Some(unit.pts?.max(unit.end().unwrap_or(0)));
    let end = lines.iter().flatten().filter_map(last).max().unwrap_or(0);
    out.extend(shown.last());
    out.extend([end, end + 5_000 * MS]);
    for (_, line) in
        film.tracks.iter().zip(lines).filter(|(track, _)| track.kind == TrackKind::Text)
    {
        for unit in thinned(line, breadth.keys) {
            let Some(pts) = unit.pts else { continue };
            out.extend([pts, pts + unit.lasts.unwrap_or(400 * MS) / 2]);
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// Differences by how they start, each with its first instance and how many there are.
type Seen = BTreeMap<String, (String, usize)>;

fn note(seen: &mut Seen, starts: String, how: String) {
    if std::env::var_os("PF_SEEK_SAY").is_some() {
        eprintln!("{starts} | {how}");
    }
    seen.entry(starts).or_insert((how, 0)).1 += 1;
}

fn name(kind: TrackKind) -> &'static str {
    match kind {
        TrackKind::Video => "video",
        TrackKind::Audio => "sound",
        _ => "text",
    }
}

struct Way<'a> {
    pull: bool,
    links: &'a [usize],
    /// What `links` are, in words.
    linked: &'a str,
}

fn silent(film: &Film, way: &Way<'_>) -> bool {
    way.links.iter().all(|link| film.tracks[*link].kind == TrackKind::Text)
}

/// One play with `jumps`, held to `lines`.
fn sought(film: &Film, lines: &[Vec<Unit>], way: &Way<'_>, jumps: &[Jump], seen: &mut Seen) {
    let last = jumps[jumps.len() - 1];
    let nth = match jumps {
        [_, _] => " twice",
        [Jump { after: 0, .. }] => " at once",
        _ => "",
    };
    let side = if way.pull { "pulled" } else { "pushed" };
    let starts = format!("{side} {} {:?}{nth}", way.linked, last.mode);
    let from = match jumps {
        [first, _] => format!("behind one to {}, ", ms(Some(first.to))),
        _ => String::new(),
    };
    let Ran { pads, lands: point, ended } = match film.play(way.pull, way.links, jumps) {
        Ok(ran) => ran,
        // a file so short that it is over is no seek
        Err(Stop::Over(_)) => return,
        // nothing says where a time lies, and nothing is read for it but beside a key or a sound
        Err(Stop::Unseekable) if !film.placed && (!way.pull || silent(film, way)) => return,
        Err(stop) => {
            return note(
                seen,
                format!("{starts} {stop}"),
                format!("{from}to {}", ms(Some(last.to))),
            );
        }
    };
    let video = |link: &&usize| film.tracks[**link].kind == TrackKind::Video;
    let first_video = way.links.iter().find(video).copied();
    let asked = Asked {
        form: film.form,
        to: last.to,
        mode: last.mode,
        point,
        seeks: jumps.len(),
        beside_video: first_video.is_some(),
        first_video: false,
        indexed: film.indexed,
        fragmented: film.fragmented,
        pull: way.pull,
    };
    if let Some(fault) = first_video.and_then(|link| lands(&asked, &lines[link])) {
        note(seen, format!("{starts} {}", fault.what), format!("{from}{}", fault.how));
    }
    if !ended && (last.mode != SeekMode::Key || first_video.is_none()) {
        note(seen, format!("{starts} never ends"), format!("{from}to {}", ms(Some(last.to))));
    }
    for (link, heard) in way.links.iter().zip(&pads) {
        let track = &film.tracks[*link];
        let asked = Asked { first_video: first_video == Some(*link), ..asked };
        for fault in faults(&asked, track, &lines[*link], heard) {
            let pad = format!("{starts} {} {link} {}", name(track.kind), fault.what);
            note(seen, pad, format!("{from}{}", fault.how));
        }
    }
}

/// How straight play differs from what ffprobe lists, by the reader both are held to.
fn truth(path: &Path, film: &Film, lines: &[Vec<Unit>], straight: &[&str], seen: &mut Seen) {
    let (Ok(ours), Ok(theirs)) = (oracle::ours(&film.file), oracle::theirs(path)) else { return };
    for diff in oracle::compare(oracle::form(&film.file), &ours, &theirs) {
        let how = diff.to_string();
        let stands = straight.iter().any(|starts| how.starts_with(starts));
        if matches!(diff.what, "count" | "pts" | "key") && !stands {
            note(seen, format!("ffprobe track {} {}", diff.track, diff.what), how);
        }
    }
    let mut lanes = ours.iter();
    for (at, (track, line)) in film.tracks.iter().zip(lines).enumerate() {
        let kind = match track.kind {
            TrackKind::Video => oracle::Kind::Video,
            TrackKind::Audio => oracle::Kind::Audio,
            _ => continue,
        };
        let Some(lane) = lanes.find(|lane| lane.kind == kind) else { continue };
        let read = lane.packets.iter().filter(|packet| packet.size > 0);
        // the element stamps sound from its priming on, a Matroska one tells the decoder
        let on = if film.form == Form::Mp4 { lane.delay } else { 0 };
        let read = read.map(|packet| (packet.pts.map(|pts| (pts + on).max(0) as u64), packet.key));
        let sound = track.kind == TrackKind::Audio;
        let played = line.iter().map(|unit| (unit.pts, is_key(unit) || sound));
        let mut read: Vec<_> = read.map(|(pts, key)| (pts, key || sound)).collect();
        let mut played: Vec<_> = played.collect();
        if lane.retimed {
            // each picture has the time of another, together they have them all
            read.sort_unstable();
            played.sort_unstable();
            // a VOP not coded is not put out, its time goes with it but for one behind packed ones
            let bare = |packet: &&oracle::Packet| (1..=NOT_CODED).contains(&packet.size);
            let bare = lane.packets.iter().filter(bare).count();
            if lane.codec == "mpeg4/asp"
                && (1..=bare).contains(&read.len().saturating_sub(played.len()))
            {
                let shows = |at: Option<u64>| played.binary_search_by_key(&at, |one| one.0).is_ok();
                read.retain(|one| shows(one.0));
            }
            read.iter_mut().zip(&played).for_each(|(read, played)| read.1 = played.1);
        }
        let other = read.iter().zip(&played).position(|(read, played)| {
            let near = |read: u64| played.0.is_some_and(|pts| pts.abs_diff(read) <= 1);
            read.0.is_some_and(|pts| !near(pts) || read.1 != played.1)
        });
        if other.is_some() || read.len() != line.len() {
            let how = format!("from unit {other:?} of {}", line.len());
            note(seen, format!("straight {} {at} unlike the reader", name(track.kind)), how);
        }
    }
}

/// `probed` holds what is known to differ from ffprobe, None where it is not asked.
fn differences(path: &Path, breadth: Breadth, probed: Option<Vec<&str>>) -> Seen {
    let mut seen = Seen::new();
    let film = match Film::open(std::fs::read(path).unwrap()) {
        Ok(film) => film,
        // whether it should is `ffprobe_oracle.rs`'s
        Err(stop) if breadth.others => {
            eprintln!("skipped {}, {stop}", path.display());
            return seen;
        }
        Err(stop) => {
            note(&mut seen, stop.to_string(), String::new());
            return seen;
        }
    };
    let all: Vec<usize> = (0..film.tracks.len()).collect();
    if all.is_empty() {
        return seen;
    }
    let lines: Vec<Vec<Unit>> = match film.play(false, &all, &[]) {
        Ok(ran) => ran.pads.into_iter().map(|heard| heard.units).collect(),
        Err(stop) => {
            note(&mut seen, format!("straight {stop}"), String::new());
            return seen;
        }
    };
    if lines.iter().all(Vec::is_empty) {
        return seen;
    }
    // what a list shows again only a source that goes back plays
    let back = film.form == Form::Mp4
        && oracle::mp4_reader(&film.file).is_ok_and(|reader| oracle::goes_back(&reader));
    let again = back.then(|| film.play(true, &all, &[]));
    let again: Option<Vec<Vec<Unit>>> = match again.transpose() {
        Ok(ran) => ran.map(|ran| ran.pads.into_iter().map(|heard| heard.units).collect()),
        Err(stop) => {
            note(&mut seen, format!("straight pulled {stop}"), String::new());
            return seen;
        }
    };
    if let Some(straight) = probed {
        truth(path, &film, again.as_ref().unwrap_or(&lines), &straight, &mut seen);
    }
    // what plays beside a video has other restarts than what plays alone
    let is_video = |track: &&Track| track.kind == TrackKind::Video;
    let videos = film.tracks.iter().filter(is_video).count();
    let video = videos > 0;
    let own = |at: &&usize| all.len() > 1 && (!is_video(&&film.tracks[**at]) || videos > 1);
    let alone: Vec<(Vec<usize>, String)> = all
        .iter()
        .filter(own)
        .map(|at| (vec![*at], format!("{} alone", name(film.tracks[*at].kind))))
        .collect();
    for pull in [false, true] {
        let lines = again.as_ref().filter(|_| pull).unwrap_or(&lines);
        let targets = targets(&film, lines, breadth);
        let way = Way { pull, links: &all, linked: "all" };
        for (nth, &to) in targets.iter().enumerate() {
            let mut jump = |after, mode| {
                sought(&film, lines, &way, &[Jump { after, to, mode }], &mut seen);
            };
            jump(3, SeekMode::Accurate);
            jump(3, SeekMode::Keyframe);
            if nth % breadth.every == 0 {
                // as a player resumes, and with the file read further, back as often as on
                jump(0, SeekMode::Accurate);
                jump(60, SeekMode::Accurate);
                jump(3, SeekMode::Preview);
            }
            if nth % 3 == 1 && video {
                jump(3, SeekMode::Key);
            }
        }
        let pairs = thinned(&targets, breadth.second);
        for (nth, &to) in pairs.iter().enumerate() {
            for (after, on) in [(0, 1), (2, pairs.len() - 1)] {
                let first = Jump { after: 3, to, mode: SeekMode::Accurate };
                let to = pairs[(nth + on) % pairs.len()];
                let mode = if nth % 2 == 0 { SeekMode::Accurate } else { SeekMode::Keyframe };
                sought(&film, lines, &way, &[first, Jump { after, to, mode }], &mut seen);
            }
        }
        for (links, linked) in &alone {
            let way = Way { pull, links, linked };
            for to in thinned(&targets, 2 * breadth.keys) {
                let jump = Jump { after: 1, to, mode: SeekMode::Accurate };
                sought(&film, lines, &way, &[jump], &mut seen);
            }
        }
    }
    seen
}

fn hold(paths: &[PathBuf], breadth: Breadth) {
    let table = known(KNOWN);
    let straight = known(PROBED);
    let probed = oracle::have("ffprobe");
    let (next, wrong) = (AtomicUsize::new(0), Mutex::new(Vec::new()));
    let work = || {
        while let Some(path) = paths.get(next.fetch_add(1, Ordering::Relaxed)) {
            let file = path.file_name().unwrap().to_string_lossy();
            let straight = straight.iter().filter(|row| row.file == file);
            let straight = probed.then(|| straight.map(|row| row.words).collect());
            let found = differences(path, breadth, straight);
            let rows: Vec<&Known> = table.iter().filter(|row| row.file == file).collect();
            let mut wrong = wrong.lock().unwrap();
            for (starts, (how, count)) in &found {
                if !rows.iter().any(|row| row.names(starts)) {
                    wrong.push(format!("{file} | {starts} | {count} times, {how}"));
                }
            }
            for row in rows.into_iter().filter(|row| row.always) {
                if !found.keys().any(|starts| row.names(starts)) {
                    wrong.push(format!("{file} matches now, not | {}", row.words));
                }
            }
        }
    };
    std::thread::scope(|scope| (0..4).for_each(|_| drop(scope.spawn(work))));
    let mut wrong = wrong.into_inner().unwrap();
    wrong.sort();
    assert!(wrong.is_empty(), "{} in {} files\n{}", wrong.len(), paths.len(), wrong.join("\n"));
}

fn files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            files(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("seek_oracle").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn a_directory_of_files_is_sought_as_it_plays() {
    let Some(dir) = std::env::var_os("PF_SEEK_DIR") else { return };
    let mut paths = Vec::new();
    files(Path::new(&dir), &mut paths);
    assert!(!paths.is_empty(), "no files below {}", dir.display());
    hold(&paths, MANY);
}

#[test]
fn the_fixtures_are_sought_as_they_play() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut paths: Vec<PathBuf> = [
        "mp4/tiny_av.mp4",
        "mp4/bframes_h264.mp4",
        "mp4/moov_last.mp4",
        "mp4/mp4v_mpeg4.mp4",
        "mp4/frag/frag_av.mp4",
        "mp4/frag/frag_hybrid.mp4",
        "mp4/frag/frag_sidx.mp4",
        "mp4/cues_last.mkv",
        "bare/aac.mka",
        "bare/flac.mka",
        "bare/mp3.mka",
    ]
    .iter()
    .map(|name| fixtures.join(name))
    .collect();
    files(&fixtures.join("../../../../lib/probe/tests/fixtures"), &mut paths);
    paths.retain(|path| path.extension().is_some_and(|kind| kind != "opus"));
    hold(&paths, FEW);
}

/// Streams FFmpeg writes, a file name and the arguments behind the inputs, a picture, a tone and
/// text of four lines.
const MADE: &[(&str, &str)] = &[
    ("open_gop.mkv", "-map 0 -map 1 -c:v libx264 -bf 2 -g 12 -x264-params open-gop=1 -c:a aac"),
    ("open_gop.mp4", "-map 0 -map 1 -c:v libx264 -bf 2 -g 12 -x264-params open-gop=1 -c:a aac"),
    ("hevc_cra.mkv", "-map 0 -map 1 -c:v libx265 -x265-params log-level=0:keyint=12 -c:a libopus"),
    ("text.mkv", "-map 0 -map 1 -map 2 -c:v libx264 -g 12 -c:a libmp3lame -c:s srt"),
    ("text.mks", "-map 2 -c:s ass -f matroska"),
    ("text.mp4", "-map 0 -map 1 -map 2 -c:v libx264 -bf 2 -g 12 -c:a aac -c:s mov_text"),
    (
        "front.webm",
        "-map 0 -map 1 -c:v libvpx-vp9 -deadline realtime -cpu-used 8 -g 12 \
        -c:a libopus -cues_to_front 1",
    ),
    ("two_videos.mkv", "-map 0 -map 0 -c:v libx264 -g:v:0 12 -g:v:1 17"),
    ("two_videos.mp4", "-map 0 -map 0 -c:v libx264 -g:v:0 12 -g:v:1 17"),
    ("pcm.mkv", "-map 0 -map 1 -c:v libx264 -g 12 -c:a pcm_s16le"),
    ("pcm.mov", "-map 0 -map 1 -c:v libx264 -g 12 -c:a pcm_s16le"),
    (
        "sidx.mp4",
        "-map 0 -map 1 -c:v libx264 -bf 2 -g 12 -c:a aac \
        -movflags cmaf+frag_keyframe+global_sidx",
    ),
    (
        "live.mp4",
        "-map 0 -map 1 -map 2 -c:v libx264 -bf 2 -g 12 -c:a aac -c:s mov_text \
        -movflags empty_moov+frag_keyframe -write_tmcd 0",
    ),
    ("live_sound.mka", "-map 1 -c:a libopus -f matroska -live 1"),
    (
        "flac_fragments.mp4",
        "-map 0 -map 1 -c:v libx264 -bf 0 -g 25 -c:a flac -strict -2 \
        -movflags empty_moov+frag_keyframe",
    ),
    (
        "a_frame_each.mp4",
        "-map 0 -map 2 -c:v libx264 -bf 2 -g 12 -c:s mov_text \
        -movflags empty_moov+frag_every_frame",
    ),
    ("live.mkv", "-map 0 -map 1 -map 2 -c:v libx264 -bf 2 -g 12 -c:a aac -c:s srt -live 1"),
];

const TEXT: &str = "1\n00:00:00,200 --> 00:00:00,900\nfirst\n\n2\n00:00:00,700 --> 00:00:02,900\n\
    over the next\n\n3\n00:00:01,300 --> 00:00:01,600\nwithin\n\n4\n00:00:03,100 --> \
    00:00:03,500\nlast\n\n";

#[test]
fn films_ffmpeg_writes_are_sought_as_they_play() {
    if !oracle::have("ffmpeg") {
        eprintln!("skipped, no ffmpeg");
        return;
    }
    let dir = scratch("made");
    let text = dir.join("lines.srt");
    std::fs::write(&text, TEXT).unwrap();
    let inputs = format!(
        "-f lavfi -i testsrc2=size=64x48:rate=25:duration=4 -f lavfi -i sine=440:r=48000:d=4 \
        -i {} -pix_fmt yuv420p -threads 1",
        text.display()
    );
    let mut paths = Vec::new();
    for (name, args) in MADE {
        let path = dir.join(name);
        let mut line: Vec<&str> =
            inputs.split_whitespace().chain(args.split_whitespace()).collect();
        line.push(path.to_str().unwrap());
        // an ffmpeg built without the encoder writes nothing
        match oracle::ffmpeg(&line) {
            Ok(_) => paths.push(path),
            Err(error) => eprintln!("skipped {name}, {}", error.lines().next().unwrap_or("")),
        }
    }
    if let Some(path) = paths.iter().find(|path| path.ends_with("text.mp4")).cloned() {
        let file = oracle::decode_timed(&std::fs::read(path).unwrap());
        let twice: &[(u32, i64)] = &[(3_840, 0), (3_840, 0)];
        let back = oracle::edited(&file, &[twice, twice, twice]);
        for (name, file) in [("decode_timed.mp4", file), ("decode_timed_twice.mp4", back)] {
            paths.push(dir.join(name));
            std::fs::write(dir.join(name), file).unwrap();
        }
    }
    hold(&paths, FEW);
}

#[test]
fn films_built_here_are_sought_as_they_play() {
    let dir = scratch("built");
    let write = |(name, file): (&str, Vec<u8>)| {
        let path = dir.join(name);
        std::fs::write(&path, file).unwrap();
        path
    };
    hold(&seek::built::films().into_iter().map(write).collect::<Vec<_>>(), FEW);
}
