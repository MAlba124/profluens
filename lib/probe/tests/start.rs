//! Where a film starts, held against the units its demuxer sends.

#![cfg(feature = "pipeline")]
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::disallowed_methods,
    clippy::disallowed_types,
    clippy::too_many_lines
)]

mod common;

use std::fs::File;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use common::*;
use profluens_core::batch::Inputs;
use profluens_core::buffer::BufferFlags;
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::format::OfferDesc;
use profluens_core::id::SinkPad;
use profluens_probe::pipeline::{demuxer, route};
use profluens_probe::{Caps, Opened, TrackKind, Want};

static ANY: [OfferDesc; 1] = [OfferDesc::wildcard()];
static PADS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &ANY }];
static DESC: ElementDesc = ElementDesc {
    name: "least",
    sinks: &PADS,
    srcs: &[],
    props: &[],
    sched: SchedHint::Active,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: None,
    io: false,
    couplings: &[],
};

/// Keeps the least stamp of a unit that is shown, the track's delay off.
struct Least(Arc<AtomicU64>, u64);

impl Element for Least {
    fn desc(&self) -> &'static ElementDesc {
        &DESC
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(unit) = inputs.pop() {
            if let Some(pts) = unit.pts.nanos()
                && !unit.flags.contains(BufferFlags::DECODE_ONLY)
            {
                self.0.fetch_min(pts.saturating_sub(self.1), Ordering::Relaxed);
            }
        }
        Ok(Flow::Ok)
    }
}

/// The least stamp of a sound or picture unit the demuxer sends.
fn sent(name: &str, bytes: &[u8], opened: &Opened) -> u64 {
    static TURN: Mutex<()> = Mutex::new(());
    let _turn = TURN.lock().unwrap_or_else(|held| held.into_inner());
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("start_{name}"));
    std::fs::write(&path, bytes).unwrap();
    let mut pipeline = profluens_reactor::pipeline();
    pipeline.set_select_all(false);
    let demux = demuxer(&mut pipeline, File::open(&path).unwrap(), &path, opened, false).unwrap();
    pipeline.preroll().unwrap();
    let least = Arc::new(AtomicU64::new(u64::MAX));
    for track in &opened.tracks {
        if !matches!(track.kind, TrackKind::Audio | TrackKind::Video) {
            continue;
        }
        let pad = route(&pipeline, demux, opened, track).unwrap().pad(&mut pipeline, demux);
        let sink = pipeline.add(Least(Arc::clone(&least), track.delay_ns));
        pipeline.link(demux.src(pad.unwrap()), sink.sink(SinkPad(0))).unwrap();
    }
    pipeline.run().unwrap();
    least.load(Ordering::Relaxed)
}

/// Ten pictures a second from `picture` on and a sound from `sound` on, in seconds.
fn film(name: &str, picture: &str, sound: &str, codecs: &[&str]) -> Option<Vec<u8>> {
    let video = ["-itsoffset", picture, "-f", "lavfi", "-i", "testsrc=s=64x48:r=10:d=2"];
    let audio = ["-itsoffset", sound, "-f", "lavfi", "-i", "sine=r=48000:d=2"];
    let maps = ["-map", "0:v", "-map", "1:a", "-copyts", "-g", "5"];
    let args: Vec<&str> =
        [&video[..], &audio[..], &maps[..], codecs, &["-avoid_negative_ts", "disabled"]].concat();
    ffmpeg(name, &args)
}

#[test]
fn a_film_starts_no_later_than_the_first_unit_its_demuxer_sends() {
    let avc = ["-c:v", "libx264", "-bf", "2", "-pix_fmt", "yuv420p", "-c:a", "aac"];
    let vpx = ["-c:v", "libvpx", "-c:a", "libopus"];
    let fragments = ["-movflags", "frag_keyframe+empty_moov+default_base_moof"];
    let indexed = ["-movflags", "frag_keyframe+global_sidx"];
    // the codec heads of the FLV are stamped 0
    let kinds: [(&str, Vec<&str>); 7] = [
        ("mkv", avc.to_vec()),
        ("webm", vpx.to_vec()),
        ("mp4", avc.to_vec()),
        ("mov", avc.to_vec()),
        ("frag.mp4", [&avc[..], &fragments[..]].concat()),
        ("sidx.mp4", [&avc[..], &indexed[..]].concat()),
        ("flv", avc.to_vec()),
    ];
    for (picture, sound) in [("0", "0"), ("5", "5"), ("5", "7"), ("6.5", "5"), ("7200", "7200")] {
        for (kind, codecs) in &kinds {
            let name = format!("{picture}_{sound}.{kind}");
            let Some(bytes) = film(&name, picture, sound, codecs) else { return };
            let opened = open_with(&bytes, Want::PLAYBACK, Caps::default()).0.unwrap();
            let first = sent(&name, &bytes, &opened);
            let start = opened.start_ns;
            assert!(start <= first, "{name} starts at {start}, a unit is stamped {first}");
            // the encoder's priming lies ahead of the sound where no delay is stated
            assert!(first - start <= 100 * MS, "{name} starts at {start}, not near {first}");
        }
    }
}

