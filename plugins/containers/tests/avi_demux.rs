#![cfg(feature = "avi_demux")]
// A test's own fixtures and sockets, not an element.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use profluens_containers::avi::AviDemux;
use profluens_containers::avi::riff::{self, MoviWalker, StreamKind};
use profluens_core::batch::Inputs;
use profluens_core::buffer::BufferFlags;
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::format::{OfferDesc, Value};
use profluens_core::id::SinkPad;
use profluens_core_elements::io::FileSrc;

const TINY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/avi/tiny.avi");
const AC3: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/out/avi_mpeg4_ac3.avi");

#[allow(clippy::disallowed_methods)] // test setup reads the fixture directly
fn header_prefix(path: &str) -> Vec<u8> {
    use std::io::Read;
    let mut f = std::fs::File::open(path).expect("open fixture");
    let mut buf = vec![0u8; 1024 * 1024];
    let n = f.read(&mut buf).expect("read header");
    buf.truncate(n);
    buf
}

static SINK_OFFERS: [OfferDesc; 2] = [OfferDesc::any("bytes"), OfferDesc::any("mpeg4/asp")];
static SINK_PADS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &SINK_OFFERS }];
static SINK_DESC: ElementDesc = ElementDesc {
    name: "capturesink",
    sinks: &SINK_PADS,
    srcs: &[],
    props: &[],
    sched: SchedHint::Active, // its own group, so buffers cross a real ring
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: None,
    io: false,
    couplings: &[],
};

#[derive(Default)]
struct Capture {
    buffers: Vec<(usize, i64)>,
    /// HEADER buffers, how many media buffers came before each and its bytes.
    heads: Vec<(usize, Vec<u8>)>,
    total_bytes: u64,
    flushed_at: Option<usize>,
}

struct CaptureSink {
    cap: Arc<Mutex<Capture>>,
    pace: std::time::Duration,
}

impl CaptureSink {
    const IN: SinkPad = SinkPad(0);
}

impl Element for CaptureSink {
    fn desc(&self) -> &'static ElementDesc {
        &SINK_DESC
    }
    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let mut taken = 0;
        let mut cap = self.cap.lock().unwrap();
        while let Some(buf) = inputs.pop() {
            if buf.flags.contains(profluens_core::buffer::BufferFlags::HEADER) {
                let before = cap.buffers.len();
                cap.heads.push((before, buf.memory.data().to_vec()));
                continue;
            }
            let len = buf.memory.data().len();
            cap.total_bytes += len as u64;
            cap.buffers.push((len, buf.pts.nanos().map(|n| n as i64).unwrap_or(-1)));
            taken += 1;
        }
        drop(cap);
        std::thread::sleep(self.pace * taken);
        Ok(Flow::Ok)
    }
    fn event(&mut self, _ctx: &mut Ctx, event: &profluens_core::event::Event) -> Result<(), Error> {
        if matches!(event, profluens_core::event::Event::FlushStart) {
            let mut cap = self.cap.lock().unwrap();
            cap.flushed_at = Some(cap.buffers.len());
        }
        Ok(())
    }
}

fn run_demux() -> Vec<Arc<Mutex<Capture>>> {
    let mut p = profluens_reactor::pipeline();
    p.set_pool(1024 * 1024, 32);
    let header = header_prefix(TINY);
    let src = p.add(FileSrc::new(TINY));
    let demux = p.add(AviDemux::new(header));
    p.link(src.src(FileSrc::OUT), demux.sink(AviDemux::IN)).expect("src ! demux");

    let added = p.preroll().expect("preroll").srcs;
    let mut caps = Vec::new();
    for ap in &added {
        let cap = Arc::new(Mutex::new(Capture::default()));
        let sink = p.add(CaptureSink { cap: Arc::clone(&cap), pace: std::time::Duration::ZERO });
        p.link(ap.element.src(ap.pad), sink.sink(CaptureSink::IN)).expect("demux ! sink");
        caps.push(cap);
    }
    p.run().expect("run");
    caps
}

