//! vaapih265dec decodes to the bytes of a software decoder, which HEVC asks of every decoder.
//! Heights that are no whole count of 64 line CTBs lost the end of each picture on radeonsi.
//! Skips without a device.
//!
//! The hashes are FNV-1a over `ffmpeg -i FILE -pix_fmt yuv420p -f rawvideo -` of ffmpeg's software
//! decoder. `recoded` is two streams in a row that show 320x232, coded as 320x232 and as 320x240.
//!
//! ```sh
//! for cu in 8 16; do ffmpeg -f lavfi -i testsrc2=s=320x232:r=25:d=0.24 -pix_fmt yuv420p \
//!   -c:v libx265 -crf 34 -x265-params \
//!   "bframes=2:keyint=8:repeat-headers=1:info=0:min-cu-size=$cu" -f hevc $cu.hevc; done
//! cat 8.hevc 16.hevc > recoded_320x232.hevc
//! ```

// Test code.
#![allow(clippy::disallowed_methods)]

mod common {
    pub mod chain;
}

use common::chain::{Codec, FRAME_NS};
use profluens_core::bus::BusMessage;
use profluens_core::harness::Harness;
use profluens_core::time::Timestamp;
use profluens_vaapi::VaapiH265Dec;

const SLOT: usize = 320 * 240 * 2;

fn fnv(hash: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(hash, |hash, byte| (hash ^ u64::from(*byte)).wrapping_mul(0x100_0000_01B3))
}

fn check(name: &str, data: &[u8], pictures: usize, want: u64) {
    if !profluens_vaapi::probe().is_some_and(|caps| caps.supports("h265/annexb")) {
        eprintln!("skip {name}, no VA-API device decodes HEVC");
        return;
    }
    let mut harness = Harness::with_slot_size(VaapiH265Dec::new(), SLOT);
    let (mut hash, mut count) = (0xCBF2_9CE4_8422_2325, 0);
    let units = Codec::H265.units(data);
    for (at, unit) in units.iter().enumerate() {
        let mut buf = harness.alloc(unit);
        buf.pts = Timestamp::from_nanos(at as u64 * FRAME_NS);
        harness.push(buf).expect("push");
        for picture in harness.drain_outputs() {
            (hash, count) = (fnv(hash, picture.memory.data()), count + 1);
        }
    }
    for picture in harness.eos().expect("eos") {
        (hash, count) = (fnv(hash, picture.memory.data()), count + 1);
    }
    let messages = harness.bus_messages();
    let warned = messages.iter().any(|message| matches!(message, BusMessage::Warning { .. }));
    assert!(!warned, "{name}, a warning");
    assert_eq!((count, hash), (pictures, want), "{name}, pictures and their hash");
}

#[test]
fn a_height_of_no_whole_ctbs_decodes_to_the_end() {
    check("240", include_bytes!("fixtures/ipb_320x240.hevc"), 20, 0x1DB5_6271_88C9_2B1C);
    check("96", include_bytes!("fixtures/p_160x96.hevc"), 20, 0xEB46_CFE5_5B89_6E8B);
    check("refs", include_bytes!("fixtures/refs6_320x240.hevc"), 20, 0x536B_8F01_684C_1F93);
    check("open gop", include_bytes!("fixtures/opengop_320x240.hevc"), 50, 0xC70D_395D_B818_4919);
}

#[test]
fn a_cropped_picture_decodes_to_the_end() {
    check("cropped", include_bytes!("fixtures/crop_320x236.hevc"), 12, 0xC03D_4331_7264_7BCE);
}

/// The surfaces follow the size coded and not the size shown.
#[test]
fn a_stream_coded_anew_at_the_size_shown_decodes_to_the_end() {
    check("recoded", include_bytes!("fixtures/recoded_320x232.hevc"), 12, 0x8683_CA8B_FEBE_742A);
}
