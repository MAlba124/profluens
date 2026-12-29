//! Holds the Matroska and MP4 demuxers to FFmpeg's, track by track and packet by packet, and what
//! their elements put out to what they read. Skips without ffprobe. `PF_ORACLE_DIR=dir` reads
//! every file below `dir` too.
//!
//! `fixtures/oracle/known.txt` names each difference that is known and why it stands. One not
//! named fails, and one named that is gone fails, so a fix takes its line out.

#![cfg(all(feature = "mkv_demux", feature = "mp4_demux"))]
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

#[path = "common/oracle/mod.rs"]
mod oracle;

use std::path::{Path, PathBuf};

use profluens_containers::mkv::ebml::{self, id};

/// One line of the table, `file | difference | why`. The difference by how it starts.
struct Known {
    file: &'static str,
    starts: &'static str,
}

fn known() -> Vec<Known> {
    let rows = include_str!("fixtures/oracle/known.txt").lines();
    rows.filter(|row| !row.is_empty() && !row.starts_with('#'))
        .map(|row| {
            let mut fields = row.splitn(3, " | ");
            let (file, starts) = (fields.next().unwrap(), fields.next().expect("a difference"));
            assert!(fields.next().is_some_and(|why| !why.is_empty()), "no reason in {row}");
            Known { file, starts }
        })
        .collect()
}

fn differences(path: &Path) -> Vec<String> {
    let file = std::fs::read(path).unwrap();
    let mut out: Vec<String> = match (oracle::ours(&file), oracle::theirs(path)) {
        (Ok(ours), Ok(theirs)) => {
            let diffs = oracle::compare(oracle::form(&file), &ours, &theirs);
            diffs.iter().map(ToString::to_string).collect()
        }
        (Err(ours), Ok(_)) => vec![format!("refused by us, {ours}")],
        (Ok(_), Err(_)) => vec!["refused by ffmpeg".into()],
        (Err(_), Err(_)) => return Vec::new(),
    };
    match oracle::play::diffs(path, &file) {
        Ok(played) => out.extend(played),
        Err(error) => out.push(format!("does not play, {error}")),
    }
    out
}