#[test]
fn after_a_seek_the_chunks_are_stamped_on_from_the_seeks_time() {
    use profluens_core::time::Timestamp;
    use std::time::{Duration, Instant};

    let mut p = profluens_reactor::pipeline();
    p.set_pool(1024 * 1024, 32);
    let src = p.add(FileSrc::new(TINY));
    let demux = p.add(AviDemux::new(header_prefix(TINY)));
    p.link(src.src(FileSrc::OUT), demux.sink(AviDemux::IN)).expect("src ! demux");
    let added = p.preroll().expect("preroll").srcs;
    let mut caps = Vec::new();
    for ap in &added {
        let cap = Arc::new(Mutex::new(Capture::default()));
        let sink = p.add(CaptureSink { cap: Arc::clone(&cap), pace: Duration::from_millis(5) });
        p.link(ap.element.src(ap.pad), sink.sink(CaptureSink::IN)).expect("demux ! sink");
        caps.push(cap);
    }
    let (seek, stop) = (p.control(), p.control());
    let run = std::thread::spawn(move || p.run());
    let wait = |what: &str, cond: &dyn Fn() -> bool| {
        let start = Instant::now();
        while !cond() {
            assert!(start.elapsed() < Duration::from_secs(10), "never {what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    wait("got going", &|| caps.iter().all(|c| c.lock().unwrap().buffers.len() >= 2));
    let to = Timestamp::from_secs(2);
    let _ = seek.seek_bytes(to, &[(profluens_core::command::ALL, 100_000, to)]);
    let behind = |c: &Arc<Mutex<Capture>>| {
        let c = c.lock().unwrap();
        c.flushed_at.and_then(|at| c.buffers.get(at).map(|b| b.1))
    };
    wait("put a chunk out behind the seek", &|| caps.iter().all(|c| behind(c).is_some()));
    stop.stop();
    let _ = run.join().expect("the run thread");
    for (pad, cap) in caps.iter().enumerate() {
        let first = behind(cap).expect("a chunk behind the seek");
        assert!((first - to.0 as i64).abs() <= 40_000_000, "pad {pad} resumed at {first} ns");
    }
    // the VOL again ahead of the first video chunk behind the seek
    let v = caps[0].lock().unwrap();
    let at = v.flushed_at.unwrap();
    assert!(v.heads.iter().any(|(before, _)| *before == at), "{:?} at {at}", v.heads);
}

/// XviD keeps the VOL in the first key chunk only, the demuxer sends it as a HEADER buffer ahead
/// of the video at each start, so a decoder opened behind a seek has its extradata.
#[test]
fn the_vol_goes_ahead_of_the_video_at_each_start() {
    let header = header_prefix(TINY);
    let movi = riff::probe_header(&header).unwrap().1.unwrap();
    let first = riff::first_chunk_of(&header[movi.movi_data_start as usize..], 0).unwrap();
    let vol = profluens_containers::avi::vol_prefix(first).unwrap();
    assert!(vol.starts_with(&[0, 0, 1, 0xB0]) && vol.len() < first.len(), "{vol:x?}");
    let caps = run_demux();
    let v = caps[0].lock().unwrap();
    assert_eq!(v.heads, [(0, vol.to_vec())], "the VOL once, ahead of the first chunk");
    let a = caps[1].lock().unwrap();
    assert!(a.heads.is_empty(), "audio carries no head");
    // a demuxer whose header stops at movi learns it from the chunk itself, or is given it
    let cut = header[..movi.movi_data_start as usize].to_vec();
    let d = AviDemux::new(cut.clone());
    drop(d);
    let given = AviDemux::new(cut).with_codec_head(0, vol.to_vec());
    drop(given);
}

#[test]
fn preroll_discovers_video_and_audio_pads() {
    let mut p = profluens_reactor::pipeline();
    let header = header_prefix(TINY);
    let src = p.add(FileSrc::new(TINY));
    let demux = p.add(AviDemux::new(header));
    p.link(src.src(FileSrc::OUT), demux.sink(AviDemux::IN)).expect("src ! demux");
    let added = p.preroll().expect("preroll").srcs;
    assert_eq!(added.len(), 2, "two src pads (video + audio)");
    assert_eq!(added[0].name, "src_stream0");
    assert_eq!(added[1].name, "src_stream1");
}

#[test]
fn demux_emits_every_chunk_with_correct_counts() {
    let (v_chunks, v_bytes, a_chunks, a_bytes) = parser_counts();
    assert_eq!(v_chunks, 75, "ffprobe reports 75 video frames");
    assert_eq!(a_chunks, 87, "ffprobe reports 87 audio frames");

    let caps = run_demux();
    assert_eq!(caps.len(), 2);
    let v = caps[0].lock().unwrap();
    let a = caps[1].lock().unwrap();
    assert_eq!(v.buffers.len(), v_chunks, "one output buffer per video chunk");
    assert_eq!(v.total_bytes, v_bytes, "no video bytes lost");
    assert_eq!(a.buffers.len(), a_chunks, "one output buffer per audio chunk");
    assert_eq!(a.total_bytes, a_bytes, "no audio bytes lost");
}

#[test]
fn video_pts_advances_monotonically_at_frame_rate() {
    let caps = run_demux();
    let v = caps[0].lock().unwrap();
    assert_eq!(v.buffers[0].1, 0, "first video frame at PTS 0");
    let mut prev = -1i64;
    for (i, &(_, pts)) in v.buffers.iter().enumerate() {
        assert!(pts >= 0, "video frame {i} carries a PTS");
        assert!(pts > prev, "video PTS strictly increasing at frame {i}");
        prev = pts;
    }
    let dt = v.buffers[1].1 - v.buffers[0].1;
    assert!((39_000_000..=41_000_000).contains(&dt), "≈40 ms between video frames, got {dt} ns");
}

#[test]
fn audio_pts_is_monotonic() {
    let caps = run_demux();
    let a = caps[1].lock().unwrap();
    let mut prev = -1i64;
    for (i, &(_, pts)) in a.buffers.iter().enumerate() {
        assert!(pts >= 0, "audio frame {i} carries a PTS");
        assert!(pts > prev || i == 0, "audio PTS non-decreasing at frame {i}");
        prev = pts;
    }
}

#[test]
fn seek_index_from_idx1_has_video_keyframes() {
    let header = header_prefix(TINY);
    let file_len = std::fs::metadata(TINY).unwrap().len();
    let (idx1_off, idx1_size) = find_idx1(TINY, file_len).expect("tiny.avi has an idx1");
    let payload = read_at(TINY, idx1_off + 8, idx1_size as usize);
    let si = profluens_containers::avi::build_seek_index(&header, &payload, file_len)
        .expect("build seek index");
    assert!(!si.entries.is_empty(), "at least one video keyframe indexed");
    assert_eq!(si.entries[0].time_ns, 0, "first keyframe at time 0");
    assert_eq!(si.file_len, Some(file_len));
    let mut prev_t = 0u64;
    for &profluens_core::pipeline::IndexEntry { time_ns: t, byte: b, .. } in &si.entries {
        assert!(t >= prev_t, "keyframe times ascend");
        assert!(b < file_len, "keyframe byte offset inside the file");
        prev_t = t;
    }
    let (_h, movi) = riff::probe_header(&header).unwrap();
    assert_eq!(si.entries[0].byte, movi.unwrap().movi_data_start, "frame 0 → movi data start");
}

#[test]
fn truncated_avi_does_not_panic() {
    #[allow(clippy::disallowed_methods)] // test setup reads the fixture directly
    let full = std::fs::read(TINY).unwrap();
    for cut in [0usize, 4, 12, 64, 256, 4096, full.len() / 2, full.len() - 1] {
        let _ = riff::probe_header(&full[..cut.min(full.len())]);
    }
    let mut w = MoviWalker::new();
    w.push(&full[full.len() / 3..]);
    let mut n = 0;
    while w.next_chunk().is_some() && n < 1_000_000 {
        n += 1;
    }
}

fn parser_counts() -> (usize, u64, usize, u64) {
    #[allow(clippy::disallowed_methods)] // test setup reads the fixture directly
    let full = std::fs::read(TINY).unwrap();
    let (avi, movi) = riff::probe_header(&full).expect("probe");
    let movi = movi.unwrap();
    let video_idx = avi.streams.iter().find(|s| matches!(s.kind, StreamKind::Video)).unwrap().index;
    let audio_idx = avi.streams.iter().find(|s| matches!(s.kind, StreamKind::Audio)).unwrap().index;
    let mut w = MoviWalker::new();
    w.push(&full[movi.movi_data_start as usize..]);
    let (mut vc, mut vb, mut ac, mut ab) = (0usize, 0u64, 0usize, 0u64);
    while let Some(c) = w.next_chunk() {
        if c.stream_index == video_idx {
            vc += 1;
            vb += c.data.len() as u64;
        } else if c.stream_index == audio_idx {
            ac += 1;
            ab += c.data.len() as u64;
        }
    }
    (vc, vb, ac, ab)
}

#[allow(clippy::disallowed_methods)] // test setup reads the fixture directly
fn read_at(path: &str, off: u64, len: usize) -> Vec<u8> {
    use std::os::unix::fs::FileExt;
    let f = std::fs::File::open(path).unwrap();
    let mut buf = vec![0u8; len];
    let n = f.read_at(&mut buf, off).unwrap();
    buf.truncate(n);
    buf
}

#[allow(clippy::disallowed_methods)] // test setup reads the fixture directly
fn find_idx1(path: &str, file_len: u64) -> Option<(u64, u32)> {
    use std::os::unix::fs::FileExt;
    let f = std::fs::File::open(path).ok()?;
    let window = (4 * 1024 * 1024).min(file_len) as usize;
    let start = file_len - window as u64;
    let mut buf = vec![0u8; window];
    let n = f.read_at(&mut buf, start).ok()?;
    buf.truncate(n);
    let mut found = None;
    let mut i = 0;
    while i + 8 <= buf.len() {
        if &buf[i..i + 4] == b"idx1" {
            let size = u32::from_le_bytes([buf[i + 4], buf[i + 5], buf[i + 6], buf[i + 7]]);
            let abs = start + i as u64;
            if abs + 8 + size as u64 <= file_len {
                found = Some((abs, size));
            }
        }
        i += 1;
    }
    found
}

fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = id.to_vec();
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(body);
    if body.len() % 2 == 1 {
        out.push(0);
    }
    out
}

fn list(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    chunk(b"LIST", &[kind.to_vec(), body.to_vec()].concat())
}

fn strh(
    kind: &[u8; 4],
    handler: &[u8; 4],
    scale: u32,
    rate: u32,
    length: u32,
    sample_size: u32,
) -> Vec<u8> {
    let mut body = vec![0u8; 56];
    body[0..4].copy_from_slice(kind);
    body[4..8].copy_from_slice(handler);
    body[20..24].copy_from_slice(&scale.to_le_bytes());
    body[24..28].copy_from_slice(&rate.to_le_bytes());
    body[32..36].copy_from_slice(&length.to_le_bytes());
    body[44..48].copy_from_slice(&sample_size.to_le_bytes());
    chunk(b"strh", &body)
}

fn ac3_frame(n: u8) -> Vec<u8> {
    let mut f = vec![0x0b, 0x77, 0, 0, 30, 8 << 3];
    f.resize(1792, n);
    f
}

fn byte_sliced_ac3_file(frames: u8) -> Vec<u8> {
    let mut avih = vec![0u8; 56];
    avih[0..4].copy_from_slice(&41_708u32.to_le_bytes());
    avih[16..20].copy_from_slice(&2u32.to_le_bytes());
    let mut bitmap = vec![0u8; 40];
    bitmap[0..4].copy_from_slice(&40u32.to_le_bytes());
    bitmap[4..8].copy_from_slice(&160i32.to_le_bytes());
    bitmap[8..12].copy_from_slice(&120i32.to_le_bytes());
    bitmap[16..20].copy_from_slice(b"XVID");
    let mut wave = 0x2000u16.to_le_bytes().to_vec();
    wave.extend_from_slice(&6u16.to_le_bytes());
    wave.extend_from_slice(&48_000u32.to_le_bytes());
    wave.extend_from_slice(&56_000u32.to_le_bytes());
    wave.extend_from_slice(&1u16.to_le_bytes());
    wave.extend_from_slice(&[0u8; 4]);
    let mut audio = Vec::new();
    for n in 0..frames {
        audio.extend_from_slice(&ac3_frame(n));
    }
    let slices: Vec<&[u8]> = audio.chunks(2333).collect();
    let hdrl = [
        chunk(b"avih", &avih),
        list(
            b"strl",
            &[
                strh(b"vids", b"XVID", 1001, 24_000, slices.len() as u32, 0),
                chunk(b"strf", &bitmap),
            ]
            .concat(),
        ),
        list(
            b"strl",
            &[strh(b"auds", &[0; 4], 1, 56_000, audio.len() as u32, 1), chunk(b"strf", &wave)]
                .concat(),
        ),
    ]
    .concat();
    let mut movi = Vec::new();
    for slice in &slices {
        movi.extend_from_slice(&chunk(b"00dc", &[0, 0, 1, 0xb6, 0x00, 7, 7, 7]));
        movi.extend_from_slice(&chunk(b"01wb", slice));
    }
    chunk(b"RIFF", &[b"AVI ".to_vec(), list(b"hdrl", &hdrl), list(b"movi", &movi)].concat())
}

#[test]
fn byte_sliced_ac3_chunks_come_out_as_frames_stamped_by_their_bytes() {
    let file = byte_sliced_ac3_file(20);
    let path = std::env::temp_dir().join(format!("pf-avi-sliced-{}.avi", std::process::id()));
    std::fs::write(&path, &file).expect("write");
    let path = path.to_string_lossy().into_owned();

    let mut p = profluens_reactor::pipeline();
    p.set_pool(1024 * 1024, 32);
    let src = p.add(FileSrc::new(&path));
    let demux = p.add(AviDemux::new(file.clone()));
    p.link(src.src(FileSrc::OUT), demux.sink(AviDemux::IN)).expect("src ! demux");
    let added = p.preroll().expect("preroll").srcs;
    let mut caps = Vec::new();
    for ap in &added {
        let cap = Arc::new(Mutex::new(Capture::default()));
        let sink = p.add(CaptureSink { cap: Arc::clone(&cap), pace: std::time::Duration::ZERO });
        p.link(ap.element.src(ap.pad), sink.sink(CaptureSink::IN)).expect("demux ! sink");
        caps.push(cap);
    }
    p.run().expect("run");
    let _ = std::fs::remove_file(&path);

    let audio = caps[1].lock().unwrap();
    let lens: Vec<usize> = audio.buffers.iter().map(|b| b.0).collect();
    assert!(lens.len() >= 19, "whole frames, not slices, got {lens:?}");
    assert!(lens.iter().all(|&n| n == 1792), "{lens:?}");
    let pts: Vec<i64> = audio.buffers.iter().map(|b| b.1).collect();
    // a byte is 17857.14 ns, rounded down per tick the frames would drift 256 ns each
    let want: Vec<i64> = (0..pts.len() as i64).map(|k| k * 32_000_000).collect();
    assert_eq!(pts, want, "a frame is 32 ms of bytes");
    assert_eq!(audio.total_bytes, lens.len() as u64 * 1792);
}

static DIGEST_OFFERS: [OfferDesc; 1] = [OfferDesc::wildcard()];
static DIGEST_PADS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &DIGEST_OFFERS }];
static DIGEST_DESC: ElementDesc = ElementDesc {
    name: "digestsink",
    sinks: &DIGEST_PADS,
    srcs: &[],
    props: &[],
    sched: SchedHint::Active,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: None,
    io: false,
    couplings: &[],
};

