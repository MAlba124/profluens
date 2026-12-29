#![allow(clippy::unwrap_used, clippy::panic, clippy::disallowed_methods)]

mod common;

use common::*;
use profluens_probe::{Caps, TrackKind, Want};

/// The video track's frame duration, ns.
fn frame_ns(bytes: &[u8]) -> u64 {
    let o = open(bytes);
    o.tracks.iter().find(|t| t.kind == TrackKind::Video).unwrap().frame_ns
}

/// An MP4 frame lasts the `stts` delta most samples take, over the media timescale.
/// `rate_120.mp4` is ffmpeg's testsrc 64x48 at 120 fps, 30 frames of libx264.
#[test]
fn an_mp4_frame_lasts_the_delta_most_samples_take() {
    assert_eq!(frame_ns(&own("rate_120.mp4")), 8_333_333);
    let b = fixture("plugins/containers/tests/fixtures/mp4/tiny_av.mp4");
    assert_eq!(frame_ns(&b), 66_666_666, "15 fps");
}

/// An FLV frame lasts what `onMetaData`'s framerate says, else the mean step of the frame tags
/// in the head, their stamps whole ms.
#[test]
fn an_flv_frame_lasts_its_stated_rate_else_its_tags_step() {
    let mut b = fixture("plugins/containers/tests/fixtures/flv/h264_aac.flv");
    assert_eq!(frame_ns(&b), 66_666_667, "framerate 15");
    patch_last(&mut b, b"framerate", b"framerXte");
    let f = frame_ns(&b);
    assert!(f.abs_diff(66_666_667) < MS, "{f}");
}

/// A Matroska sound track that states a rate of 0 has the one its first block tells, laced,
/// header stripped or as it is. 8 kHz was made up for it, the element's default.
#[test]
fn a_matroska_sound_of_no_stated_rate_has_that_of_its_frames() {
    let ac3 =
        |fscod: u8| [&[0x0B, 0x77, 0, 0, fscod << 6 | 20, 0x40, 0x40, 0][..], &[0; 792]].concat();
    let mp3 = [&[0xFF, 0xFB, 0x90, 0x00][..], &[0; 413]].concat();
    let sound = el(&[0xE1], &[el(&[0xB5], &[0; 4]), uel(&[0x9F], 2)].concat());
    // compression of ContentCompAlgo 3 on the frames, the two octets AC-3 starts with taken off
    let strip = [uel(&[0x42, 0x54], 3), el(&[0x42, 0x55], &[0x0B, 0x77])].concat();
    let strip = el(&[0x6D, 0x80], &el(&[0x62, 0x40], &el(&[0x50, 0x34], &strip)));
    let stripped = [&sound[..], &strip].concat();
    // two frames of one size, fixed-size lacing
    let laced = |frame: &[u8]| el(&[0xA3], &[&[0x81, 0, 0, 0x84, 1][..], frame, frame].concat());
    type Case<'a> = (&'a [u8], &'a [u8], Vec<u8>, u32);
    let cases: [Case<'_>; 6] = [
        (b"A_AC3", &sound, simple_block(1, &ac3(0)), 48_000),
        (b"A_AC3", &sound, laced(&ac3(1)), 44_100),
        (b"A_AC3", &stripped, simple_block(1, &ac3(2)[2..]), 32_000),
        (b"A_MPEG/L3", &sound, simple_block(1, &mp3), 44_100),
        (b"A_AC3", &sound, simple_block(1, &[0; 64]), 0),
        (b"A_PCM/INT/LIT", &sound, simple_block(1, &[0; 64]), 8_000),
    ];
    for (codec, extra, block, rate) in cases {
        let track = MkvTrack { codec, private: &[], mapping: None, extra };
        for want in [Want::TRACKS, Want::PLAYBACK, Want::ALL] {
            let opened =
                open_with(&mkv(&track, std::slice::from_ref(&block)).0, want, Caps::default()).0;
            assert_eq!(opened.unwrap().tracks[0].rate, rate, "{}", String::from_utf8_lossy(codec));
        }
    }
}