/// Panics with every difference not in the table and every one of the table not met.
fn hold(paths: &[PathBuf]) {
    let table = known();
    let mut wrong = Vec::new();
    for path in paths {
        let name = path.file_name().unwrap().to_string_lossy();
        let found = differences(path);
        let rows: Vec<&Known> = table.iter().filter(|row| row.file == name).collect();
        for diff in &found {
            if !rows.iter().any(|row| diff.starts_with(row.starts)) {
                wrong.push(format!("{name} | {diff}"));
            }
        }
        for row in rows {
            if !found.iter().any(|diff| diff.starts_with(row.starts)) {
                wrong.push(format!("{name} matches now, not | {}", row.starts));
            }
        }
    }
    assert!(wrong.is_empty(), "{} of {} files\n{}", wrong.len(), paths.len(), wrong.join("\n"));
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

fn skips(tool: &str) -> bool {
    let missing = !oracle::have(tool);
    if missing {
        eprintln!("skipped, no {tool}");
    }
    missing
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("ffprobe_oracle").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn a_directory_of_files_reads_as_ffmpeg_reads_it() {
    let Some(dir) = std::env::var_os("PF_ORACLE_DIR") else { return };
    let mut paths = Vec::new();
    files(Path::new(&dir), &mut paths);
    assert!(!paths.is_empty(), "no files below {}", dir.display());
    hold(&paths);
}

#[test]
fn the_fixtures_read_as_ffmpeg_reads_them() {
    if skips("ffprobe") {
        return;
    }
    let mut paths: Vec<PathBuf> = [
        "mp4/tiny_av.mp4",
        "mp4/tiny_h264.mp4",
        "mp4/bframes_h264.mp4",
        "mp4/moov_last.mp4",
        "mp4/mp4v_mpeg1.mp4",
        "mp4/mp4v_mpeg2.mp4",
        "mp4/mp4v_mpeg4.mp4",
        "mp4/frag/frag_av.mp4",
        "mp4/frag/frag_hybrid.mp4",
        "mp4/frag/frag_sidx.mp4",
        "mp4/cues_last.mkv",
        "mkv/mkvmerge.mks",
        "bare/aac.mka",
        "bare/flac.mka",
        "bare/mp3.mka",
    ]
    .iter()
    .map(|name| fixture(name))
    .collect();
    files(&fixture("../../../../lib/probe/tests/fixtures"), &mut paths);
    paths.retain(|path| path.extension().is_some_and(|kind| kind != "opus"));
    hold(&paths);
}

/// Streams FFmpeg writes, a file name and the arguments ahead of it.
const MADE: &[(&str, &str)] = &[
    ("h264_b_aac.mp4", "-c:v libx264 -bf 3 -g 10 -c:a aac"),
    ("h264_b_aac_neg.mp4", "-c:v libx264 -bf 3 -g 10 -c:a aac -movflags negative_cts_offsets"),
    ("h264_b_frag.mp4", "-c:v libx264 -bf 3 -g 10 -c:a aac -movflags frag_keyframe+empty_moov"),
    ("h264_b_cmaf.mp4", "-c:v libx264 -bf 3 -g 10 -c:a aac -movflags cmaf+frag_keyframe"),
    ("h264_every.mp4", "-c:v libx264 -bf 0 -c:a aac -movflags frag_every_frame+empty_moov"),
    ("h264_b_opus.mkv", "-c:v libx264 -bf 3 -g 10 -c:a libopus"),
    ("vp9_opus.webm", "-c:v libvpx-vp9 -deadline realtime -cpu-used 8 -g 10 -c:a libopus"),
    ("mpeg4_b_mp3.mp4", "-c:v mpeg4 -bf 2 -g 10 -c:a libmp3lame"),
    ("mpeg4_b_flac.mkv", "-c:v mpeg4 -bf 2 -g 10 -c:a flac"),
    ("ntsc_alac.mov", "-c:v mpeg4 -r 30000/1001 -c:a alac"),
    ("film_pcm.mov", "-c:v mpeg4 -r 24000/1001 -c:a pcm_s16le"),
    ("odd_rate_ac3.mkv", "-c:v mpeg4 -r 1001/50 -c:a ac3"),
    ("mpeg2_dts.mov", "-c:v mpeg2video -g 10 -c:a dca -ac 2 -strict -2"),
    ("mpeg1_dts.mp4", "-c:v mpeg1video -g 10 -c:a dca -ac 2 -strict -2"),
    ("xvid_mp2.mov", "-c:v mpeg4 -tag:v XVID -g 10 -c:a mp2"),
    ("avc4_ac3.mp4", "-c:v libx264 -tag:v avc4 -bf 3 -g 10 -c:a ac3 -tag:a mp4a"),
    ("h264_eac3.mp4", "-c:v libx264 -g 10 -c:a eac3 -tag:a mp4a"),
    ("h264_vorbis.mp4", "-c:v libx264 -g 10 -c:a libvorbis"),
    ("h264_truehd.mp4", "-c:v libx264 -g 10 -c:a truehd -ac 2 -strict -2"),
];

#[test]
fn files_ffmpeg_writes_read_as_it_reads_them() {
    if skips("ffprobe") || skips("ffmpeg") {
        return;
    }
    let dir = scratch("made");
    let mut paths = Vec::new();
    for (name, args) in MADE {
        let path = dir.join(name);
        let mut line = "-f lavfi -i testsrc2=size=64x48:rate=25:duration=1.2 -f lavfi \
            -i sine=440:r=48000:d=1.2 -threads 1 -pix_fmt yuv420p"
            .split_whitespace()
            .chain(args.split_whitespace())
            .collect::<Vec<_>>();
        line.push(path.to_str().unwrap());
        // an ffmpeg built without the encoder writes nothing
        match oracle::ffmpeg(&line) {
            Ok(_) => paths.push(path),
            Err(error) => eprintln!("skipped {name}, {}", error.lines().next().unwrap_or("")),
        }
    }
    hold(&paths);
}

/// Where the box at `path` starts, the `nth` of each kind.
fn place(file: &[u8], path: &[(&[u8; 4], usize)]) -> usize {
    let (mut at, mut end) = (0, file.len());
    for (depth, (kind, nth)) in path.iter().enumerate() {
        let mut left = *nth;
        loop {
            assert!(at < end, "no {}", String::from_utf8_lossy(*kind));
            if &file[at + 4..at + 8] == *kind {
                if left == 0 {
                    break;
                }
                left -= 1;
            }
            at += size(file, at);
        }
        if depth + 1 < path.len() {
            end = at + size(file, at);
            // past the counts of an `stsd` and the fields of a visual sample entry
            at += match *kind {
                b"stsd" => 16,
                b"avc1" => 86,
                _ => 8,
            };
        }
    }
    at
}

fn size(file: &[u8], at: usize) -> usize {
    u32::from_be_bytes(file[at..at + 4].try_into().unwrap()) as usize
}

fn put(file: &mut [u8], at: usize, value: u32) {
    file[at..at + 4].copy_from_slice(&value.to_be_bytes());
}

/// `boxed` put at the end of the box at `path`, of a movie behind its media.
fn grown(file: &[u8], path: &[(&[u8; 4], usize)], boxed: &[u8]) -> Vec<u8> {
    let mut out = file.to_vec();
    for depth in 1..=path.len() {
        let at = place(file, &path[..depth]);
        put(&mut out, at, (size(file, at) + boxed.len()) as u32);
    }
    let at = place(file, path);
    let end = at + size(file, at);
    out.splice(end..end, boxed.iter().copied());
    out
}

const MOOV: (&[u8; 4], usize) = (b"moov", 0);
const TRAK: (&[u8; 4], usize) = (b"trak", 0);
const ONE: u32 = 0x1_0000;

/// Copies of fixtures with one thing changed.
fn mp4s() -> Vec<(&'static str, Vec<u8>)> {
    let movie = std::fs::read(fixture("mp4/moov_last.mp4")).unwrap();
    let pictures = std::fs::read(fixture("mp4/bframes_h264.mp4")).unwrap();
    let with = |path: &[(&[u8; 4], usize)], fields: &[(usize, u32)]| {
        let mut file = movie.clone();
        let at = place(&file, path);
        fields.iter().for_each(|(from, value)| put(&mut file, at + from, *value));
        file
    };
    // a sample entry without a `pasp` leaves the shape to the track's header
    let shaped = |from: usize, value: u32| {
        let at = place(&movie, &[MOOV, TRAK, (b"tkhd", 0)]) + from;
        let mut file = movie.clone();
        put(&mut file, at, value);
        let pasp = file.windows(4).position(|kind| kind == b"pasp").expect("a pasp");
        file[pasp..pasp + 4].copy_from_slice(b"free");
        file
    };
    let width = size(&movie, place(&movie, &[MOOV, TRAK, (b"tkhd", 0)]) + 84) as u32;
    let tkhd = [MOOV, TRAK, (b"tkhd", 0)];
    let mvhd = [MOOV, (b"mvhd", 0)];
    let mdia = |kind| [MOOV, TRAK, (b"mdia", 0), (kind, 0)];
    let stbl = [MOOV, TRAK, (b"mdia", 0), (b"minf", 0), (b"stbl", 0)];
    let entry = [&stbl[..], &[(b"stsd", 0), (b"avc1", 0)]].concat();
    let mut colours = b"\0\0\0\x14colrprof\0\0\0\0\0\0\0\0".to_vec();
    colours.extend_from_slice(b"\0\0\0\x13colrnclx\0\x09\0\x10\0\x09\0");
    let video = place(&movie, &[MOOV, TRAK]);
    let mut twin = movie[video..video + size(&movie, video)].to_vec();
    let header = place(&movie, &tkhd) - video;
    put(&mut twin, header + 20, 3);
    let stts = [&stbl[..], &[(b"stts", 0)]].concat();
    let count = place(&movie, &stts) + 16;
    vec![
        ("matrix_wide.mp4", shaped(48, 2 * ONE)),
        ("track_wide.mp4", shaped(84, 2 * width)),
        ("movie_turned.mp4", with(&mvhd, &[(44, 0), (48, ONE), (56, ONE.wrapping_neg()), (60, 0)])),
        ("mac_english.mov", branded(b"qt  ", with(&mdia(b"mdhd"), &[(28, 0)]))),
        ("elst_count.mp4", with(&[MOOV, TRAK, (b"edts", 0), (b"elst", 0)], &[(12, 0xBD)])),
        ("stts_short.mp4", with(&stts, &[(16, size(&movie, count) as u32 - 1)])),
        ("colr_two.mp4", grown(&movie, &entry, &colours)),
        ("shared_samples.mp4", grown(&movie, &[MOOV], &twin)),
        ("compressed.mov", branded(b"qt  ", compressed(&movie))),
        ("start_codes.mp4", start_codes(&movie)),
        ("mdat_ahead.mp4", mdat_ahead()),
        ("old_ima4.mov", old_sound(b"ima4", 1, [64, 68], 68)),
        ("old_mace.mov", old_sound(b"MAC6", 1, [0, 0], 24)),
        ("old_mp3.mov", old_sound(b".mp3", 1, [64, 24], 24)),
        ("pcm_of_one.mov", old_sound(b"twos", 1, [1, 4], 256)),
        ("pcm_of_two.mov", old_sound(b"twos", 2, [1, 4], 256)),
        ("pcm_of_eight.mov", old_sound(b"sowt", 8, [1, 4], 256)),
        ("fragments_overlap.mp4", overlapped()),
        // parts out of turn, from within a group and one shown twice, each cut between samples
        (
            "edits_back.mp4",
            oracle::edited(
                &movie,
                &[
                    &[(400, 400), (200, 200), (200, 200), (400, 0)],
                    &[(384, 384), (192, 192), (192, 192), (384, 0)],
                ],
            ),
        ),
        ("decode_timed.mp4", oracle::decode_timed(&pictures)),
        ("edits_back_sound.mp4", oracle::edited(&movie, &[&[], &[(256, 320), (320, 0)]])),
    ]
}

/// The units of the first track, H.264, behind start codes in place of the lengths its record
/// states.
fn start_codes(file: &[u8]) -> Vec<u8> {
    let reader = profluens_containers::mp4::Mp4Reader::new(&file[place(file, &[MOOV])..]);
    let mut out = file.to_vec();
    for sample in reader.unwrap().samples().filter(|sample| sample.track() == 0) {
        let (mut at, end) = (sample.offset() as usize, sample.offset() as usize);
        let end = end + sample.size() as usize;
        while at < end {
            let unit = size(file, at);
            put(&mut out, at, 1);
            at += 4 + unit;
        }
    }
    out
}

/// A file that ends in its `moov` with the `moov` in a `cmov`, zlib of stored blocks.
fn compressed(file: &[u8]) -> Vec<u8> {
    let boxed = |kind: &[u8; 4], body: &[u8]| {
        [&((8 + body.len()) as u32).to_be_bytes()[..], kind, body].concat()
    };
    let at = place(file, &[MOOV]);
    let moov = &file[at..];
    let mut cmvd = (moov.len() as u32).to_be_bytes().to_vec();
    cmvd.extend_from_slice(&[0x78, 0x01]);
    for block in moov.chunks(0xFFFF) {
        let len = block.len() as u16;
        cmvd.push(u8::from(block.as_ptr_range().end == moov.as_ptr_range().end));
        cmvd.extend_from_slice(&len.to_le_bytes());
        cmvd.extend_from_slice(&(!len).to_le_bytes());
        cmvd.extend_from_slice(block);
    }
    cmvd.extend_from_slice(&profluens_containers::inflate::adler32(moov).to_be_bytes());
    let cmov = [boxed(b"dcom", b"zlib"), boxed(b"cmvd", &cmvd)].concat();
    [&file[..at], &boxed(b"moov", &boxed(b"cmov", &cmov))].concat()
}

fn branded(brand: &[u8; 4], mut file: Vec<u8>) -> Vec<u8> {
    file[8..12].copy_from_slice(brand);
    file
}

/// A QuickTime movie of 16 bit stereo at 8 kHz of `kind`, its tables one tick a frame with a size
/// of `size`, in two chunks of 3072 and 1280 frames that take `octets` for each 64 frames.
fn old_sound(kind: &[u8; 4], size: u32, packet: [u32; 2], octets: usize) -> Vec<u8> {
    let boxed = |kind: &[u8; 4], body: &[u8]| {
        [&((8 + body.len()) as u32).to_be_bytes()[..], kind, body].concat()
    };
    let words = |words: &[u32]| words.iter().flat_map(|word| word.to_be_bytes()).collect();
    let full = |kind: &[u8; 4], body: &[u32]| {
        let body: Vec<u8> = words(body);
        boxed(kind, &[&[0; 4][..], &body].concat())
    };
    let chunks = [3072, 1280].map(|frames| frames / 64 * octets);
    let mdat: Vec<u8> = (0..chunks[0] + chunks[1]).map(|at| (at * 7 % 251) as u8).collect();
    // version 1, the frames a packet and the octets a frame of all channels
    let mut entry = vec![0, 0, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0, 0, 0, 0, 2, 0, 16];
    entry.extend_from_slice(&[0xFF, 0xFF, 0, 0, 0x1F, 0x40, 0, 0]);
    let packet: Vec<u8> = words(&[packet[0], packet[1] / 2, packet[1], 2]);
    entry.extend(packet);
    let stsd = [&[0, 0, 0, 0, 0, 0, 0, 1][..], &boxed(kind, &entry)].concat();
    let stbl = [
        boxed(b"stsd", &stsd),
        full(b"stts", &[1, 4352, 1]),
        full(b"stsz", &[size, 4352]),
        full(b"stsc", &[2, 1, 3072, 1, 2, 1280, 1]),
        full(b"stco", &[2, 28, 28 + chunks[0] as u32]),
    ];
    let minf = boxed(b"minf", &boxed(b"stbl", &stbl.concat()));
    let hdlr =
        full(b"hdlr", &[u32::from_be_bytes(*b"mhlr"), u32::from_be_bytes(*b"soun"), 0, 0, 0]);
    let mdhd = full(b"mdhd", &[0, 0, 8000, 4352, 0x55C4_0000]);
    let tkhd = [&[0, 0, 1, 0, 4352][..], &[0; 4], &[ONE, 0, 0, 0, ONE, 0, 0, 0, 1 << 30, 0, 0]];
    let mdia = boxed(b"mdia", &[mdhd, hdlr, minf].concat());
    let trak = boxed(b"trak", &[full(b"tkhd", &tkhd.concat()), mdia].concat());
    let mvhd = [&[0, 0, 8000, 4352][..], &[0; 20]].concat();
    let moov = boxed(b"moov", &[full(b"mvhd", &mvhd), trak].concat());
    [boxed(b"ftyp", b"qt  \0\0\0\0qt  "), boxed(b"mdat", &mdat), moov].concat()
}

/// The first fragment's `mdat` ahead of its `moof`, as QuickTime records.
fn mdat_ahead() -> Vec<u8> {
    let file = std::fs::read(fixture("mp4/frag/frag_av.mp4")).unwrap();
    let moof = place(&file, &[(b"moof", 0)]);
    let mdat = moof + size(&file, moof);
    let end = mdat + size(&file, mdat);
    let mut head = file[moof..mdat].to_vec();
    for traf in 0..2 {
        // base-data-offset, the `moof` it stood at
        let at = place(&file, &[(b"moof", 0), (b"traf", traf), (b"tfhd", 0)]) - moof + 20;
        put(&mut head, at, (moof - (mdat - moof)) as u32);
    }
    [&file[..moof], &file[mdat..end], &head, &file[end..]].concat()
}

/// The second fragment's pictures from two before the first's end on.
fn overlapped() -> Vec<u8> {
    let mut file = std::fs::read(fixture("mp4/frag/frag_av.mp4")).unwrap();
    let at = place(&file, &[(b"moof", 1), (b"traf", 0), (b"tfdt", 0)]) + 16;
    let starts = size(&file, at) as u32;
    put(&mut file, at, starts - 2 * 1024);
    file
}

fn element(kind: &[u8], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    ebml::write_binary(&mut out, kind, body);
    out
}

fn number(kind: &[u8], value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    ebml::write_uint(&mut out, kind, value);
    out
}

/// One track and three blocks half a second apart, the first `cued` of them in the Cues.
fn matroska(kind: u64, codec: &str, more: &[u8], cued: usize) -> Vec<u8> {
    let mut out = element(id::EBML, &element(id::DOC_TYPE, b"matroska"));
    let info = element(id::INFO, &number(id::TIMESTAMP_SCALE, 1_000_000));
    let entry = [
        number(id::TRACK_NUMBER, 1),
        number(id::TRACK_UID, 1),
        number(id::TRACK_TYPE, kind),
        element(id::CODEC_ID, codec.as_bytes()),
        more.to_vec(),
    ];
    let tracks = element(id::TRACKS, &element(id::TRACK_ENTRY, &entry.concat()));
    let mut cluster = number(id::TIMESTAMP, 0);
    let mut starts = Vec::new();
    for block in 0..3u16 {
        starts.push(cluster.len() as u64);
        let [high, low] = (block * 500).to_be_bytes();
        let body: &[u8] = match kind {
            // the head of a VP8 key frame of 64x48 (RFC 6386 9.1)
            1 => &[0x10, 0, 0, 0x9D, 1, 0x2A, 64, 0, 48, 0],
            _ => b"a line of ",
        };
        let line = [&[0x81, high, low, 0], body, &[b'0' + block as u8; 12]].concat();
        let held = [element(id::BLOCK, &line), number(id::BLOCK_DURATION, 400)].concat();
        cluster.extend(element(id::BLOCK_GROUP, &held));
    }
    let seek_len = 22;
    let at = seek_len + info.len() + tracks.len();
    let cluster = element(id::CLUSTER, &cluster);
    let point = |(block, start): (usize, &u64)| {
        let place = [
            number(id::CUE_TRACK, 1),
            number(id::CUE_CLUSTER_POSITION, at as u64),
            number(id::CUE_RELATIVE_POSITION, *start),
        ];
        let time = number(id::CUE_TIME, 500 * block as u64);
        let place = element(id::CUE_TRACK_POSITIONS, &place.concat());
        element(id::CUE_POINT, &[time, place].concat())
    };
    let points: Vec<Vec<u8>> = starts.iter().enumerate().take(cued).map(point).collect();
    let cues = element(id::CUES, &points.concat());
    let cues_at = ((at + cluster.len()) as u32).to_be_bytes();
    let seek = [element(id::SEEK_ID, id::CUES), element(id::SEEK_POSITION, &cues_at)];
    let seek = element(id::SEEK_HEAD, &element(id::SEEK, &seek.concat()));
    assert_eq!(seek.len(), seek_len);
    let segment = [seek, info, tracks, cluster, cues].concat();
    out.extend(element(id::SEGMENT, &segment));
    out
}

fn mkvs() -> Vec<(&'static str, Vec<u8>)> {
    let wide = |more: &[u8]| {
        let size = [number(id::PIXEL_WIDTH, 64), number(id::PIXEL_HEIGHT, 48)].concat();
        element(id::VIDEO, &[&size, more].concat())
    };
    let sound = element(id::AUDIO, &number(id::CHANNELS, 2));
    // TrackTimestampScale
    let mut double = Vec::new();
    ebml::write_f32(&mut double, &[0x23, 0x31, 0x4F], 2.0);
    let mp3 = [&[0x55, 0, 2, 0][..], &48_000u32.to_le_bytes(), &[0; 10]].concat();
    let acm = [sound.clone(), element(id::CODEC_PRIVATE, &mp3)].concat();
    let mut bitmap = [40u32, 64, 48, 0x18_0001].map(u32::to_le_bytes).concat();
    bitmap.extend(b"MJPG");
    bitmap.extend([0; 20]);
    let vfw = [wide(&[]), element(id::CODEC_PRIVATE, &bitmap)].concat();
    vec![
        ("cues_partial.mks", matroska(17, "S_TEXT/UTF8", &[], 1)),
        ("display_width.mkv", matroska(1, "V_VP8", &wide(&number(id::DISPLAY_WIDTH, 128)), 3)),
        ("empty_language.mkv", matroska(17, "S_TEXT/UTF8", &element(id::LANGUAGE, b""), 3)),
        ("track_scale.mkv", matroska(17, "S_TEXT/UTF8", &double, 3)),
        ("ac3_bsid9.mkv", matroska(2, "A_AC3/BSID9", &sound, 3)),
        ("aac_lc.mkv", matroska(2, "A_AAC/MPEG4/LC", &sound, 3)),
        ("ssa.mks", matroska(17, "S_SSA", &[], 3)),
        ("acm_mp3.mkv", matroska(2, "A_MS/ACM", &acm, 3)),
        ("vfw_mjpeg.mkv", matroska(1, "V_MS/VFW/FOURCC", &vfw, 3)),
    ]
}

#[test]
fn files_ffmpeg_does_not_write_read_as_it_reads_them() {
    if skips("ffprobe") {
        return;
    }
    let dir = scratch("built");
    let write = |(name, file): (&str, Vec<u8>)| {
        let path = dir.join(name);
        std::fs::write(&path, file).unwrap();
        path
    };
    hold(&mp4s().into_iter().chain(mkvs()).map(write).collect::<Vec<_>>());
}
