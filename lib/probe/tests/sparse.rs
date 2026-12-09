#![allow(clippy::unwrap_used, clippy::panic, clippy::disallowed_methods)]

mod common;

use common::*;
use profluens_core::fetch::Need;
use profluens_probe::{Caps, Opened, TrackDesc, Want};

fn sparse(window: usize) -> Caps {
    Caps { window, sparse_moov: true, ..Caps::default() }
}

fn whole(window: usize) -> Caps {
    Caps { window, ..Caps::default() }
}

/// The tracks without what a sparse head leaves unknown.
fn described(opened: &Opened) -> (Vec<TrackDesc>, &[u8], u64) {
    let tracks =
        opened.tracks.iter().map(|track| TrackDesc { bitrate: 0, frame_ns: 0, ..*track }).collect();
    (tracks, &opened.arena, opened.duration_ns)
}

fn bytes_of(log: &[Need]) -> usize {
    log.iter().map(|need| need.len).sum()
}

const FIXTURES: [&str; 6] = [
    "plugins/containers/tests/fixtures/mp4/tiny_av.mp4",
    "plugins/containers/tests/fixtures/mp4/moov_last.mp4",
    "lib/probe/tests/fixtures/av1.mp4",
    "lib/probe/tests/fixtures/opus_5_1.mp4",
    "lib/probe/tests/fixtures/par_pasp.mp4",
    "lib/probe/tests/fixtures/tone.m4a",
];

/// Small files hold their tables in a read or two, the sparse open then tells all the whole
/// one does, whatever the window.
#[test]
fn a_sparse_open_of_a_small_file_is_the_whole_one() {
    for path in FIXTURES {
        let file = fixture(path);
        let want = open_with(&file, Want::TRACKS, whole(256 << 10)).0.unwrap();
        for window in [64, 700, 4096, 16 << 10, 256 << 10] {
            let (got, log) = open_with(&file, Want::TRACKS, sparse(window));
            let got = got.unwrap_or_else(|error| panic!("{path} window {window}: {error}"));
            assert_eq!(described(&got), described(&want), "{path} window {window}");
            assert_eq!(got.kind, want.kind);
            assert!(log.len() <= 8, "{path} window {window}: {log:?}");
        }
    }
}

/// The cap is for a tracks-only open, an open that wants the index or the tags reads the head
/// whole and gives the file's own bytes.
#[test]
fn an_open_for_more_than_tracks_is_not_sparse() {
    let file = fixture("plugins/containers/tests/fixtures/mp4/moov_last.mp4");
    for want in
        [Want::ALL, Want { index: true, ..Want::TRACKS }, Want { meta: true, ..Want::TRACKS }]
    {
        let (plain, plain_log) = open_with(&file, want, whole(4096));
        let (capped, capped_log) = open_with(&file, want, sparse(4096));
        assert_eq!(capped_log, plain_log, "{want:?}");
        assert_eq!(capped.unwrap().head, plain.unwrap().head, "{want:?}");
    }
}

/// Ten minutes of two tracks, the tables a few hundred KiB. The sparse open reads a small part
/// of what the whole one reads and describes the same tracks.
#[test]
fn a_long_movie_is_described_without_its_tables() {
    let source = [
        "-f",
        "lavfi",
        "-i",
        "testsrc2=s=64x64:r=50",
        "-f",
        "lavfi",
        "-i",
        "sine=r=48000",
        "-t",
        "600",
        "-c:v",
        "mpeg4",
        "-q:v",
        "31",
        "-c:a",
        "aac",
        "-b:a",
        "32k",
    ];
    let layouts: [(&str, &[&str]); 2] =
        [("sparse_long_end.mp4", &[]), ("sparse_long_front.mp4", &["-movflags", "+faststart"])];
    for (name, flags) in layouts {
        let Some(file) = ffmpeg(name, &[&source[..], flags].concat()) else { return };
        let (want, whole_log) = open_with(&file, Want::TRACKS, whole(16 << 10));
        let (got, sparse_log) = open_with(&file, Want::TRACKS, sparse(16 << 10));
        let (want, got) = (want.unwrap(), got.unwrap());
        assert_eq!(want.tracks.len(), 2, "{name}");
        assert_eq!(described(&got), described(&want), "{name}");
        assert!(want.duration_ns > 590 * 1000 * MS, "{name}");
        // constant frame rates, the first stts runs tell them
        for (sparse, whole) in got.tracks.iter().zip(&want.tracks) {
            assert_eq!(sparse.frame_ns, whole.frame_ns, "{name}");
        }
        let (read, all) = (bytes_of(&sparse_log), bytes_of(&whole_log));
        assert!(all > 300 << 10, "{name}: the whole head is {all} bytes");
        assert!(read < all / 4 && read <= 80 << 10, "{name}: {read} of {all} bytes");
        assert!(sparse_log.len() <= 5, "{name}: {sparse_log:?}");
        assert!(got.head.len() < 32 << 10, "{name}: a head of {} bytes", got.head.len());
    }
}

