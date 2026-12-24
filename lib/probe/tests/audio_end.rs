//! Where a track's real audio ends, on the clock of its unit stamps less its delay.

#![allow(clippy::unwrap_used, clippy::panic, clippy::disallowed_methods)]

mod common;

use common::*;
use profluens_containers::mp4::writer::{self, Edit, Entry, Sample, Table, TrackMoov};
use profluens_probe::{TrackDesc, TrackKind};

fn audio(bytes: &[u8]) -> TrackDesc {
    let opened = open(bytes);
    *opened.tracks.iter().find(|t| t.kind == TrackKind::Audio).unwrap()
}

fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = ((8 + body.len()) as u32).to_be_bytes().to_vec();
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    out
}

/// A `udta` holding an iTunes `----` item `name` of UTF-8 `text` (QTFF Metadata).
fn freeform_udta(name: &str, text: &str) -> Vec<u8> {
    let mean = boxed(b"mean", &[&[0u8; 4][..], b"com.apple.iTunes"].concat());
    let name = boxed(b"name", &[&[0u8; 4][..], name.as_bytes()].concat());
    let data = boxed(b"data", &[&1u32.to_be_bytes()[..], &[0u8; 4], text.as_bytes()].concat());
    let ilst = boxed(b"ilst", &boxed(b"----", &[mean, name, data].concat()));
    let hdlr = boxed(b"hdlr", &[&[0u8; 8][..], b"mdir", b"appl", &[0u8; 9]].concat());
    boxed(b"udta", &boxed(b"meta", &[&[0u8; 4][..], &hdlr, &ilst].concat()))
}

/// An AAC track at 48 kHz of `frames` frames of 1024, `edit` its edit, `udta` put at the end of
/// its `moov`.
fn aac_movie(frames: u32, edit: Edit, udta: &[u8]) -> Vec<u8> {
    aac_at(frames, edit, udta, 48_000, 1024)
}

fn aac_at(frames: u32, edit: Edit, udta: &[u8], scale: u32, delta: i64) -> Vec<u8> {
    let mut head = writer::audio_head(1, Entry::Aac(vec![0x11, 0x90]), 48_000, 2);
    head.timescale = scale;
    let build = |offset: u64| {
        let mut table = Table::new(1).unwrap();
        let dts: Vec<i64> = (0..frames).map(|n| i64::from(n) * delta).collect();
        for (n, &pts) in dts.iter().enumerate() {
            let sample = Sample { size: 8, pts, hint: delta as u32, sync: true };
            table.push(1, sample, (n == 0).then_some(offset)).unwrap();
        }
        let media_duration = u64::from(frames) * delta as u64;
        let track = TrackMoov { head: &head, edit, table: Some(&table), dts: &dts, media_duration };
        let (mut out, mut moov) = (Vec::new(), Vec::new());
        writer::ftyp(&mut out, false);
        writer::moov(&mut moov, &[track], false);
        moov.extend_from_slice(udta);
        let len = moov.len() as u32;
        moov[..4].copy_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&moov);
        out
    };
    let head_len = build(0).len() as u64;
    let mut file = build(head_len + 8);
    file.extend_from_slice(&(8 + frames * 8).to_be_bytes());
    file.extend_from_slice(b"mdat");
    file.resize(file.len() + frames as usize * 8, 0x21);
    file
}

const NO_EDIT: Edit = Edit { empty: 0, media_time: 0, duration: 0 };

/// tiny_av.mp4, ffmpeg's AAC of 1 s at 48 kHz behind the priming edit of 1024, its edit 1000 of
/// 1000 movie ticks.
#[test]
fn an_mp4_audio_track_ends_where_its_edit_does() {
    let opened = open(&fixture("plugins/containers/tests/fixtures/mp4/tiny_av.mp4"));
    let ends: Vec<_> = opened.tracks.iter().map(|t| (t.kind, t.audio_end_ns)).collect();
    assert_eq!(ends, [(TrackKind::Video, 0), (TrackKind::Audio, 1_000_000_000)]);
}

/// 12 frames behind the priming of 2112, the edit 200 ms of them, so the real audio runs 0 to
/// 200 ms once the delay is off.
#[test]
fn a_priming_edit_states_the_delay_and_its_end_the_audio_end() {
    let edit = Edit { empty: 0, media_time: 2112, duration: 200 };
    let track = audio(&aac_movie(12, edit, &[]));
    assert_eq!((track.delay_ns, track.audio_end_ns), (44_000_000, 200 * MS));
}

/// opus_5_1.mp4, Opus behind the pre-skip of 312 ticks, the edit 400 ms.
#[test]
fn an_opus_edit_states_its_end_too() {
    let track = audio(&own("opus_5_1.mp4"));
    assert_eq!((track.delay_ns, track.audio_end_ns), (6_500_000, 400 * MS));
}

