//! `libavaacenc` end to end, decoded again by `libavaacdec`.

// Test code.
#![allow(clippy::disallowed_methods)]

use profluens_core::buffer::Buffer;
use profluens_core::event::Event;
use profluens_core::format::{Value, ValueDesc};
use profluens_core::harness::Harness;
use profluens_core::time::Timestamp;
use profluens_libav::{LibavAacEnc, LibavAudioDec};

#[path = "../../../lib/audio/tests/support/pause.rs"]
mod pause;

const SLOT: usize = 64 * 1024;
const RATE: i64 = 48_000;
/// The encoder's priming, the shift of every stamp.
const PRIMING: i64 = 1024;

fn ns(sample: i64) -> u64 {
    (sample * 1_000_000_000 / RATE) as u64
}

fn encoder(e: LibavAacEnc) -> Harness {
    let mut h = Harness::with_slot_size(e, SLOT);
    h.fix_sink_format(
        LibavAacEnc::IN,
        "audio/raw",
        &[
            ("rate", ValueDesc::Int(RATE)),
            ("channels", ValueDesc::Int(2)),
            ("sample", ValueDesc::Id("s16")),
        ],
    );
    h
}

fn tone(from: i64, samples: usize) -> Vec<u8> {
    (0..samples)
        .flat_map(|i| {
            let t = (from + i as i64) as f32 / RATE as f32;
            let v = (0.5 * (2.0 * std::f32::consts::PI * 1000.0 * t).sin() * 32767.0) as i16;
            let b = v.to_le_bytes();
            [b[0], b[1], b[0], b[1]]
        })
        .collect()
}

fn feed(h: &mut Harness, from: i64, samples: usize, chunk: usize, out: &mut Vec<Buffer>) {
    feed_with(h, from, samples, chunk, true, out);
}

/// `stamped` false leaves every buffer at `Timestamp::NONE`.
fn feed_with(
    h: &mut Harness,
    from: i64,
    samples: usize,
    chunk: usize,
    stamped: bool,
    out: &mut Vec<Buffer>,
) {
    let mut at = 0;
    while at < samples {
        let n = chunk.min(samples - at);
        let mut b = h.alloc(&tone(from + at as i64, n));
        if stamped {
            b.pts = Timestamp(ns(from + at as i64));
        }
        h.push(b).expect("push");
        out.extend(h.drain_outputs());
        at += n;
    }
}

fn ns_i(sample: i64) -> i64 {
    sample * 1_000_000_000 / RATE
}

fn stamps(out: &[Buffer]) -> Vec<u64> {
    out.iter().map(|b| b.pts.0).collect()
}

/// `out` through `libavaacdec` told the priming, the left channel.
fn decode_left(out: &[Buffer]) -> Vec<f32> {
    let mut d = Harness::with_slot_size(LibavAudioDec::aac(), SLOT);
    d.fix_sink_format(
        LibavAudioDec::IN,
        "aac",
        &[
            ("rate", ValueDesc::Int(RATE)),
            ("channels", ValueDesc::Int(2)),
            ("delay", ValueDesc::Int(ns_i(PRIMING))),
        ],
    );
    let mut pcm = Vec::new();
    for b in out {
        let mut i = d.alloc(b.memory.data());
        i.pts = b.pts;
        d.push(i).expect("push");
        for o in d.drain_outputs() {
            pcm.extend_from_slice(o.memory.data());
        }
    }
    for o in d.eos().expect("eos") {
        pcm.extend_from_slice(o.memory.data());
    }
    pcm.as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from(i16::from_le_bytes([c[0], c[1]])) / 32768.0)
        .collect()
}

/// The tone [`tone`] makes, the left channel as f32.
fn tone_left(from: i64, samples: usize) -> Vec<f32> {
    tone(from, samples)
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from(i16::from_le_bytes([c[0], c[1]])) / 32768.0)
        .collect()
}

fn rms_error(a: &[f32], b: &[f32]) -> f32 {
    let sum: f32 = a.iter().zip(b).map(|(x, y)| (x - y) * (x - y)).sum();
    (sum / a.len().min(b.len()) as f32).sqrt()
}

