//! Tracks a Matroska file took from an AVI, `V_MS/VFW/FOURCC`, have the times of decode order on
//! their blocks. Pictures come out stamped by the order they show in, as under a CodecID of their
//! own, played, sought, as a still and remuxed.

#![cfg(all(feature = "mkv_demux", feature = "mkv_mux", feature = "avi_demux"))]
// Test code, not an element.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use profluens_containers::avi::AviDemux;
use profluens_containers::mkv::ebml::id;
use profluens_containers::mkv::{
    Frame, MatroskaReader, MatroskaWriter, MkvDemux, MkvMux, Track, TrackConfig,
};
#[cfg(all(feature = "mp4_mux", feature = "mp4_demux"))]
use profluens_containers::mp4::{
    Mp4Reader,
    mux::{Mode, Mp4Mux},
};
use profluens_core::batch::Inputs;
use profluens_core::buffer::BufferFlags;
use profluens_core::clock::{Clock, MockClock};
use profluens_core::ctx::{Ctx, SeekTarget};
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::format::OfferDesc;
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::log::DebugSpec;
use profluens_core::pipeline::{Pipeline, SeekMode, Serves};
use profluens_core::time::Timestamp;
use profluens_libav::{LibavH264Dec, LibavH265Dec, LibavMpeg2Dec, LibavMpeg4Dec};

const FRAME: u64 = 40_000_000;
const PICTURES: usize = 50;

static BYTES: [OfferDesc; 1] = [OfferDesc::any("bytes")];
static ANY: [OfferDesc; 1] = [OfferDesc::wildcard()];
static SRC_PADS: [PadDesc; 1] = [PadDesc { name: "src", offers: &BYTES }];
static SINK_PADS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &ANY }];

const fn desc(
    name: &'static str,
    sinks: &'static [PadDesc],
    srcs: &'static [PadDesc],
) -> ElementDesc {
    ElementDesc {
        name,
        sinks,
        srcs,
        props: &[],
        sched: SchedHint::Active,
        inputs: if sinks.is_empty() { InputPolicy::None } else { InputPolicy::Any },
        latency: LatencyDesc::NONE,
        make_default: None,
        io: false,
        couplings: &[],
    }
}

static SRC: ElementDesc = desc("memsrc", &[], &SRC_PADS);
static SINK: ElementDesc = desc("recsink", &SINK_PADS, &[]);
const IN: SinkPad = SinkPad(0);
const OUT: SrcPad = SrcPad(0);

/// Pushes the file, or serves ranges of it when pulled.
struct MemSrc {
    file: Arc<[u8]>,
    pull: bool,
    at: usize,
    stamp: Timestamp,
}