/// No edit, iTunSMPB stating 2112 priming, 576 padding and 9600 samples, 12 frames of 1024. The
/// stamps keep the priming, the audio ends 2112 + 9600 samples in.
#[test]
fn an_aac_track_without_an_edit_ends_where_its_itunsmpb_says() {
    let smpb = " 00000000 00000840 00000240 0000000000002580 00000000 00000000 00000000";
    let track = audio(&aac_movie(12, NO_EDIT, &freeform_udta("iTunSMPB", smpb)));
    assert_eq!((track.delay_ns, track.audio_end_ns), (0, 244 * MS));
    let mut item = freeform_udta("iTunSMPB", smpb);
    let doubled = audio(&aac_at(12, NO_EDIT, &item, 96_000, 2048));
    assert_eq!(doubled.audio_end_ns, 244 * MS);
    let at = item.windows(5).position(|w| w == b"apple").unwrap();
    item[at..at + 5].copy_from_slice(b"other");
    assert_eq!(audio(&aac_movie(12, NO_EDIT, &item)).audio_end_ns, 0);
    let other = audio(&aac_movie(12, NO_EDIT, &freeform_udta("iTunNORM", smpb)));
    assert_eq!(other.audio_end_ns, 0, "another item states nothing");
    let edit = Edit { empty: 0, media_time: 2112, duration: 200 };
    let edited = audio(&aac_movie(12, edit, &freeform_udta("iTunSMPB", smpb)));
    assert_eq!(edited.audio_end_ns, 200 * MS, "the edit wins");
    let joined = audio(&aac_movie(120, NO_EDIT, &freeform_udta("iTunSMPB", smpb)));
    assert_eq!(joined.audio_end_ns, 0, "the item counts a tenth of the track");
}

/// mono_128.mp3, LAME's Info frame stating 15 frames of 1152, a delay of 576 and a padding of
/// 1269 at 44.1 kHz. The decoder's 529 samples ride ahead of the real audio, which is
/// 17280 - 576 - 1269 samples long.
#[test]
fn an_mp3_ends_where_its_lame_tag_says() {
    let track = audio(&fixture("plugins/containers/tests/fixtures/mp3/mono_128.mp3"));
    let end = (17_280 - 576 - 1269 + 529) * 1_000_000_000 / 44_100;
    assert_eq!((track.delay_ns, track.audio_end_ns), (576 * 1_000_000_000 / 44_100, end));
    // the demuxer has a decoder cut its 529 samples with the delay
    let opened = open(&fixture("plugins/containers/tests/fixtures/mp3/mono_128.mp3"));
    let real = (17_280 - 576 - 1269) * 1_000_000_000 / 44_100;
    assert!(opened.sound_end_ns(&track).abs_diff(real) <= 1);
}

/// The LAME tag of the first file counts the frames and bytes of that one alone.
#[test]
fn two_mp3_files_in_one_state_no_end() {
    let file = fixture("plugins/containers/tests/fixtures/mp3/mono_128.mp3");
    let opened = open(&file.repeat(2));
    let track = opened.tracks[0];
    assert_eq!((track.audio_end_ns, opened.sound_end_ns(&track)), (0, 0));
}

/// 10 packets of 960 after a pre-skip of 312, the last page's granule 500 short of them.
#[test]
fn an_ogg_opus_track_ends_at_its_last_granule() {
    let mut writer = profluens_containers::ogg::OggWriter::new(7);
    let mut file = Vec::new();
    for head in [&opus_head(2, 312)[..], &opus_tags(&[])] {
        writer.write_packet(&mut file, head, 0).unwrap();
        writer.flush(&mut file);
    }
    for i in 0..10u64 {
        let granule = if i == 9 { 9600 - 500 } else { 960 * (i + 1) };
        writer.write_packet(&mut file, &opus_packet(7, i as usize, 60), granule).unwrap();
    }
    writer.finish(&mut file);
    let track = audio(&file);
    assert_eq!(track.audio_end_ns, (9600 - 500 - 312) * 1_000_000_000 / 48_000);
}

#[test]
fn a_track_that_states_no_end_has_none() {
    let mp3 = fixture("plugins/containers/tests/fixtures/mp3/mono_128.mp3");
    // the Info frame, 128 kbps at 44.1 kHz, the padding bit its third byte's second lowest
    let info = 417 + usize::from(mp3[2] >> 1 & 1);
    let cases = [
        ("an AAC track without an edit", aac_movie(12, NO_EDIT, &[])),
        ("an MP3 without its Info frame", mp3[info..].to_vec()),
        ("Matroska", fixture("plugins/containers/tests/fixtures/bare/aac.mka")),
        ("a FLAC file", fixture("plugins/containers/tests/fixtures/bare/tone.flac")),
    ];
    for (form, bytes) in cases {
        assert_eq!(audio(&bytes).audio_end_ns, 0, "{form}");
    }
}

#[test]
fn a_chained_opus_track_does_not_end_at_the_first_link() {
    let file = [opus_file(1, 20, 0, 0), opus_file(2, 20, 0, 0)].concat();
    assert_eq!(audio(&file).audio_end_ns, 0);
}
