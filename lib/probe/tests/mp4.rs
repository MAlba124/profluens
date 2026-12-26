#![allow(clippy::unwrap_used, clippy::panic, clippy::disallowed_methods)]

mod common;

use common::*;
use profluens_audio::layout::{BL, BR, FC, FL, FR, LFE};
use profluens_probe::TrackKind;

const SINE: [&str; 4] = ["-f", "lavfi", "-i", "sine=d=1:r=48000"];

/// The sample entry's channelcount set to `n`, as muxers that state two for any layout write it.
fn said_channels(mut b: Vec<u8>, entry: &[u8; 4], n: u16) -> Vec<u8> {
    let at = find_nth(&b, entry, 0) + 4 + 16;
    b[at..at + 2].copy_from_slice(&n.to_be_bytes());
    b
}

fn audio(b: &[u8]) -> (u16, u32, u64) {
    let o = open(b);
    let t = o.tracks.iter().find(|t| t.kind == TrackKind::Audio).unwrap();
    (t.channels, t.rate, t.layout)
}

/// AAC states its channels in the AudioSpecificConfig and E-AC-3 in its `dec3`, a sample entry
/// that says two for 5.1 is not taken.
#[test]
fn five_one_audio_states_its_channels_from_the_codec_record() {
    let six = FL | FR | FC | LFE | BL | BR;
    let Some(aac) = ffmpeg("aac_51.mp4", &[&SINE[..], &["-ac", "6", "-c:a", "aac"]].concat())
    else {
        return;
    };
    assert_eq!(audio(&aac), (6, 48_000, six));
    assert_eq!(audio(&said_channels(aac, b"mp4a", 2)), (6, 48_000, six));
    let Some(eac3) = ffmpeg("eac3_51.mp4", &[&SINE[..], &["-ac", "6", "-c:a", "eac3"]].concat())
    else {
        return;
    };
    assert_eq!(audio(&eac3).0, 6);
    assert_eq!(audio(&said_channels(eac3, b"ec-3", 2)).0, 6);
    let Some(ac3) = ffmpeg("ac3_51.mp4", &[&SINE[..], &["-ac", "6", "-c:a", "ac3"]].concat())
    else {
        return;
    };
    assert_eq!(audio(&said_channels(ac3, b"ac-3", 2)).0, 6);
}

/// ffmpeg's fragmented form the sweep found, 6 s at 25 fps in 1 s fragments, the video 80 ms
/// late as an empty edit in a `moov` whose durations are 0, the edit to the media's end.
fn late_fragments(name: &str, flags: &str) -> Option<Vec<u8>> {
    let movflags = format!("frag_keyframe+empty_moov+default_base_moof+delay_moov{flags}");
    ffmpeg(
        name,
        &[
            "-itsoffset",
            "0.08",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=d=6:s=160x96:r=25",
            "-f",
            "lavfi",
            "-i",
            "sine=d=6:r=48000",
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-c:v",
            "libx264",
            "-g",
            "25",
            "-c:a",
            "aac",
            "-use_editlist",
            "1",
            "-movflags",
            &movflags,
        ],
    )
}

/// A fragmented movie lasts to the end of its last fragment behind its empty edit, whether a
/// `sidx` leads each fragment, one indexes them all or none does, with or without an `mfra`
/// where a `sidx` leads each, its frame rate is its rows'.
#[test]
fn a_fragmented_movie_without_mehd_lasts_its_fragments() {
    const SECOND: u64 = 1_000 * MS;
    let forms = [
        ("dash.mp4", "+dash"),
        ("global.mp4", "+global_sidx"),
        ("plain.mp4", ""),
        ("bare.mp4", "+dash+skip_trailer"),
    ];
    for (name, flags) in forms {
        let Some(b) = late_fragments(name, flags) else { return };
        let o = open(&b);
        assert_eq!(o.duration_ns, 6 * SECOND + 80 * MS, "{name}");
        let video = o.tracks.iter().find(|t| t.kind == TrackKind::Video).unwrap();
        assert_eq!(video.frame_ns, 40 * MS, "{name}");
        assert_eq!(video.duration_ns, 6 * SECOND + 80 * MS, "{name}");
        let audio = o.tracks.iter().find(|t| t.kind == TrackKind::Audio).unwrap();
        assert!(audio.duration_ns.abs_diff(6 * SECOND) < 40 * MS, "{name} within two frames");
        let profluens_probe::parts::Index::Mp4(tables) = o.index().parts() else {
            panic!("{name} {:?}", o.index())
        };
        let index = tables.seek_index(&|_| false);
        let last = index.entries.last().map(|e| e.time_ns);
        assert_eq!((index.entries.len(), last), (6, Some(5 * SECOND + 80 * MS)), "{name}");
        let (tracks, _) =
            open_with(&b, profluens_probe::Want::TRACKS, profluens_probe::Caps::default());
        assert_eq!(tracks.unwrap().duration_ns, o.duration_ns, "{name} described alone");
    }
}

/// Without an edit list the pictures are stamped by their composition offsets, 80 ms late with
/// B-frames, and the video and the movie last to the end of the last.
#[test]
fn a_movie_without_an_edit_list_lasts_to_the_end_of_its_last_picture() {
    let source = ["-f", "lavfi", "-i", "testsrc2=d=5:s=160x96:r=25", "-c:v", "libx264"];
    let form = ["-bf", "2", "-use_editlist", "0"];
    let Some(bytes) = ffmpeg("unedited.mp4", &[&source[..], &form].concat()) else { return };
    for want in [profluens_probe::Want::ALL, profluens_probe::Want::TRACKS] {
        let (opened, _) = open_with(&bytes, want, profluens_probe::Caps::default());
        let opened = opened.unwrap();
        assert_eq!((opened.tracks[0].duration_ns, opened.duration_ns), (5_080 * MS, 5_080 * MS));
    }
}

/// A fragmented movie's index is complete where a `sidx` or an `mfra` lists its fragments,
/// with neither it holds the first and states the stretch past it unread.
#[test]
fn a_fragmented_movie_index_is_complete_only_with_its_fragments_listed() {
    const SECOND: u64 = 1_000 * MS;
    let forms = [
        ("listed_dash.mp4", "+dash", true),
        ("listed_global.mp4", "+global_sidx", true),
        ("listed_mfra.mp4", "", true),
        ("listed_sidx_chain.mp4", "+dash+skip_trailer", true),
        ("listed_none.mp4", "+skip_trailer", false),
    ];
    for (name, flags, listed) in forms {
        let Some(bytes) = late_fragments(name, flags) else { return };
        let opened = open(&bytes);
        let profluens_probe::parts::Index::Mp4(tables) = opened.index().parts() else {
            panic!("{name} {:?}", opened.index())
        };
        let index = tables.seek_index(&|_| false);
        let times: Vec<u64> = index.entries.iter().map(|entry| entry.time_ns).collect();
        let every: Vec<u64> = (0..6).map(|second| second * SECOND + 80 * MS).collect();
        match listed {
            true => assert_eq!((index.complete, times), (true, every), "{name}"),
            false => assert_eq!((index.complete, times), (false, vec![0]), "{name}"),
        }
    }
}

#[test]
fn only_audio_no_track_describes_is_unnamed() {
    let mut named = open(&fixture("plugins/containers/tests/fixtures/mp4/tiny_av.mp4"));
    assert!(!named.only_audio_is_unnamed(), "its AAC track is described");
    named.tracks.retain(|track| track.kind != TrackKind::Audio);
    assert!(named.only_audio_is_unnamed(), "no track is left for its sound");
}