impl Element for MemSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC
    }

    fn preroll(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        ctx.publish_serves(Serves::FILE);
        Ok(())
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        ctx.publish_serves(Serves::FILE);
        if self.pull {
            ctx.offer_ranges(OUT);
        }
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        if ctx.pulled(OUT) {
            while let Some(mut ask) = ctx.next_ask(OUT) {
                let from = (ask.offset as usize).min(self.file.len());
                let len =
                    (ask.len as usize).min(self.file.len() - from).min(ask.buf.memory.capacity());
                ask.buf.memory.as_mut_full()[..len].copy_from_slice(&self.file[from..from + len]);
                ask.buf.memory.set_len(len);
                ctx.serve(OUT, ask.tag, ask.buf);
            }
            return Ok(if ctx.asks_over(OUT) { Flow::Eos } else { Flow::Ok });
        }
        if self.at >= self.file.len() {
            return Ok(Flow::Eos);
        }
        let Some(mut buf) = ctx.try_alloc() else { return Ok(Flow::Ok) };
        let len = 1000.min(buf.memory.capacity()).min(self.file.len() - self.at);
        buf.memory.as_mut_full()[..len].copy_from_slice(&self.file[self.at..self.at + len]);
        buf.memory.set_len(len);
        buf.pts = std::mem::replace(&mut self.stamp, Timestamp::NONE);
        ctx.out(OUT).push(buf);
        self.at += len;
        Ok(Flow::Ok)
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if matches!(event, Event::FlushStart) && !ctx.pulled(OUT) {
            let start = SeekTarget { to_byte: 0, at: Timestamp::ZERO };
            let target = ctx.seek_target().unwrap_or(start);
            (self.at, self.stamp) = (target.to_byte as usize, target.at);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Shown {
    pts: Option<u64>,
    key: bool,
    data: Vec<u8>,
}

struct RecSink(Arc<Mutex<Vec<Shown>>>);

impl Element for RecSink {
    fn desc(&self) -> &'static ElementDesc {
        &SINK
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(buf) = inputs.pop() {
            if !buf.flags.contains(BufferFlags::HEADER) {
                let key = buf.flags.contains(BufferFlags::KEYFRAME);
                let data = buf.memory.data().to_vec();
                self.0.lock().unwrap().push(Shown { pts: buf.pts.nanos(), key, data });
            }
        }
        Ok(Flow::Ok)
    }
}

/// The one video track of `file` through its demuxer and `behind` it, `seek` sent ahead of the
/// first pass.
fn play(
    file: &[u8],
    pull: bool,
    behind: Option<Box<dyn Element>>,
    seek: Option<(u64, SeekMode)>,
) -> Vec<Shown> {
    let clock = MockClock::new();
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let mut pipeline = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
    let src = pipeline.add(MemSrc { file: Arc::from(file), pull, at: 0, stamp: Timestamp::NONE });
    let demux: Box<dyn Element> = match file.starts_with(b"RIFF") {
        true => Box::new(
            AviDemux::new(file[..file.len().min(16 << 10)].to_vec())
                .with_len(Some(file.len() as u64)),
        ),
        false => {
            let cluster = file.windows(4).position(|octets| octets == id::CLUSTER).unwrap();
            Box::new(MkvDemux::new(file[..cluster].to_vec()))
        }
    };
    let demux = pipeline.add_boxed(demux);
    pipeline.set_element_pool(src, 1 << 20, 8);
    pipeline.set_element_pool_bytes(demux, 64 << 10, 64, 64 << 20);
    pipeline.link(src.src(OUT), demux.sink(IN)).unwrap();
    let pad = pipeline.preroll().unwrap().srcs.remove(0);
    let mut from = demux.src(pad.pad);
    if let Some(behind) = behind {
        let behind = pipeline.add_boxed(behind);
        pipeline.link(from, behind.sink(IN)).unwrap();
        from = behind.src(OUT);
    }
    let shown = Arc::new(Mutex::new(Vec::new()));
    let sink = pipeline.add(RecSink(Arc::clone(&shown)));
    pipeline.link(from, sink.sink(IN)).unwrap();
    let mut run = pipeline.step(shared).unwrap();
    if let Some((to, mode)) = seek {
        pipeline.control().seek(Timestamp(to), mode).unwrap();
    }
    for pass in 0usize.. {
        assert!(pass < 2_000_000, "the run did not end");
        let ready: Vec<usize> = (0..run.groups()).filter(|group| run.ready(*group)).collect();
        if !ready.is_empty() {
            run.pass(ready[pass % ready.len()]).unwrap();
            continue;
        }
        match run.next_deadline() {
            Some(at) if at > clock.now() => clock.advance(Timestamp(at.0 - clock.now().0)),
            Some(_) => {}
            None => break,
        }
    }
    let _ = run.finish();
    std::mem::take(&mut *shown.lock().unwrap())
}

/// Two seconds of moving pictures by `encoder`, None without an ffmpeg that has it.
fn encoded(name: &str, encoder: &str) -> Option<(Track, Vec<Frame>)> {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("mkv_decode_timed");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    let input = "-v error -y -f lavfi -i testsrc2=size=96x64:rate=25:d=2 -pix_fmt yuv420p -c:v";
    let made = Command::new("ffmpeg")
        .env_remove("LD_LIBRARY_PATH")
        .args(input.split(' ').chain(encoder.split(' ')))
        .arg(&path)
        .status();
    if !made.is_ok_and(|status| status.success()) {
        eprintln!("skipped: no ffmpeg with {encoder}");
        return None;
    }
    let mut reader = MatroskaReader::new();
    reader.push(&std::fs::read(&path).unwrap()).unwrap();
    let frames: Vec<Frame> = std::iter::from_fn(|| reader.next_frame()).collect();
    assert_eq!(frames.len(), PICTURES, "{encoder}");
    Some((reader.tracks()[0].clone(), frames))
}

/// `frames` with cues, their blocks at `times`, in a track of `codec_id`.
fn muxed(codec_id: &str, head: Vec<u8>, frames: &[Frame], times: &[u64]) -> Vec<u8> {
    let mut writer = MatroskaWriter::new(vec![TrackConfig::video(1, codec_id, head, 96, 64)]);
    writer.enable_cues();
    writer.set_duration_ns(PICTURES as u64 * FRAME);
    let mut file = Vec::new();
    writer.write_header(&mut file).unwrap();
    for (frame, time) in frames.iter().zip(times) {
        writer.write_frame(&mut file, 1, *time, &frame.data, frame.keyframe).unwrap();
    }
    writer.finalize(&mut file);
    file
}

fn bitmap(tag: &[u8; 4], extra: &[u8]) -> Vec<u8> {
    let mut head = [40 + extra.len() as u32, 96, 64, 0x18_0001].map(u32::to_le_bytes).concat();
    head.extend(tag);
    head.extend([0; 20]);
    head.extend(extra);
    head
}

/// A stream under its own CodecID, and under a fourcc by the times of decode order and of
/// presentation.
struct Films {
    what: &'static str,
    decoder: fn() -> Box<dyn Element>,
    /// The time each picture shows at, in decode order.
    shown: Vec<u64>,
    own: Vec<u8>,
    decode_timed: Vec<u8>,
    shown_timed: Vec<u8>,
}

type Case = (&'static str, &'static [u8; 4], fn() -> Box<dyn Element>);

const H264: fn() -> Box<dyn Element> = || Box::new(LibavH264Dec::new());
const H265: fn() -> Box<dyn Element> = || Box::new(LibavH265Dec::new());
const MPEG2: fn() -> Box<dyn Element> = || Box::new(LibavMpeg2Dec::new());
const MPEG4: fn() -> Box<dyn Element> = || Box::new(LibavMpeg4Dec::new());

const WITH_B_FRAMES: [Case; 6] = [
    ("libx264 -bf 2 -g 10 -b_strategy 0", b"H264", H264),
    ("libx264 -bf 3 -g 10 -b_strategy 0 -x264-params b-pyramid=normal", b"H264", H264),
    ("libx265 -x265-params log-level=none:bframes=3:b-adapt=0:keyint=10", b"HEVC", H265),
    ("mpeg2video -bf 2 -g 10", b"MPG2", MPEG2),
    ("mpeg1video -bf 2 -g 10", b"MPG1", MPEG2),
    ("mpeg4 -bf 2 -g 10", b"XVID", MPEG4),
];

const WITHOUT: [Case; 4] = [
    ("libx264 -bf 0 -g 10", b"H264", H264),
    ("libx265 -x265-params log-level=none:bframes=0:keyint=10", b"HEVC", H265),
    ("mpeg2video -g 10", b"MPG2", MPEG2),
    ("mpeg4 -g 10", b"XVID", MPEG4),
];

fn films(cases: &'static [Case]) -> impl Iterator<Item = Films> {
    // tests that run at once encode the same cases, each into a file of its own
    static MADE: AtomicU32 = AtomicU32::new(0);
    cases.iter().filter_map(|&(what, tag, decoder)| {
        let nth = MADE.fetch_add(1, Ordering::Relaxed);
        let name = format!("{}_{nth}.mkv", std::process::id());
        let (track, frames) = encoded(&name, what)?;
        let place = |pts: u64| frames.iter().filter(|other| other.pts_ns < pts).count() as u64;
        let shown: Vec<u64> = frames.iter().map(|frame| place(frame.pts_ns) * FRAME).collect();
        let decoded: Vec<u64> = (0..PICTURES as u64).map(|at| at * FRAME).collect();
        let head = bitmap(tag, &track.codec_private);
        let vfw = "V_MS/VFW/FOURCC";
        Some(Films {
            what,
            decoder,
            own: muxed(&track.codec_id, track.codec_private.clone(), &frames, &shown),
            decode_timed: muxed(vfw, head.clone(), &frames, &decoded),
            shown_timed: muxed(vfw, head, &frames, &shown),
            shown,
        })
    })
}

#[test]
fn pictures_are_stamped_by_the_order_they_show_in() {
    for film in films(&WITH_B_FRAMES) {
        let what = film.what;
        assert!(!film.shown.is_sorted(), "{what} has B-frames");
        let own = play(&film.own, false, None, None);
        let stamps: Vec<_> = film.shown.iter().map(|time| Some(*time)).collect();
        assert_eq!(own.iter().map(|one| one.pts).collect::<Vec<_>>(), stamps, "{what}");
        let seen = play(&film.own, false, Some((film.decoder)()), None);
        assert!(seen.len() == PICTURES && seen.is_sorted_by_key(|one| one.pts), "{what}");
        // a muxer that wrote presentation times gets each picture's own back
        for (how, file) in [("decode", &film.decode_timed), ("shown", &film.shown_timed)] {
            for pull in [false, true] {
                let what = format!("{what}, {how} times, pull {pull}");
                let times = |all: &[Shown]| all.iter().map(|one| one.pts).collect::<Vec<_>>();
                let played = play(file, pull, None, None);
                assert_eq!(times(&played), stamps, "{what}");
                assert!(played == own, "{what}, other keys or bytes");
                let decoded = play(file, pull, Some((film.decoder)()), None);
                assert_eq!(times(&decoded), times(&seen), "{what}, decoded");
                assert!(decoded == seen, "{what}, other pictures");
            }
        }
    }
}

#[test]
fn a_track_without_b_frames_keeps_the_times_of_its_blocks() {
    for film in films(&WITHOUT) {
        assert!(film.shown.is_sorted(), "{}", film.what);
        for pull in [false, true] {
            let played = play(&film.decode_timed, pull, None, None);
            assert!(played == play(&film.own, pull, None, None), "{} {pull}", film.what);
        }
    }
}

/// Each picture out after a seek has the time it has played through, and a still is one key
/// picture.
#[test]
fn a_seek_leaves_each_picture_its_time() {
    for film in films(&WITH_B_FRAMES) {
        let through = play(&film.decode_timed, true, None, None);
        for to in [0, 7, 11, 23, 49].map(|at| at * FRAME) {
            for (pull, mode) in [
                (true, SeekMode::Accurate),
                (true, SeekMode::Keyframe),
                (false, SeekMode::Keyframe),
            ] {
                let what = format!("{} to {to}, {mode:?}, pull {pull}", film.what);
                let mut out = play(&film.decode_timed, pull, None, Some((to, mode)));
                // the seek is sent while the head plays, what was out ahead of it stays
                let from = out.iter().rposition(|one| one.key && one.pts <= Some(to + 3 * FRAME));
                let from = from.unwrap_or_else(|| panic!("{what}, no key"));
                out.drain(..from);
                assert!(!out.is_empty(), "{what}");
                assert!(through.ends_with(&out), "{what}, {:?}", out[0].pts);
            }
            let still = play(&film.decode_timed, true, None, Some((to, SeekMode::Key)));
            let what = format!("{} still at {to}", film.what);
            assert_eq!(still.len(), 1, "{what}");
            assert!(still[0].key, "{what}");
            let same = through.iter().find(|one| one.data == still[0].data).expect("a picture");
            // the leading pictures of an open group are not read for it
            let early = same.pts.zip(still[0].pts).map(|(through, still)| through - still);
            assert!(early.is_some_and(|early| early <= 3 * FRAME), "{what}, {early:?}");
        }
    }
}

/// An open group of an AVI starts without parameter sets, those of the first chunk lead it. So
/// does one of the same chunks in Matroska.
#[test]
fn a_seek_past_the_only_parameter_sets_shows_pictures() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("mkv_decode_timed");
    let name = format!("{}_open.mkv", std::process::id());
    let open = "libx264 -bf 3 -g 10 -b_strategy 0 -x264-params open-gop=1:b-pyramid=normal";
    let Some((_, mut frames)) = encoded(&name, open) else { return };
    let avi = dir.join(&name).with_extension("avi");
    let made = Command::new("ffmpeg")
        .env_remove("LD_LIBRARY_PATH")
        .args(["-v", "error", "-y", "-i"])
        .arg(dir.join(&name))
        .args(["-c", "copy", "-bsf:v", "h264_mp4toannexb", "-vtag", "H264"])
        .arg(&avi)
        .status();
    assert!(made.is_ok_and(|status| status.success()));
    let whole = std::fs::read(&avi).unwrap();
    let movi = whole.windows(4).position(|octets| octets == b"movi").unwrap();
    // without those ffmpeg puts in the strf too
    let mut bare = whole.clone();
    for at in 0..movi {
        if matches!(whole[at..at + 5], [0, 0, 0, 1, 0x67 | 0x68]) {
            bare[at + 4] = 0x0C;
        }
    }
    let mut chunks = Vec::new();
    let mut at = movi + 4;
    while whole[at..at + 4] == *b"00dc" {
        let size = u32::from_le_bytes(whole[at + 4..at + 8].try_into().unwrap()) as usize;
        chunks.push(&whole[at + 8..at + 8 + size]);
        at += 8 + size.next_multiple_of(2);
    }
    let sps = |chunk: &[u8]| chunk.windows(5).any(|octets| octets == [0, 0, 0, 1, 0x67]);
    assert!(sps(chunks[0]) && !chunks[1..].iter().any(|chunk| sps(chunk)), "in the first alone");
    // an empty one holds the place of a picture
    chunks.retain(|chunk| !chunk.is_empty());
    assert_eq!(chunks.len(), PICTURES);
    frames.iter_mut().zip(&chunks).for_each(|(frame, chunk)| frame.data = chunk.to_vec());
    let decoded: Vec<u64> = (0..PICTURES as u64).map(|at| at * FRAME).collect();
    let mkv = muxed("V_MS/VFW/FOURCC", bitmap(b"H264", &[]), &frames, &decoded);
    for film in [whole, bare, mkv] {
        let through = play(&film, true, Some(H264()), None);
        let sought = play(&film, true, Some(H264()), Some((30 * FRAME, SeekMode::Accurate)));
        assert_eq!(through.len(), PICTURES);
        // the seek is sent while the head plays, what was out ahead of it stays
        let from = sought.iter().position(|one| one.pts >= Some(30 * FRAME)).expect("a picture");
        assert!(sought[from..] == through[30..], "{} pictures", sought.len() - from);
    }
}