/// A fragmented movie states its length in boxes the walk does not take, the whole head is read
/// and the open is the plain one's.
#[test]
fn a_fragmented_movie_falls_back_to_its_whole_head() {
    let args = [
        "-f",
        "lavfi",
        "-i",
        "testsrc2=s=64x64:r=25",
        "-t",
        "20",
        "-c:v",
        "mpeg4",
        "-movflags",
        "frag_keyframe+empty_moov",
    ];
    let Some(file) = ffmpeg("sparse_fragmented.mp4", &args) else { return };
    let want = open_with(&file, Want::TRACKS, whole(16 << 10)).0.unwrap();
    let got = open_with(&file, Want::TRACKS, sparse(16 << 10)).0.unwrap();
    assert_eq!(got.tracks, want.tracks);
    assert_eq!((got.duration_ns, &got.head), (want.duration_ns, &want.head));
    assert!(want.duration_ns > 19 * 1000 * MS);
}

fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = ((8 + body.len()) as u32).to_be_bytes().to_vec();
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    out
}

fn full(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    boxed(kind, &[&[0u8; 4][..], body].concat())
}

fn be32(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|value| value.to_be_bytes()).collect()
}

/// A QuickTime `twos` 8-bit mono sound entry at 8 kHz, a family without priming.
fn twos() -> Vec<u8> {
    let mut body = vec![0u8; 16];
    body.extend(1u16.to_be_bytes());
    body.extend(8u16.to_be_bytes());
    body.extend([0u8; 4]);
    body.extend((8000u32 << 16).to_be_bytes());
    boxed(b"twos", &body)
}

/// An AAC sound entry, a family with priming.
fn mp4a() -> Vec<u8> {
    let mut body = vec![0u8; 28];
    body[7] = 1;
    body[16..18].copy_from_slice(&[0, 2]);
    body[24..26].copy_from_slice(&48_000u16.to_be_bytes());
    let mut esds = vec![0x03, 22, 0, 1, 0, 0x04, 17, 0x40];
    esds.extend([0u8; 12]);
    esds.extend([0x05, 2, 0x11, 0x90]);
    body.extend(full(b"esds", &esds));
    boxed(b"mp4a", &body)
}

/// A sound track at 8 kHz, its `stbl` children in file order and its `elst` rows.
struct Sound {
    stbl: Vec<Vec<u8>>,
    frames: u32,
    edits: Vec<(u32, i32)>,
}

impl Sound {
    fn of(entry: &[u8], stsz: &[u32], stts: &[u32], stsc: &[u32], chunks: &[u32]) -> Sound {
        let stco = be32(&[&[chunks.len() as u32][..], chunks].concat());
        let stbl = vec![
            full(b"stsd", &[&be32(&[1])[..], entry].concat()),
            full(b"stts", &be32(stts)),
            full(b"stsz", &be32(stsz)),
            full(b"stsc", &be32(stsc)),
            full(b"stco", &stco),
        ];
        Sound { stbl, frames: 0, edits: Vec::new() }
    }

    /// The file, an `mdat` ahead of the `moov` holding the samples, with `pad` octets of a
    /// `free` box among the `stbl` children ahead of the one numbered `at`.
    fn file(&self, pad: Option<(usize, usize)>) -> Vec<u8> {
        let mut stbl = self.stbl.clone();
        if let Some((at, len)) = pad {
            stbl.insert(at, boxed(b"free", &vec![0; len]));
        }
        let mut mdhd = vec![0u8; 8];
        mdhd.extend(be32(&[8000, self.frames, 0]));
        let mut hdlr = vec![0u8; 4];
        hdlr.extend_from_slice(b"soun");
        hdlr.extend([0u8; 13]);
        let mut tkhd = vec![0u8; 8];
        tkhd.extend(be32(&[1, 0, self.frames / 8]));
        tkhd.extend([0u8; 60]);
        let minf = boxed(b"minf", &boxed(b"stbl", &stbl.concat()));
        let mdia = [full(b"mdhd", &mdhd), full(b"hdlr", &hdlr), minf].concat();
        let mut elst = be32(&[self.edits.len() as u32]);
        for &(segment, media) in &self.edits {
            elst.extend(be32(&[segment, media as u32, 0x0001_0000]));
        }
        let edts = match self.edits.is_empty() {
            true => Vec::new(),
            false => boxed(b"edts", &full(b"elst", &elst)),
        };
        let trak = boxed(b"trak", &[full(b"tkhd", &tkhd), edts, boxed(b"mdia", &mdia)].concat());
        let mut mvhd = vec![0u8; 8];
        mvhd.extend(be32(&[1000, 0]));
        mvhd.extend([0u8; 80]);
        let moov = boxed(b"moov", &[full(b"mvhd", &mvhd), trak].concat());
        [boxed(b"ftyp", b"isom\0\0\0\0isom"), boxed(b"mdat", &vec![0; 100_000]), moov].concat()
    }

    fn edited(mut self, frames: u32, edits: &[(u32, i32)]) -> Sound {
        (self.frames, self.edits) = (frames, edits.to_vec());
        self
    }
}