/// Buffers seen and an FNV-1a digest over each one's length, pts, flags and bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Digest(usize, u64);

impl Digest {
    fn buffer(&mut self, data: &[u8], pts: u64, flags: BufferFlags) {
        self.0 += 1;
        self.eat(&(data.len() as u64).to_le_bytes());
        self.eat(&pts.to_le_bytes());
        self.eat(&flags.0.to_le_bytes());
        self.eat(data);
    }

    fn eat(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.1 = (self.1 ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3);
        }
    }
}

struct DigestSink(Arc<Mutex<Digest>>, Duration);

impl Element for DigestSink {
    fn desc(&self) -> &'static ElementDesc {
        &DIGEST_DESC
    }
    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let mut taken = 0;
        let mut d = self.0.lock().unwrap();
        while let Some(b) = inputs.pop() {
            d.buffer(b.memory.data(), b.pts.0, b.flags);
            taken += 1;
        }
        drop(d);
        std::thread::sleep(self.1 * taken);
        Ok(Flow::Ok)
    }
}

fn digests(path: &str, header: Vec<u8>, slots: u32, pace: Duration) -> Vec<Digest> {
    let mut p = profluens_reactor::pipeline();
    p.set_pool(256 << 10, slots);
    let src = p.add(FileSrc::new(path));
    let demux = p.add(AviDemux::new(header));
    p.link(src.src(FileSrc::OUT), demux.sink(AviDemux::IN)).expect("src ! demux");
    let added = p.preroll().expect("preroll").srcs;
    let mut caps = Vec::new();
    for ap in &added {
        let cap = Arc::new(Mutex::new(Digest(0, 0xcbf2_9ce4_8422_2325)));
        let sink = p.add(DigestSink(Arc::clone(&cap), pace));
        p.link(ap.element.src(ap.pad), sink.sink(SinkPad(0))).expect("demux ! sink");
        caps.push(cap);
    }
    p.run().expect("run");
    caps.iter().map(|c| *c.lock().unwrap()).collect()
}

