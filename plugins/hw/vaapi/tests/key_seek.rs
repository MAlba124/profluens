//! A key seek sends a decoder one keyframe and nothing behind it, the decoder puts its picture out
//! though the stream reorders. Skips without a device that decodes the family.

// Test code.
#![allow(clippy::disallowed_methods)]

mod common {
    pub mod chain;
}

use common::chain::{Codec, FRAME_NS};
use profluens_core::bus::BusMessage;
use profluens_core::harness::Harness;
use profluens_core::time::Timestamp;

const H264: &[u8] = include_bytes!("fixtures/ipb_320x240.h264");
const HEVC: &[u8] = include_bytes!("fixtures/ipb_320x240.hevc");
const SLOT: usize = 1 << 20;

type Picture = (Timestamp, Vec<u8>);

/// The stream's units with a stamp each, in decode order, and the IDR pictures among them.
struct Stream {
    codec: Codec,
    units: Vec<(Timestamp, Vec<u8>)>,
    keys: Vec<usize>,
}

fn is_idr(codec: Codec, unit: &[u8]) -> bool {
    unit.windows(4).any(|bytes| {
        bytes[..3] == [0, 0, 1]
            && match codec {
                Codec::H264 => bytes[3] & 0x1F == 5,
                Codec::H265 => matches!((bytes[3] >> 1) & 0x3F, 19 | 20),
            }
    })
}

fn harness(codec: Codec) -> Harness {
    match codec {
        Codec::H264 => Harness::with_slot_size(profluens_vaapi::VaapiH264Dec::new(), SLOT),
        Codec::H265 => Harness::with_slot_size(profluens_vaapi::VaapiH265Dec::new(), SLOT),
    }
}

/// The stream stamped by the order its pictures go out in, and those pictures. None without a
/// device.
fn stream(codec: Codec, data: &[u8]) -> Option<(Stream, Vec<Picture>)> {
    if !profluens_vaapi::probe().is_some_and(|caps| caps.supports(codec.family())) {
        eprintln!("skip, no VA-API device decodes {}", codec.family());
        return None;
    }
    let units = codec.units(data);
    // stamped by decode order first, the pictures then say where each goes
    let mut order = harness(codec);
    let by_decode = |at: usize| Timestamp::from_nanos(at as u64);
    for (at, unit) in units.iter().enumerate() {
        push(&mut order, by_decode(at), unit);
    }
    let shown = finish(order);
    assert_eq!(shown.len(), units.len(), "played through, every picture once");
    let stamp = |at: usize| shown.iter().position(|picture| picture.0 == by_decode(at)).unwrap();
    let keys = (0..units.len()).filter(|at| is_idr(codec, &units[*at])).collect();
    let units: Vec<_> = units
        .into_iter()
        .enumerate()
        .map(|(at, unit)| (Timestamp::from_nanos(stamp(at) as u64 * FRAME_NS), unit))
        .collect();
    assert!(!units.is_sorted_by_key(|unit| unit.0), "the fixture reorders");
    let pictures = shown.into_iter().enumerate();
    let pictures =
        pictures.map(|(at, (_, bytes))| (Timestamp::from_nanos(at as u64 * FRAME_NS), bytes));
    Some((Stream { codec, units, keys }, pictures.collect()))
}

fn push(harness: &mut Harness, pts: Timestamp, unit: &[u8]) {
    let mut buf = harness.alloc(unit);
    buf.pts = pts;
    harness.push(buf).expect("push");
}

fn out(harness: &mut Harness) -> Vec<Picture> {
    // passes with no input, as a decoder waiting on the device gets
    for _ in 0..4 {
        harness.crank().expect("crank");
    }
    let warned =
        harness.bus_messages().iter().any(|message| matches!(message, BusMessage::Warning { .. }));
    assert!(!warned, "a warning");
    harness.drain_outputs().iter().map(|buf| (buf.pts, buf.memory.data().to_vec())).collect()
}

/// Not the bytes, on radeonsi the HEVC decoder gives some B pictures other ones from run to run,
/// where ffmpeg over the same driver does not.
fn stamps(pictures: &[Picture]) -> Vec<Timestamp> {
    pictures.iter().map(|picture| picture.0).collect()
}

fn finish(mut harness: Harness) -> Vec<Picture> {
    let mut pictures = out(&mut harness);
    let rest = harness.eos().expect("eos");
    pictures.extend(rest.iter().map(|buf| (buf.pts, buf.memory.data().to_vec())));
    pictures
}

fn a_key_seek_shows_its_picture(codec: Codec, data: &[u8]) {
    let Some((stream, pictures)) = stream(codec, data) else { return };
    assert!(stream.keys.len() > 1, "a key past the first");
    let mut harness = harness(stream.codec);
    // one decoder for every seek, a scrub, with pictures of the one before still in the reorder
    push(&mut harness, stream.units[0].0, &stream.units[0].1);
    push(&mut harness, stream.units[1].0, &stream.units[1].1);
    for &key in stream.keys.iter().chain(stream.keys.iter().rev()) {
        let (pts, unit) = &stream.units[key];
        harness.seek_key(0, *pts).expect("seek");
        push(&mut harness, *pts, unit);
        let got = out(&mut harness);
        let want: Vec<_> = pictures.iter().filter(|picture| picture.0 == *pts).cloned().collect();
        assert!(got == want, "unit {key}, {} pictures out for its one", got.len());
    }
}

#[test]
fn a_key_seek_shows_its_picture_in_a_reordered_h264_stream() {
    a_key_seek_shows_its_picture(Codec::H264, H264);
}

#[test]
fn a_key_seek_shows_its_picture_in_a_reordered_h265_stream() {
    a_key_seek_shows_its_picture(Codec::H265, HEVC);
}

/// Units behind the keyframe, from a demuxer that does not stop there, still go out in order.
#[test]
fn units_behind_a_key_seek_go_out_in_order() {
    for (codec, data) in [(Codec::H264, H264), (Codec::H265, HEVC)] {
        let Some((stream, pictures)) = stream(codec, data) else { continue };
        let mut harness = harness(codec);
        harness.seek_key(0, stream.units[0].0).expect("seek");
        for (pts, unit) in &stream.units {
            push(&mut harness, *pts, unit);
        }
        assert_eq!(stamps(&finish(harness)), stamps(&pictures), "{codec:?}");
    }
}

/// A seek that plays on keeps the reorder, its first picture goes out when the stream says so.
#[test]
fn a_seek_that_plays_on_shows_the_pictures_of_a_plain_run() {
    for (codec, data) in [(Codec::H264, H264), (Codec::H265, HEVC)] {
        let Some((stream, pictures)) = stream(codec, data) else { continue };
        let key = *stream.keys.last().expect("a key");
        let from = stream.units[key].0;
        let mut harness = harness(codec);
        harness.seek_key(0, stream.units[0].0).expect("seek");
        push(&mut harness, stream.units[0].0, &stream.units[0].1);
        harness.seek(0, from).expect("seek");
        for (pts, unit) in &stream.units[key..] {
            push(&mut harness, *pts, unit);
        }
        let mut want = stamps(&pictures);
        want.retain(|pts| *pts >= from);
        assert_eq!(stamps(&finish(harness)), want, "{codec:?}");
    }
}