/// 8 kHz PCM at octet 4096 in groups of 1024 frames.
fn grouped(frames: u32, edits: &[(u32, i32)]) -> Sound {
    Sound::of(&twos(), &[1, frames], &[1, frames, 1], &[1, 1, frames, 1], &[4096])
        .edited(frames, edits)
}

/// 8 kHz PCM at octet 4096 in samples of 1024 frames, as the tables state them.
fn per_sample(frames: u32, edits: &[(u32, i32)]) -> Sound {
    let count = frames / 1024;
    Sound::of(&twos(), &[1024, count], &[1, count, 1024], &[1, 1, count, 1], &[4096])
        .edited(frames, edits)
}

/// Eight samples of 1024 octets at 0 1024 2048 2560 3072 4096 5120 6144, from three `stts` runs.
fn runs(entry: &[u8], ctts: Option<&[u32]>, edits: &[(u32, i32)]) -> Sound {
    let stts = [3, 2, 1024, 2, 512, 4, 1024];
    let mut sound = Sound::of(entry, &[1024, 8], &stts, &[1, 1, 8, 1], &[4096]);
    if let Some(ctts) = ctts {
        sound.stbl.push(full(b"ctts", &be32(ctts)));
    }
    sound.edited(7168, edits)
}

/// 4000 frames of PCM in chunks of 1000, a group each.
fn chunked(edits: &[(u32, i32)]) -> Sound {
    let chunks = [4096, 6000, 8000, 10_000];
    Sound::of(&twos(), &[1, 4000], &[1, 4000, 1], &[1, 1, 1000, 1], &chunks).edited(4000, edits)
}

/// 8192 samples of 1024 frames in 2 octets each, a size table larger than a read of the walk.
fn sized(edits: &[(u32, i32)]) -> Sound {
    let sizes = [&[0, 8192][..], &[2; 8192]].concat();
    Sound::of(&twos(), &sizes, &[1, 8192, 1024], &[1, 1, 8192, 1], &[4096])
        .edited(8192 * 1024, edits)
}

/// A track described from a sparse head declares the delay its folded tables declare where the
/// head holds the tables it is read off, else none. Never the edit's whole media time in place
/// of the cut of the sample it splits.
#[test]
fn a_sparse_head_declares_the_folded_delay_or_none() {
    let (pcm, aac) = (twos(), mp4a());
    // the leading stbl children that decide the delay, the stsd alone where no table does
    let (entry, timed, mapped, never) = (1, 3, 5, usize::MAX);
    let cases = [
        ("no edit list", grouped(4096, &[]), entry),
        ("an edit at media 0", per_sample(4096, &[(200, 0)]), timed),
        ("primed", runs(&aac, None, &[(100, 2700)]), entry),
        ("grouped", grouped(80_000, &[(5_000, 40_000)]), mapped),
        ("one sample an entry", per_sample(4096, &[(200, 2500)]), timed),
        ("behind an empty edit", grouped(80_000, &[(1_000, -1), (5_000, 4_000)]), mapped),
        ("on a group start", grouped(4096, &[(256, 2048)]), mapped),
        ("on a sample start", runs(&pcm, None, &[(100, 2560)]), timed),
        ("at the end of the media", runs(&pcm, None, &[(100, 7168)]), timed),
        ("past the end of the media", runs(&pcm, None, &[(100, 9000)]), timed),
        ("grouped past the end", grouped(4096, &[(100, 5000)]), mapped),
        ("chunk groups", chunked(&[(200, 2500)]), mapped),
        ("several stts runs", runs(&pcm, None, &[(100, 2700)]), timed),
        ("a ctts of zeros", runs(&pcm, Some(&[1, 8, 0]), &[(100, 2700)]), timed),
        ("a size table", sized(&[(200, 2500)]), never),
    ];
    let mut unknown = 0;
    for (shape, sound, needs) in &cases {
        let folded = open_with(&sound.file(None), Want::ALL, whole(256 << 10)).0.unwrap();
        let folded = folded.tracks[0].delay_ns;
        let pads = (1..=sound.stbl.len()).map(|at| Some((at, 40 << 10)));
        for pad in [None].into_iter().chain(pads) {
            let file = sound.file(pad);
            for window in [4096, file.len()] {
                let opened = open_with(&file, Want::TRACKS, sparse(window)).0.unwrap();
                let got = opened.tracks[0].delay_ns;
                let before = pad.map_or(sound.stbl.len(), |(at, _)| at);
                if window < file.len() {
                    assert!(opened.head.len() < 8 << 10, "{shape} {pad:?} not sparse");
                }
                match window == file.len() || before >= *needs {
                    true => assert_eq!(got, folded, "{shape} {pad:?} window {window}"),
                    false => assert!(
                        got == folded || got == 0,
                        "{shape} {pad:?} window {window}: {got} ns, folded {folded} ns"
                    ),
                }
                unknown += usize::from(got != folded);
            }
        }
    }
    assert!(unknown > 0);
}