/// The byte-sliced AC-3 file written where `FileSrc` reads it.
fn sliced_file(frames: u8) -> (String, Vec<u8>) {
    let file = byte_sliced_ac3_file(frames);
    let name = format!("pf-avi-digest-{frames}-{}.avi", std::process::id());
    let path = std::env::temp_dir().join(name);
    std::fs::write(&path, &file).expect("write");
    (path.to_string_lossy().into_owned(), file)
}

/// The generated file's pictures and AC-3 frames as its chunks hold them, whichever ffmpeg made it.
/// 25 pictures a second, the B-VOPs shown ahead of the picture stored before them, and AC-3 frames
/// of 1536 samples at 48 kHz.
fn ac3_digests(file: &[u8]) -> [Digest; 2] {
    const B_VOP: u8 = 2;
    let word = |at: usize| u32::from_le_bytes(file[at..at + 4].try_into().unwrap()) as usize;
    let mut at = file.windows(4).position(|tag| tag == b"movi").expect("a movi") + 4;
    let (mut pictures, mut sound) = (Vec::new(), Vec::new());
    while let Some(tag @ (b"00dc" | b"01wb")) = file.get(at..at + 4).and_then(|t| t.as_array()) {
        let data = &file[at + 8..at + 8 + word(at + 4)];
        match tag {
            b"00dc" => pictures.push(data),
            _ => sound.extend_from_slice(data),
        }
        at += 8 + data.len().next_multiple_of(2);
    }
    let vop_at =
        |data: &[u8]| data.windows(4).position(|code| code == [0, 0, 1, 0xB6]).expect("a VOP");
    let kind = |vop: &[u8]| vop[vop_at(vop) + 4] >> 6;
    let mut shown = vec![0u64; pictures.len()];
    let (mut next, mut held) = (0, None);
    for (nth, vop) in pictures.iter().enumerate() {
        let out = if kind(vop) == B_VOP { Some(nth) } else { held.replace(nth) };
        if let Some(out) = out {
            shown[out] = next;
            next += 1;
        }
    }
    shown[held.expect("a picture")] = next;
    let mut out = [Digest(0, 0xcbf2_9ce4_8422_2325); 2];
    // the headers ahead of the first VOP go out alone first
    let headers = vop_at(pictures[0]);
    out[0].buffer(&pictures[0][..headers], 0, BufferFlags::HEADER);
    for (vop, nth) in pictures.iter().zip(shown) {
        let flags = if kind(vop) == 0 { BufferFlags::KEYFRAME } else { BufferFlags::empty() };
        out[0].buffer(vop, nth * 40_000_000, flags);
    }
    // 96 kbit/s, frames of 384 bytes
    for (nth, frame) in sound.chunks(384).enumerate() {
        out[1].buffer(frame, nth as u64 * 32_000_000, BufferFlags::empty());
    }
    out
}

