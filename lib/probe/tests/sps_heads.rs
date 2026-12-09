#![allow(clippy::unwrap_used, clippy::panic, clippy::disallowed_methods)]

mod common;

use common::*;
use profluens_codec_parsers::bits::{BitWriter, push_ebsp};
use profluens_probe::TrackKind;

/// Main profile 1280x720, frames only, no crop, no VUI.
fn avc_main_720p() -> Vec<u8> {
    let mut writer = BitWriter::new();
    writer.u(77, 8);
    writer.u(0x40, 8);
    writer.u(31, 8);
    writer.ue(0);
    writer.ue(0);
    writer.ue(0);
    writer.ue(2);
    writer.ue(3);
    writer.flag(false);
    writer.ue(79);
    writer.ue(44);
    writer.flag(true);
    writer.flag(true);
    writer.flag(false);
    writer.flag(false);
    writer.rbsp_trailing_bits();
    let mut nal = vec![0x67];
    push_ebsp(writer.as_bytes(), &mut nal);
    nal
}

fn idr(len: usize) -> Vec<u8> {
    let mut nal = vec![0x65];
    nal.extend((1..len).map(|index| (index % 251) as u8 | 1));
    nal
}

#[test]
fn a_head_whose_first_sps_is_cut_states_the_next_whole_one() {
    assert!(profluens_codec_parsers::h264parse::parse_sps(&SPS).is_none(), "the first SPS is cut");
    let (mut out, mut table_cc, mut video_cc) = (Vec::new(), [0u8; 2], 0u8);
    tables(0x1000, &[(0x1B, 0x100)], &mut out, &mut table_cc);
    for frame in 0..3u64 {
        let nals = match frame {
            0 => vec![SPS.to_vec(), avc_main_720p(), PPS.to_vec(), idr(200)],
            _ => vec![vec![0x41, 0x9A, 0x02]],
        };
        let unit: Vec<u8> = nals.iter().flat_map(|nal| [&[0, 0, 0, 1][..], nal].concat()).collect();
        packets(0x100, &mut video_cc, &pes(0xE0, Some(frame * 3600), &unit), &mut out);
    }
    let opened = open(&out);
    let video = opened.tracks.iter().find(|track| track.kind == TrackKind::Video).unwrap();
    assert_eq!((video.family, video.width, video.height), ("h264/annexb", 1280, 720));
}