#[test]
fn an_ogg_film_starts_within_a_packet_or_so_of_its_first_unit() {
    let theora = ["-c:v", "libtheora", "-c:a"];
    for (picture, sound) in [("0", "0"), ("5", "5"), ("5", "7"), ("6.5", "5"), ("7200", "7200")] {
        for codec in ["libvorbis", "libopus", "flac"] {
            let name = format!("{picture}_{sound}_{codec}.ogg");
            let codecs = [&theora[..], &[codec]].concat();
            let Some(bytes) = film(&name, picture, sound, &codecs) else { return };
            let opened = open_with(&bytes, Want::PLAYBACK, Caps::default()).0.unwrap();
            let (first, start) = (sent(&name, &bytes, &opened), opened.start_ns);
            assert!(start <= first, "{name} starts at {start}, a unit is stamped {first}");
            assert!(first - start <= 250 * MS, "{name} starts at {start}, not near {first}");
        }
    }
    let song = open(&opus_file(7, 50, 312, 5 * 48_000));
    assert_eq!(song.start_ns, 5_000 * MS - 6_500_000, "less the pre-skip");
}

#[test]
fn a_container_that_does_not_say_where_it_starts_starts_at_0() {
    for rel in [
        "plugins/containers/tests/fixtures/mpegts/h264_aac.ts",
        "plugins/containers/tests/fixtures/ps/mpeg2_ac3.vob",
        "plugins/containers/tests/fixtures/avi/tiny.avi",
        "lib/probe/tests/fixtures/tone.opus",
    ] {
        assert_eq!(open(&fixture(rel)).start_ns, 0, "{rel}");
    }
}

/// Its codec heads are stamped 0.
#[test]
fn an_flv_starts_at_its_first_frame() {
    let flv = fixture("plugins/containers/tests/fixtures/flv/h264_aac.flv");
    let opened = open(&flv);
    assert_eq!((opened.start_ns, sent("h264_aac.flv", &flv, &opened)), (110 * MS, 110 * MS));
}

/// `cluster` as the first one of a file with a picture and two Opus tracks.
fn led_by(ahead: &[u8], cluster: &[u8]) -> Vec<u8> {
    let made = mkv_file(1);
    let mut bytes = made.bytes[..made.clusters[0] as usize].to_vec();
    bytes.extend_from_slice(ahead);
    bytes.extend_from_slice(&el(&[0x1F, 0x43, 0xB6, 0x75], cluster));
    bytes.resize(bytes.len() + 64, 0);
    bytes
}

#[test]
fn a_matroska_film_starts_at_its_first_cluster_less_the_delay_of_its_sound() {
    let stamp = uel(&[0xE7], 5_000);
    let picture = |rel| el(&[0xA3], &block(1, rel, 0x80, &avc_frame(&[0x65, 1, 2])));
    let (void, crc) = (el(&[0xEC], &[0; 40]), el(&[0xBF], &[1, 2, 3, 4]));
    let start = |cluster: Vec<u8>| open(&led_by(&[], &cluster)).start_ns;
    let at_5 = 5_000 * MS - MKV_DELAY_NS;
    assert_eq!(start([&stamp[..], &picture(0)].concat()), at_5);
    assert_eq!(start([&crc[..], &void, &stamp, &picture(0)].concat()), at_5, "a Void and a CRC-32");
    let open_group = [&stamp[..], &picture(80), &picture(-80), &picture(0)].concat();
    assert_eq!(start(open_group), at_5 - 80 * MS, "pictures ahead of the Timestamp");
    let grouped = el(&[0xA0], &el(&[0xA1], &block(2, -40, 0, &[8, 1])));
    assert_eq!(start([&stamp[..], &grouped].concat()), at_5 - 40 * MS, "a BlockGroup");
    assert_eq!(start(picture(0)), 0, "no Timestamp");
}

#[test]
fn a_first_cluster_past_the_window_costs_one_small_read_where_a_run_follows() {
    let caps = Caps { window: 64 << 10, ..Caps::default() };
    let font = el(&[0x19, 0x41, 0xA4, 0x69], &vec![7; 200 << 10]);
    let stamp = uel(&[0xE7], 5_000);
    let bytes = led_by(&font, &[&stamp[..], &[0xEC, 0x80]].concat());
    let reads = |want| {
        let (opened, log) = open_with(&bytes, want, caps);
        (opened.unwrap().start_ns, log)
    };
    let index = Want { index: true, ..Want::TRACKS };
    let (start, log) = reads(index);
    assert_eq!(start, 5_000 * MS - MKV_DELAY_NS);
    let (unknown, less) = reads(Want::TRACKS);
    assert_eq!(unknown, 0, "not asked");
    let cost: usize = log.iter().map(|need| need.len).sum::<usize>()
        - less.iter().map(|need| need.len).sum::<usize>();
    assert!(log.len() <= less.len() + 1 && cost <= 4 << 10, "{log:?} against {less:?}");
}