/// Every buffer as it came out before chunks went straight from the walker into the pool.
#[test]
fn the_buffers_put_out_are_unchanged() {
    let tiny = digests(TINY, std::fs::read(TINY).expect("fixture"), 32, Duration::ZERO);
    let (path, file) = sliced_file(20);
    let sliced = digests(&path, file, 32, Duration::ZERO);
    let _ = std::fs::remove_file(&path);
    // the audio stamped by its tick count scaled at once, no longer a rounded down tick apart
    assert_eq!(tiny, [Digest(76, 0x9ed7_62e7_0068_f03b), Digest(87, 0xf22f_93a9_edcb_673d)]);
    assert_eq!(sliced, [Digest(16, 0x206c_768b_dea6_55a8), Digest(20, 0xdfe8_7a79_3d12_bc05)]);
    if let Ok(file) = std::fs::read(AC3) {
        let ac3 = digests(AC3, file[..64 << 10].to_vec(), 32, Duration::ZERO);
        assert_eq!(ac3, ac3_digests(&file));
    } else if std::env::var_os("CI").is_some() {
        panic!("CI is set but generated fixture {AC3} is missing (run cargo xtask fixtures)");
    }
}

#[test]
fn a_pool_that_runs_dry_puts_out_the_same_buffers() {
    let header = std::fs::read(TINY).expect("fixture");
    let want = digests(TINY, header.clone(), 32, Duration::ZERO);
    let (path, file) = sliced_file(21);
    let framed = digests(&path, file.clone(), 32, Duration::ZERO);
    for slots in [2, 3, 5] {
        let pace = Duration::from_micros(300);
        assert_eq!(digests(TINY, header.clone(), slots, pace), want, "{slots} slots");
        assert_eq!(digests(&path, file.clone(), slots, pace), framed, "framed, {slots} slots");
    }
    let _ = std::fs::remove_file(&path);
}