/// The families the muxers here take.
fn muxable() -> impl Iterator<Item = Films> {
    films(&WITH_B_FRAMES).filter(|film| film.what.starts_with("libx26"))
}

fn remuxed(file: &[u8], mux: Box<dyn Element>) -> Vec<u8> {
    play(file, true, Some(mux), None).into_iter().flat_map(|piece| piece.data).collect()
}

#[test]
fn a_remux_has_the_presentation_times() {
    for film in muxable() {
        let out = remuxed(&film.decode_timed, Box::new(MkvMux::from_caps()));
        let mut reader = MatroskaReader::new();
        reader.push(&out).unwrap();
        assert_ne!(reader.tracks()[0].codec_id, "V_MS/VFW/FOURCC", "{}", film.what);
        let times: Vec<u64> =
            std::iter::from_fn(|| reader.next_frame()).map(|frame| frame.pts_ns).collect();
        assert_eq!(times, film.shown, "{}", film.what);
    }
}

#[cfg(all(feature = "mp4_mux", feature = "mp4_demux"))]
#[test]
fn a_remux_to_mp4_has_the_presentation_times() {
    for film in muxable() {
        let samples = |file: &[u8]| {
            let out = remuxed(file, Box::new(Mp4Mux::tracks(Mode::Fragmented, 1)));
            let mut reader = Mp4Reader::new(&out).unwrap();
            reader.push_bytes(&out);
            reader.finish();
            std::iter::from_fn(|| reader.next_sample())
                .map(|sample| (sample.pts, sample.dts, sample.sync, sample.payload.data().to_vec()))
                .collect::<Vec<_>>()
        };
        let out = samples(&film.decode_timed);
        let mut order: Vec<usize> = (0..out.len()).collect();
        order.sort_by_key(|&at| out[at].0);
        let shown: Vec<u64> = order.iter().map(|&at| film.shown[at] / FRAME).collect();
        assert_eq!(shown, (0..PICTURES as u64).collect::<Vec<_>>(), "{}", film.what);
        assert!(out == samples(&film.own), "{}", film.what);
    }
}