/// The priming packet goes out at zero with the delay declared, so the decoder has the overlap
/// and the first frame decodes as well as the rest.
#[test]
fn the_first_frame_from_zero_decodes_whole() {
    let mut h = encoder(LibavAacEnc::new());
    let mut out = Vec::new();
    feed(&mut h, 0, RATE as usize / 2, 1000, &mut out);
    out.extend(h.eos().expect("eos"));
    let left = decode_left(&out);
    let want = tone_left(0, RATE as usize / 2);
    assert!(left.len() >= want.len(), "{} samples back", left.len());
    let first = rms_error(&left[..1024], &want[..1024]);
    let mid = rms_error(&left[4096..8192], &want[4096..8192]);
    // about 1.6 times the middle's, 35 times without the priming packet
    assert!(first < 4.0 * mid.max(0.002), "first frame off by {first}, the middle by {mid}");
}

#[test]
fn a_tone_comes_back_through_libavaacdec() {
    tone_round_trip(LibavAacEnc::new());
}

#[test]
fn the_fast_search_brings_the_tone_back_too() {
    tone_round_trip(LibavAacEnc::new().fast());
}

fn tone_round_trip(e: LibavAacEnc) {
    let mut h = encoder(e);
    let mut out = Vec::new();
    feed(&mut h, 0, 2 * RATE as usize, 1000, &mut out);
    out.extend(h.eos().expect("eos"));
    let f = h.announced().expect("announced");
    assert_eq!(f.get(h.vocabulary().field_id("channels").expect("field")), Some(Value::Int(2)));

    assert_eq!(
        f.get(h.vocabulary().field_id("delay").expect("field")),
        Some(Value::Int(ns_i(PRIMING)))
    );
    let asc = LibavAacEnc::config_for(48_000, 2).expect("config");
    assert_eq!(out[0].memory.data(), asc.as_slice(), "the config first");
    let packets = &out[1..];
    // the priming packet first, at zero, the stamps a frame ahead of what they present
    let want: Vec<u64> = (0..packets.len() as i64).map(|k| ns(k * 1024)).collect();
    assert_eq!(stamps(packets), want);
    assert_eq!(out[0].pts.0, 0);
    assert_eq!(packets.len(), 95);

    let left = decode_left(&out);
    assert!(left.len() >= 2 * RATE as usize, "{} samples back", left.len());
    let mid = &left[2048..2 * RATE as usize - 2048];
    let rms = (mid.iter().map(|v| v * v).sum::<f32>() / mid.len() as f32).sqrt();
    assert!((rms - 0.5 / 2f32.sqrt()).abs() < 0.03, "rms {rms}");
    let crossings = mid.windows(2).filter(|w| (w[0] < 0.0) != (w[1] < 0.0)).count();
    let per_s = crossings as f32 * RATE as f32 / mid.len() as f32;
    assert!((per_s - 2000.0).abs() < 20.0, "{per_s} crossings a second");
}

#[test]
fn aligned_runs_from_different_starts_share_their_stamps() {
    let run = |from: i64| {
        let mut h = encoder(LibavAacEnc::new().aligned());
        let mut out = Vec::new();
        feed(&mut h, from, 3 * RATE as usize - from as usize, 1536, &mut out);
        out.extend(h.eos().expect("eos"));
        stamps(&out[1..])
    };
    let all = run(0);
    let late = run(48_336);
    // the priming packet presents a frame ahead of the grid point, stamped on it
    assert_eq!(late[0], ns(49_152));
    assert_eq!(late[1], ns(49_152 + PRIMING));
    let shared = late.iter().filter(|s| all.contains(s)).count();
    // the short last frame and the tail land off the grid
    assert!(shared >= late.len() - 2, "{shared} of {} stamps shared", late.len());
}

#[test]
fn a_gap_starts_a_new_encode_with_the_stamps_in_order() {
    let mut h = encoder(LibavAacEnc::new());
    let mut out = Vec::new();
    feed(&mut h, 0, RATE as usize / 2, 1000, &mut out);
    feed(&mut h, 2 * RATE, RATE as usize / 2, 1000, &mut out);
    out.extend(h.eos().expect("eos"));
    let packets = &out[1..];
    assert!(packets.windows(2).all(|w| w[1].pts.0 >= w[0].pts.0 + w[0].duration.0), "no overlap");
    assert!(stamps(packets).contains(&ns(2 * RATE)), "the new encode starts on the new stamp");
    assert_eq!(
        packets.iter().filter(|b| b.memory.data() == out[0].memory.data()).count(),
        0,
        "one config"
    );
}