static ANY_OFFERS: [OfferDesc; 1] = [OfferDesc::wildcard()];
static ANY_PADS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &ANY_OFFERS }];
static ANY_DESC: ElementDesc = ElementDesc {
    name: "stampsink",
    sinks: &ANY_PADS,
    srcs: &[],
    props: &[],
    sched: SchedHint::Active,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: None,
    io: false,
    couplings: &[],
};

const SIZES: [&str; 4] = ["rate", "channels", "width", "height"];

/// Every media buffer's pts and the [`SIZES`] the format states.
#[derive(Default)]
struct Read {
    stamps: Vec<i64>,
    sizes: [Option<i64>; 4],
}

struct StampSink(Arc<Mutex<Read>>);

impl Element for StampSink {
    fn desc(&self) -> &'static ElementDesc {
        &ANY_DESC
    }
    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let Read { stamps, sizes } = &mut *self.0.lock().unwrap();
        if let Some(fixed) = ctx.negotiated_sink(SinkPad(0)) {
            *sizes =
                SIZES.map(|name| match ctx.field_id(name).and_then(|field| fixed.get(field)) {
                    Some(Value::Int(size)) => Some(size),
                    _ => None,
                });
        }
        while let Some(buf) = inputs.pop() {
            if !buf.flags.contains(profluens_core::buffer::BufferFlags::HEADER) {
                stamps.push(buf.pts.nanos().map_or(-1, |n| n as i64));
            }
        }
        Ok(Flow::Ok)
    }
}

