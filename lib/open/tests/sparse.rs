#![allow(clippy::unwrap_used, clippy::panic, clippy::disallowed_methods)]

mod common;

use common::*;
use pf_open::{Caps, Opened, TrackDesc, Want};
use profluens_core::fetch::Need;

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
    "plugins/formats/mp4/tests/fixtures/tiny_av.mp4",
    "plugins/formats/mp4/tests/fixtures/moov_last.mp4",
    "lib/open/tests/fixtures/av1.mp4",
    "lib/open/tests/fixtures/opus_5_1.mp4",
    "lib/open/tests/fixtures/par_pasp.mp4",
    "lib/open/tests/fixtures/tone.m4a",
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
    let file = fixture("plugins/formats/mp4/tests/fixtures/moov_last.mp4");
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