#[test]
fn a_flush_starts_over_with_the_config() {
    let mut h = encoder(LibavAacEnc::new());
    let mut out = Vec::new();
    feed(&mut h, RATE, RATE as usize / 2, 1000, &mut out);
    h.push_event(Event::FlushStart).expect("flush");
    h.push_event(Event::FlushStop).expect("flush");
    let mut after = Vec::new();
    feed(&mut h, 10 * RATE, RATE as usize / 2, 1000, &mut after);
    after.extend(h.eos().expect("eos"));
    let asc = LibavAacEnc::config_for(48_000, 2).expect("config");
    assert_eq!(after[0].memory.data(), asc.as_slice());
    assert_eq!(after[1].pts.0, ns(10 * RATE));
    assert_eq!(after[2].pts.0, ns(10 * RATE + PRIMING));
}

#[test]
fn unstamped_pcm_comes_out_whole_stamped_from_zero() {
    let total = 5 * RATE as usize;
    let mut h = encoder(LibavAacEnc::new());
    let mut out = Vec::new();
    feed_with(&mut h, 0, total, 1000, false, &mut out);
    out.extend(h.eos().expect("eos"));
    let asc = LibavAacEnc::config_for(48_000, 2).expect("config");
    assert_eq!(out[0].memory.data(), asc.as_slice(), "the config first");
    let packets = &out[1..];
    // one packet per started 1024 sample frame, priming and padding in
    assert_eq!(packets.len(), (total + 1024).div_ceil(1024));
    let want: Vec<u64> = (0..packets.len() as i64).map(|k| ns(k * 1024)).collect();
    assert_eq!(stamps(packets), want, "contiguous from zero");
    // no PCM lost, the packets cover every input sample and at most one frame of padding
    let last = packets.last().expect("packets");
    let end = ((last.pts.0 + last.duration.0) as i64 * RATE + 500_000_000) / 1_000_000_000;
    let end = end - PRIMING;
    assert!(end >= total as i64 && end < total as i64 + 1024, "covers {end} of {total}");
}

#[test]
fn unstamped_and_stamped_from_zero_put_out_the_same_stream() {
    let run = |stamped: bool| {
        let mut h = encoder(LibavAacEnc::new());
        let mut out = Vec::new();
        feed_with(&mut h, 0, 3 * RATE as usize, 1536, stamped, &mut out);
        out.extend(h.eos().expect("eos"));
        out.iter().map(|b| (b.pts.0, b.duration.0, b.memory.data().to_vec())).collect::<Vec<_>>()
    };
    let stamped = run(true);
    // the config, the priming packet and one per started frame
    assert_eq!(stamped.len(), 1 + (3 * RATE as usize + 1024).div_ceil(1024));
    assert_eq!(run(false), stamped);
}

/// A config and its packets stamped.
fn stamped_packets() -> (Vec<Buffer>, Vec<(Vec<u8>, Timestamp)>) {
    let mut encoding = encoder(LibavAacEnc::new());
    let mut packets = Vec::new();
    feed(&mut encoding, 0, RATE as usize, 4096, &mut packets);
    packets.extend(encoding.eos().expect("eos"));
    let (head, packets): (Vec<Buffer>, Vec<Buffer>) =
        packets.into_iter().partition(|packet| packet.memory.data().len() < 8);
    let stamped: Vec<(Vec<u8>, Timestamp)> =
        packets.iter().map(|packet| (packet.memory.data().to_vec(), packet.pts)).collect();
    (head, stamped)
}

#[test]
fn a_pause_a_loss_an_overlap_and_a_wrong_stamp_are_followed_as_stamped() {
    let (head, stamped) = stamped_packets();
    for pause_ms in [300, 16_000] {
        let mut decoding = Harness::with_slot_size(LibavAudioDec::aac(), SLOT);
        pause::check(
            &mut decoding,
            head.first().map(|packet| packet.memory.data()),
            &stamped,
            pause_ms,
            1,
        );
    }
    let new = || Harness::with_slot_size(LibavAudioDec::aac(), SLOT);
    pause::check_stamps(&new, head.first().map(|packet| packet.memory.data()), &stamped);
}

#[test]
fn a_packet_that_is_not_to_be_heard_is_decoded_and_left_out() {
    let (head, stamped) = stamped_packets();
    let new = || Harness::with_slot_size(LibavAudioDec::aac(), SLOT);
    pause::check_unheard(&new, head.first().map(|packet| packet.memory.data()), &stamped);
}