/// What each pad put out of the file `data`, read whole.
fn read(name: &str, data: &[u8]) -> Vec<Read> {
    let path = std::env::temp_dir().join(format!("pf-avi-{name}-{}.avi", std::process::id()));
    std::fs::write(&path, data).expect("write");
    let path = path.to_string_lossy().into_owned();
    let mut p = profluens_reactor::pipeline();
    p.set_pool(1 << 20, 16);
    let src = p.add(FileSrc::new(&path));
    let demux = p.add(AviDemux::new(data[..data.len().min(4096)].to_vec()));
    p.link(src.src(FileSrc::OUT), demux.sink(AviDemux::IN)).expect("src ! demux");
    let added = p.preroll().expect("preroll").srcs;
    let mut all = Vec::new();
    for ap in &added {
        let got = Arc::new(Mutex::new(Read::default()));
        let sink = p.add(StampSink(Arc::clone(&got)));
        p.link(ap.element.src(ap.pad), sink.sink(SinkPad(0))).expect("demux ! sink");
        all.push(got);
    }
    p.run().expect("run");
    let _ = std::fs::remove_file(&path);
    all.iter().map(|got| std::mem::take(&mut *got.lock().unwrap())).collect()
}

fn stamps(name: &str, data: &[u8]) -> Vec<Vec<i64>> {
    read(name, data).into_iter().map(|got| got.stamps).collect()
}

/// A file of 8 bit mono PCM at `rate`, a sample a tick, its `dwStart` `start`, in `chunks`
/// chunks of `chunk_len` samples, behind 25 fps video chunks of the sizes in `frames`.
fn pcm_file(rate: u32, start: u32, chunks: usize, chunk_len: usize, frames: &[usize]) -> Vec<u8> {
    let mut bitmap = vec![0u8; 40];
    bitmap[0..4].copy_from_slice(&40u32.to_le_bytes());
    bitmap[4..8].copy_from_slice(&16i32.to_le_bytes());
    bitmap[8..12].copy_from_slice(&16i32.to_le_bytes());
    bitmap[16..20].copy_from_slice(b"XVID");
    let mut wave = 1u16.to_le_bytes().to_vec();
    wave.extend_from_slice(&1u16.to_le_bytes());
    wave.extend_from_slice(&rate.to_le_bytes());
    wave.extend_from_slice(&rate.to_le_bytes());
    wave.extend_from_slice(&1u16.to_le_bytes());
    wave.extend_from_slice(&8u16.to_le_bytes());
    wave.extend_from_slice(&0u16.to_le_bytes());
    let mut astrh = strh(b"auds", &[0; 4], 1, rate, (chunks * chunk_len) as u32, 1);
    astrh[8 + 28..8 + 32].copy_from_slice(&start.to_le_bytes());
    let hdrl = [
        chunk(b"avih", &[0u8; 56]),
        list(
            b"strl",
            &[strh(b"vids", b"XVID", 1, 25, frames.len() as u32, 0), chunk(b"strf", &bitmap)]
                .concat(),
        ),
        list(b"strl", &[astrh, chunk(b"strf", &wave)].concat()),
    ]
    .concat();
    let mut movi = Vec::new();
    for &n in frames {
        movi.extend_from_slice(&chunk(b"00dc", &vec![7; n]));
    }
    for k in 0..chunks {
        movi.extend_from_slice(&chunk(b"01wb", &vec![k as u8; chunk_len]));
    }
    chunk(b"RIFF", &[b"AVI ".to_vec(), list(b"hdrl", &hdrl), list(b"movi", &movi)].concat())
}

/// A tick of 44.1 kHz is 22675.74 ns, rounded down it would put an hour 117 ms early. Stamps
/// are the tick count scaled at once.
#[test]
fn long_tick_counts_are_stamped_without_drift() {
    let got = stamps("drift", &pcm_file(44_100, 0, 4, 1_000_000, &[8]));
    let want: Vec<i64> = (0..4).map(|k| k * 1_000_000 * 1_000_000_000 / 44_100).collect();
    assert_eq!(got[1], want);
    assert_eq!(want[3], 68_027_210_884, "0.7 s later than a rounded down tick puts it");
}