/// XviD's packed B-frames come out of Matroska as of the AVI they were copied from.
#[test]
fn packed_b_frames_play_as_from_the_avi() {
    let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/avi/xvid_bf2.avi");
    let avi = std::fs::read(fixture).unwrap();
    let mut at = avi.windows(4).position(|octets| octets == b"movi").unwrap() + 4;
    let (mut frames, mut times, mut slot) = (Vec::new(), Vec::new(), 0);
    while at + 8 <= avi.len() && &avi[at..at + 4] != b"idx1" {
        let len = u32::from_le_bytes(avi[at + 4..at + 8].try_into().unwrap()) as usize;
        if len > 0 {
            let data = avi[at + 8..at + 8 + len].to_vec();
            frames.push(Frame {
                track_number: 1,
                pts_ns: slot * FRAME,
                duration_ns: None,
                keyframe: frames.is_empty(),
                data,
                t35: Vec::new(),
                discard_ns: 0,
                early: false,
            });
            times.push(slot * FRAME);
        }
        slot += 1;
        at += 8 + len + (len & 1);
    }
    let copied = muxed("V_MS/VFW/FOURCC", bitmap(b"XVID", b""), &frames, &times);
    for decoder in [None, Some(MPEG4)] {
        let made = || decoder.map(|decoder| decoder());
        let (from_avi, from_mkv) =
            (play(&avi, true, made(), None), play(&copied, true, made(), None));
        assert!(from_avi.len() >= 22, "{}", from_avi.len());
        let times = |all: &[Shown]| all.iter().map(|one| one.pts).collect::<Vec<_>>();
        assert_eq!(times(&from_mkv), times(&from_avi));
        assert!(from_mkv.iter().zip(&from_avi).all(|(one, other)| one.data == other.data));
    }
}