/// A sink that names no field, as in a remux, still gets the sizes of the header.
#[test]
fn a_coded_streams_sizes_reach_a_sink_that_names_none_of_them() {
    let got = read("sizes", &byte_sliced_ac3_file(20));
    assert_eq!(got[0].sizes, [None, None, Some(160), Some(120)]);
    assert_eq!(got[1].sizes, [Some(48_000), Some(6), None, None]);
}

/// H.264 has its parameter sets in the `strf`, in the first chunk alone or in the head an opener
/// gives, and wherever they are they lead the video.
#[test]
fn the_parameter_sets_go_ahead_of_the_video_from_wherever_they_are() {
    let sets = [&[0, 0, 0, 1, 0x67, 0x42, 0xC0, 0x0A][..], &[0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80]];
    let sets = sets.concat();
    let picture = [0, 0, 1, 0x65, 0x88, 0x84, 0x20, 0x20];
    let file = |extra: &[u8], first: &[u8]| {
        let mut bitmap = vec![0u8; 40];
        bitmap[0] = 40 + extra.len() as u8;
        bitmap[16..20].copy_from_slice(b"H264");
        bitmap.extend_from_slice(extra);
        let head = [strh(b"vids", b"H264", 1, 25, 2, 0), chunk(b"strf", &bitmap)].concat();
        let hdrl = [chunk(b"avih", &[0; 56]), list(b"strl", &head)].concat();
        let movi = [chunk(b"00dc", &[first, &picture].concat()), chunk(b"00dc", &picture)];
        let lists = [b"AVI ".to_vec(), list(b"hdrl", &hdrl), list(b"movi", &movi.concat())];
        chunk(b"RIFF", &lists.concat())
    };
    let none: &[u8] = &[];
    for (name, strf, first, given) in [
        ("strf", &sets[..], none, none),
        ("chunk", none, &sets[..], none),
        ("given", none, none, &sets[..]),
        ("nowhere", none, none, none),
    ] {
        let data = file(strf, first);
        let movi = riff::probe_header(&data).unwrap().1.unwrap().movi_data_start as usize;
        // what the header reaches of the movi tells nothing here
        let demux = AviDemux::new(data[..movi].to_vec()).with_codec_head(0, given.to_vec());
        let path =
            format!("{}/sets_{name}_{}.avi", env!("CARGO_TARGET_TMPDIR"), std::process::id());
        std::fs::write(&path, &data).unwrap();
        let mut pipeline = profluens_reactor::pipeline();
        pipeline.set_pool(1024 * 1024, 32);
        let src = pipeline.add(FileSrc::new(&path));
        let demux = pipeline.add(demux);
        pipeline.link(src.src(FileSrc::OUT), demux.sink(AviDemux::IN)).expect("src ! demux");
        let pad = pipeline.preroll().expect("preroll").srcs.remove(0);
        let cap = Arc::new(Mutex::new(Capture::default()));
        let sink =
            pipeline.add(CaptureSink { cap: Arc::clone(&cap), pace: std::time::Duration::ZERO });
        pipeline.link(pad.element.src(pad.pad), sink.sink(CaptureSink::IN)).expect("demux ! sink");
        pipeline.run().expect("run");
        let _ = std::fs::remove_file(&path);
        let cap = cap.lock().unwrap();
        let want: Vec<_> = (name != "nowhere").then(|| (0, sets.clone())).into_iter().collect();
        assert_eq!(cap.heads, want, "{name}");
        assert_eq!(cap.buffers.len(), 2, "{name}");
    }
}

/// `dwStart` delays a stream by its ticks, the duration counts them.
#[test]
fn a_streams_start_offsets_its_stamps() {
    let file = pcm_file(8_000, 4_000, 2, 800, &[8, 8, 8]);
    let got = stamps("start", &file);
    assert_eq!(got[0], [0, 40_000_000, 80_000_000], "the video starts at once");
    assert_eq!(got[1], [500_000_000, 600_000_000], "the audio half a second in");
    let (header, _) = riff::probe_header(&file).expect("probe");
    assert_eq!((header.streams[1].start, header.duration_ns()), (4_000, Some(700_000_000)));
}

/// An empty chunk of a stream without a sample size is a dropped frame, it takes its tick.
#[test]
fn an_empty_video_chunk_takes_its_frame_time() {
    let got = stamps("dropped", &pcm_file(8_000, 0, 1, 80, &[8, 0, 0, 8]));
    assert_eq!(got[0], [0, 120_000_000], "two frames dropped between");
}
