//! MP4 seek, each track restarting at its own point. The handmade movie is 4 s of `vp09` at 25 fps
//! beside 48 kHz AAC, audio chunks first and 213 ms long, so a time's audio lies ahead of its
//! video.

#![cfg(feature = "mp4_demux")]
// Tests own their fixtures and staging `Vec`s.
#![allow(clippy::disallowed_methods)]

use std::sync::{Arc, Mutex};

use profluens_containers::mp4::{Mp4Demux, Mp4Reader, Restart};
use profluens_core::batch::Inputs;
use profluens_core::buffer::BufferFlags;
use profluens_core::command::{Control, Target};
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::format::OfferDesc;
use profluens_core::id::{ElementId, SinkPad, SrcPad};
use profluens_core::pipeline::{IndexEntry, Pipeline};
use profluens_core::time::Timestamp;

static SRC_OFFERS: [OfferDesc; 1] = [OfferDesc::any("bytes")];
static SRC_PADS: [PadDesc; 1] = [PadDesc { name: "src", offers: &SRC_OFFERS }];
static SRC_DESC: ElementDesc = ElementDesc {
    name: "seeksrc",
    sinks: &[],
    srcs: &SRC_PADS,
    props: &[],
    sched: SchedHint::Active,
    inputs: InputPolicy::None,
    latency: LatencyDesc::NONE,
    make_default: None,
    io: false,
    couplings: &[],
};

#[derive(Clone, Copy)]
enum Jump {
    Nowhere { to_time: Timestamp },
    To { to_time: Timestamp, to_byte: u64, at: Timestamp },
    Each { to_time: Timestamp, to_byte: u64, video_from: Timestamp },
}

struct SeekSrc {
    data: Vec<u8>,
    pos: usize,
    seek: Arc<Control>,
    jump: Jump,
    sought: bool,
    ids: Arc<Mutex<(ElementId, ElementId)>>,
}

impl SeekSrc {
    const OUT: SrcPad = SrcPad(0);
}

impl Element for SeekSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC_DESC
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        if self.pos >= self.data.len() && !self.sought {
            self.sought = true;
            match self.jump {
                Jump::Nowhere { to_time } => {
                    let _ = self.seek.seek_bytes(to_time, &[]);
                }
                Jump::To { to_time, to_byte, at } => {
                    let _ = self
                        .seek
                        .seek_bytes(to_time, &[(profluens_core::command::ALL, to_byte, at)]);
                }
                Jump::Each { to_time, to_byte, video_from } => {
                    let (source, demux) = *self.ids.lock().unwrap();
                    let targets: [Target; 2] =
                        [(source, to_byte, video_from), (demux, to_byte, video_from)];
                    let _ = self.seek.seek_bytes(to_time, &targets);
                }
            }
            return Ok(Flow::Ok);
        }
        if self.pos >= self.data.len() {
            return Ok(Flow::Eos);
        }
        let Some(mut buf) = ctx.try_alloc() else {
            return Ok(Flow::Ok);
        };
        let n = 512.min(buf.memory.capacity()).min(self.data.len() - self.pos);
        buf.memory.as_mut_full()[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        buf.memory.set_len(n);
        ctx.out(Self::OUT).push(buf);
        self.pos += n;
        Ok(Flow::Ok)
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if matches!(event, Event::FlushStart) {
            self.pos = ctx.seek_target().map_or(0, |target| target.to_byte as usize);
        }
        Ok(())
    }
}

static SINK_OFFERS: [OfferDesc; 1] = [OfferDesc::any("bytes")];
static SINK_PADS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &SINK_OFFERS }];
static SINK_DESC: ElementDesc = ElementDesc {
    name: "recsink",
    sinks: &SINK_PADS,
    srcs: &[],
    props: &[],
    sched: SchedHint::Active,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: None,
    io: false,
    couplings: &[],
};

#[derive(Clone, PartialEq, Eq, Debug)]
struct Out {
    bytes: Vec<u8>,
    pts: Option<u64>,
    key: bool,
}

#[derive(Default)]
struct Recorded {
    bufs: Vec<Out>,
    flushes: Vec<usize>,
}

impl Recorded {
    fn behind(&self) -> &[Out] {
        assert_eq!(self.flushes.len(), 1, "one seek and one flush");
        &self.bufs[self.flushes[0]..]
    }
}

struct RecSink {
    rec: Arc<Mutex<Recorded>>,
}

impl RecSink {
    const IN: SinkPad = SinkPad(0);
}

impl Element for RecSink {
    fn desc(&self) -> &'static ElementDesc {
        &SINK_DESC
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let mut rec = self.rec.lock().unwrap();
        while let Some(buf) = inputs.pop() {
            let key = buf.flags.contains(BufferFlags::KEYFRAME);
            rec.bufs.push(Out { bytes: buf.memory.data().to_vec(), pts: buf.pts.nanos(), key });
        }
        Ok(Flow::Ok)
    }

    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if matches!(event, Event::FlushStart) {
            let mut rec = self.rec.lock().unwrap();
            let at = rec.bufs.len();
            rec.flushes.push(at);
        }
        Ok(())
    }
}

fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = ((8 + body.len()) as u32).to_be_bytes().to_vec();
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    out
}

fn full(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut payload = vec![0u8; 4];
    payload.extend_from_slice(body);
    boxed(kind, &payload)
}

fn be32(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_be_bytes()).collect()
}

const PICTURES: u32 = 100;
const PACKETS: u32 = 200;
const GOP: u32 = 25;
const CHUNKS: u32 = 20;
const SAMPLE: usize = 8;
const ASC: [u8; 2] = [0x11, 0x90];

fn sample(track: u8, n: u32) -> Vec<u8> {
    let mut bytes = vec![track];
    bytes.extend(n.to_be_bytes());
    bytes.resize(SAMPLE, 0);
    bytes
}

fn picture_ns(n: u32) -> u64 {
    u64::from(n) * 40_000_000
}

fn packet_ns(n: u32) -> u64 {
    u64::from(n) * 1024 * 1_000_000_000 / 48_000
}

fn movie() -> (Vec<u8>, Vec<u8>) {
    let ftyp = boxed(b"ftyp", b"isom\0\0\0\0isom");
    let tkhd = |id: u32, dims: [u32; 2]| {
        let mut body = vec![0u8; 8];
        body.extend(be32(&[id, 0, 0]));
        body.extend([0u8; 52]);
        body.extend(be32(&[dims[0] << 16, dims[1] << 16]));
        full(b"tkhd", &body)
    };
    let mdhd = |timescale: u32, duration: u32| {
        let mut body = vec![0u8; 8];
        body.extend(be32(&[timescale, duration, 0]));
        full(b"mdhd", &body)
    };
    let mut vp09 = vec![0u8; 78];
    vp09[7] = 1;
    vp09[24..28].copy_from_slice(&[0, 64, 0, 48]);
    let mut mp4a = vec![0u8; 28];
    mp4a[7] = 1;
    mp4a[16..18].copy_from_slice(&[0, 2]);
    mp4a[24..26].copy_from_slice(&48_000u16.to_be_bytes());
    let mut esds = vec![0x03, 22, 0, 1, 0, 0x04, 17, 0x40];
    esds.extend([0u8; 12]);
    esds.extend([0x05, 2]);
    esds.extend(ASC);
    mp4a.extend(full(b"esds", &esds));

    let stbl = |entry: Vec<u8>, count: u32, delta: u32, offsets: &[u32], sync: Option<Vec<u32>>| {
        let mut stsd = be32(&[1]);
        stsd.extend(entry);
        let mut stco = be32(&[offsets.len() as u32]);
        stco.extend(be32(offsets));
        let mut stbl = full(b"stsd", &stsd);
        stbl.extend(full(b"stts", &be32(&[1, count, delta])));
        stbl.extend(full(b"stsz", &be32(&[SAMPLE as u32, count])));
        stbl.extend(full(b"stsc", &be32(&[1, 1, count / CHUNKS, 1])));
        stbl.extend(full(b"stco", &stco));
        if let Some(sync) = sync {
            let mut stss = be32(&[sync.len() as u32]);
            stss.extend(be32(&sync));
            stbl.extend(full(b"stss", &stss));
        }
        stbl
    };
    let trak = |tkhd: Vec<u8>, mdhd: Vec<u8>, stbl: Vec<u8>| {
        let mdia = boxed(b"mdia", &[mdhd, boxed(b"minf", &boxed(b"stbl", &stbl))].concat());
        boxed(b"trak", &[tkhd, mdia].concat())
    };
    let head = |video_at: &[u32], audio_at: &[u32]| {
        let sync = (0..PICTURES / GOP).map(|gop| gop * GOP + 1).collect();
        let video = stbl(boxed(b"vp09", &vp09), PICTURES, 40, video_at, Some(sync));
        let audio = stbl(boxed(b"mp4a", &mp4a), PACKETS, 1024, audio_at, None);
        let moov = boxed(
            b"moov",
            &[
                trak(tkhd(1, [64, 48]), mdhd(1_000, PICTURES * 40), video),
                trak(tkhd(2, [0, 0]), mdhd(48_000, PACKETS * 1024), audio),
            ]
            .concat(),
        );
        [ftyp.clone(), moov].concat()
    };
    let zeros = vec![0u32; CHUNKS as usize];
    let data = head(&zeros, &zeros).len() as u32 + 8;
    let (per_video, per_audio) = (PICTURES / CHUNKS, PACKETS / CHUNKS);
    let stride = (per_video + per_audio) * SAMPLE as u32;
    let audio_at: Vec<u32> = (0..CHUNKS).map(|chunk| data + chunk * stride).collect();
    let video_at: Vec<u32> = audio_at.iter().map(|at| at + per_audio * SAMPLE as u32).collect();
    let head = head(&video_at, &audio_at);
    let mut body = Vec::new();
    for chunk in 0..CHUNKS {
        (0..per_audio).for_each(|n| body.extend(sample(b'A', chunk * per_audio + n)));
        (0..per_video).for_each(|n| body.extend(sample(b'V', chunk * per_video + n)));
    }
    let file = [head.clone(), boxed(b"mdat", &body)].concat();
    (file, head)
}

fn picture_at(file_head: &[u8], n: u32) -> u64 {
    let (chunk, within) = (n / 5, n % 5);
    file_head.len() as u64 + 8 + u64::from(chunk * 15 + 10 + within) * SAMPLE as u64
}

fn packet_at(file_head: &[u8], n: u32) -> u64 {
    let (chunk, within) = (n / 10, n % 10);
    file_head.len() as u64 + 8 + u64::from(chunk * 15 + within) * SAMPLE as u64
}

fn run_file(file: Vec<u8>, head: Vec<u8>, jump: Jump) -> Vec<Recorded> {
    let mut p = Pipeline::new();
    let seek = p.control();
    let ids = Arc::new(Mutex::new((ElementId(0), ElementId(0))));
    let src =
        p.add(SeekSrc { data: file, pos: 0, seek, jump, sought: false, ids: Arc::clone(&ids) });
    let demux = p.add(Mp4Demux::new(head));
    *ids.lock().unwrap() = (src, demux);
    p.link(src.src(SeekSrc::OUT), demux.sink(Mp4Demux::IN)).expect("src -> demux");
    let pads = p.preroll().expect("preroll").srcs;
    assert_eq!(pads.len(), 2, "a video and an audio track");
    let mut recs = Vec::new();
    for pad in &pads {
        let rec = Arc::new(Mutex::new(Recorded::default()));
        let sink = p.add(RecSink { rec: Arc::clone(&rec) });
        p.link(pad.element.src(pad.pad), sink.sink(RecSink::IN)).expect("pad -> sink");
        recs.push(rec);
    }
    p.run().expect("the run ends cleanly");
    recs.iter().map(|rec| std::mem::take(&mut *rec.lock().unwrap())).collect()
}

fn run(jump: Jump) -> (Vec<Out>, Vec<Out>) {
    let (file, head) = movie();
    let pads = run_file(file, head, jump);
    (pads[0].behind().to_vec(), pads[1].behind().to_vec())
}

fn pictures(first: u32) -> Vec<Out> {
    (first..PICTURES)
        .map(|n| Out { bytes: sample(b'V', n), pts: Some(picture_ns(n)), key: n % GOP == 0 })
        .collect()
}

fn packets(first: u32) -> Vec<Out> {
    let head = Out { bytes: ASC.to_vec(), pts: Some(packet_ns(first)), key: false };
    let packet = |n| Out { bytes: sample(b'A', n), pts: Some(packet_ns(n)), key: true };
    std::iter::once(head).chain((first..PACKETS).map(packet)).collect()
}

const MS: fn(u64) -> Timestamp = Timestamp::from_millis;

#[test]
fn the_movie_resolves_as_laid_out() {
    let (file, head) = movie();
    let reader = Mp4Reader::new(&head).expect("resolves");
    assert_eq!(reader.tracks().len(), 2);
    assert_eq!(reader.tracks()[1].family(), "aac");
    assert_eq!(reader.samples().len(), (PICTURES + PACKETS) as usize);
    for s in reader.samples() {
        let at = s.offset() as usize;
        let n = u32::from_be_bytes(file[at + 1..at + 5].try_into().unwrap());
        let (letter, want) = if s.track_index() == 0 {
            (b'V', picture_at(&head, n))
        } else {
            (b'A', packet_at(&head, n))
        };
        assert_eq!(
            (file[at], s.offset()),
            (letter, want),
            "sample {n} of track {}",
            s.track_index()
        );
        assert_eq!(s.sync(), s.track_index() == 1 || n % GOP == 0);
    }
}

#[test]
fn a_seek_that_names_no_byte_starts_the_file_over() {
    let (file, head) = movie();
    let pads = run_file(file, head, Jump::Nowhere { to_time: MS(300) });
    assert_eq!(pads[0].behind(), pictures(0));
    assert_eq!(pads[1].behind(), packets(0));
    for (track, rec) in pads.iter().enumerate() {
        let (before, behind) = rec.bufs.split_at(rec.flushes[0]);
        assert!(behind.starts_with(before), "track {track} plays from its first sample again");
    }
}

#[test]
fn an_ffmpeg_file_starts_over_too() {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mp4/tiny_av.mp4");
    let file = std::fs::read(&path).expect("the fixture");
    let mut at = 0usize;
    while at + 8 <= file.len() && &file[at + 4..at + 8] != b"mdat" {
        let size =
            u32::from_be_bytes([file[at], file[at + 1], file[at + 2], file[at + 3]]) as usize;
        at += size.max(8);
    }
    let head = file[..at.min(file.len())].to_vec();
    let pads = run_file(file, head, Jump::Nowhere { to_time: MS(300) });
    for (track, rec) in pads.iter().enumerate() {
        let (before, behind) = rec.bufs.split_at(rec.flushes[0]);
        assert!(
            behind.len() > 4,
            "track {track} put out {} buffers behind the flush",
            behind.len()
        );
        assert!(behind.starts_with(before), "track {track} plays from its first sample again");
    }
}

#[test]
fn each_track_restarts_at_its_own_sample() {
    let (_, head) = movie();
    let tables = Mp4Reader::new(&head).expect("resolves").tables();
    let restart = tables.restart(2_500_000_000, 2_000_000_000, &|_| true);
    assert_eq!(restart, Restart { to_byte: picture_at(&head, 50), at_ns: 2_000_000_000 });
    assert!(
        packet_at(&head, 110) > restart.to_byte && packet_at(&head, 110) < packet_at(&head, 116)
    );
    let (video, audio) =
        run(Jump::Each { to_time: MS(2_500), to_byte: restart.to_byte, video_from: MS(2_000) });
    assert_eq!(video, pictures(50));
    assert_eq!(audio, packets(116));
}

#[test]
fn a_target_on_the_sync_sample_restarts_the_file_ahead_of_it_for_the_audio() {
    let (_, head) = movie();
    let tables = Mp4Reader::new(&head).expect("resolves").tables();
    let restart = tables.restart(2_000_000_000, 2_000_000_000, &|_| true);
    // 2000 ms less 21.33 ms is 1978.67 ms, and packet 92 is stamped 1962.67 ms.
    assert_eq!(restart, Restart { to_byte: packet_at(&head, 92), at_ns: packet_ns(92) });
    assert!(
        picture_at(&head, 45) > restart.to_byte && picture_at(&head, 45) < picture_at(&head, 50)
    );
    let (video, audio) =
        run(Jump::Each { to_time: MS(2_000), to_byte: restart.to_byte, video_from: MS(2_000) });
    assert_eq!(video, pictures(50));
    assert_eq!(audio, packets(92));
}

#[test]
fn a_time_inside_a_gop_names_its_sync_sample() {
    let (_, head) = movie();
    let tables = Mp4Reader::new(&head).expect("resolves").tables();
    let restart = tables.restart(1_000_000_000, 1_990_000_000, &|_| true);
    let (video, audio) =
        run(Jump::Each { to_time: MS(1_000), to_byte: restart.to_byte, video_from: MS(1_990) });
    assert_eq!(video, pictures(25), "the sync sample at one second, the last at or before 1.99 s");
    // 1000 ms less 21.33 ms is 978.67 ms, and packet 45 is stamped 960 ms.
    assert_eq!(audio, packets(45));
}

#[test]
fn a_source_restarted_at_the_sync_sample_starts_audio_at_the_first_packet_read() {
    let (_, head) = movie();
    let to_byte = picture_at(&head, 50);
    let (video, audio) = run(Jump::To { to_time: MS(2_000), to_byte, at: MS(2_000) });
    assert_eq!(video, pictures(50));
    assert_eq!(audio, packets(110));
}

#[test]
fn a_byte_inside_a_sample_starts_each_track_at_its_next() {
    let (_, head) = movie();
    let to_byte = picture_at(&head, 50) + 3;
    let (video, audio) = run(Jump::To { to_time: MS(2_000), to_byte, at: MS(2_000) });
    assert_eq!(
        video,
        pictures(75),
        "picture 50 began before the byte, and 75 is the next sync sample"
    );
    assert_eq!(audio, packets(110));
}

#[test]
fn a_target_past_the_end_hands_on_the_last_gop_and_the_last_packet() {
    let (_, head) = movie();
    let tables = Mp4Reader::new(&head).expect("resolves").tables();
    let restart = tables.restart(9_000_000_000, 9_000_000_000, &|_| true);
    assert_eq!(restart.to_byte, picture_at(&head, 75));
    let (video, audio) =
        run(Jump::Each { to_time: MS(9_000), to_byte: restart.to_byte, video_from: MS(9_000) });
    assert_eq!(video, pictures(75));
    assert_eq!(audio, packets(199));
}

#[test]
fn a_byte_past_the_end_puts_nothing_out() {
    let (file, _) = movie();
    let to_byte = file.len() as u64;
    let (video, audio) = run(Jump::To { to_time: MS(2_000), to_byte, at: MS(2_000) });
    assert!(
        video.is_empty() && audio.is_empty(),
        "{} pictures, {} packets",
        video.len(),
        audio.len()
    );
}

#[test]
fn the_restart_is_the_rule_for_every_target() {
    let (_, head) = movie();
    let tables = Mp4Reader::new(&head).expect("resolves").tables();
    for target_ms in (0..4_200u64).step_by(10) {
        let target = target_ms * 1_000_000;
        let key = (target_ms / 1_000).min(3) as u32 * GOP;
        let line = target.saturating_sub(21_333_334);
        let packet = (0..PACKETS).rev().find(|n| packet_ns(*n) <= line).unwrap_or(0);
        let want = Restart {
            to_byte: picture_at(&head, key).min(packet_at(&head, packet)),
            at_ns: picture_ns(key).min(packet_ns(packet)),
        };
        assert_eq!(
            tables.restart(target, picture_ns(key), &|_| true),
            want,
            "target {target_ms} ms"
        );
    }
}

#[test]
fn the_demuxer_publishes_its_sync_samples_and_where_each_restarts() {
    let (_, head) = movie();
    let mut p = Pipeline::new();
    let demux = p.add(Mp4Demux::new(head.clone()));
    assert!(p.index(demux).is_none(), "nothing before preroll");
    p.preroll().expect("preroll");
    let index = p.index(demux).expect("published at preroll");
    let want: Vec<IndexEntry> = (0..PICTURES / GOP)
        .map(|k| {
            let key = k * GOP;
            let line = picture_ns(key).saturating_sub(21_333_334);
            let packet = (0..PACKETS).rev().find(|n| packet_ns(*n) <= line).unwrap_or(0);
            let (time_ns, byte) = (picture_ns(key), picture_at(&head, key));
            let (restart, restart_ns) =
                (byte.min(packet_at(&head, packet)), time_ns.min(packet_ns(packet)));
            IndexEntry { time_ns, byte, restart, restart_ns }
        })
        .collect();
    assert_eq!(index.entries, want);
    assert!(want.iter().all(|e| e.restart < e.byte), "the audio a keyframe needs lies ahead of it");
    assert_eq!((index.complete, index.file_len), (true, None), "every sync sample, and no length");
    assert_eq!(index.duration, Timestamp(picture_ns(PICTURES).max(packet_ns(PACKETS))));
    let tables = Mp4Reader::new(&head).expect("resolves").tables();
    for e in &index.entries {
        assert_eq!(
            tables.restart(e.time_ns, e.time_ns, &|_| true),
            Restart { to_byte: e.restart, at_ns: e.restart_ns }
        );
    }
}

fn drain(reader: &mut profluens_containers::mp4::Mp4Reader) -> Vec<(usize, u32)> {
    let number = |s: profluens_containers::mp4::ResolvedSample| {
        let bytes = s.payload.data();
        (s.track_index, u32::from_be_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]))
    };
    std::iter::from_fn(|| reader.next_sample()).map(number).collect()
}

#[test]
fn a_track_that_is_off_is_read_past_and_its_bytes_are_not_waited_for() {
    let (file, head) = movie();
    let mut reader = profluens_containers::mp4::Mp4Reader::new(&head).expect("tables");
    reader.select(1, false);
    reader.reset_stream();
    reader.push_bytes(&file);
    let out = drain(&mut reader);
    assert_eq!(out, (0..PICTURES).map(|n| (0, n)).collect::<Vec<_>>());

    let last = picture_at(&head, PICTURES - GOP);
    reader.seek_stream(last, None, picture_ns(PICTURES - GOP));
    reader.push_bytes(&file[last as usize..]);
    assert_eq!(drain(&mut reader), (PICTURES - GOP..PICTURES).map(|n| (0, n)).collect::<Vec<_>>());
}

#[test]
fn a_source_that_goes_back_for_one_track_puts_nothing_out_twice() {
    let (file, head) = movie();
    let mut reader = profluens_containers::mp4::Mp4Reader::new(&head).expect("tables");
    reader.select(1, false);
    reader.reset_stream();
    let half = picture_at(&head, 50) as usize;
    reader.push_bytes(&file[..half]);
    let before = drain(&mut reader);
    assert_eq!(before, (0..50).map(|n| (0, n)).collect::<Vec<_>>());

    let point = 1_500_000_000;
    let restart = reader.tables().track_restart(1, point, &|_| true);
    // AAC is primed 1024 samples ahead, so the packet is the last at or before the point less one.
    let line = point - packet_ns(1) - 1;
    let first = (0..PACKETS).rev().find(|n| packet_ns(*n) <= line).expect("a packet");
    assert_eq!((restart.to_byte, restart.at_ns), (packet_at(&head, first), packet_ns(first)));
    reader.rejoin(1, restart.to_byte, point);
    reader.push_bytes(&file[restart.to_byte as usize..]);
    let after = drain(&mut reader);
    let of = |track: usize| -> Vec<u32> {
        after.iter().filter(|(t, _)| *t == track).map(|(_, n)| *n).collect()
    };
    assert_eq!(of(0), (50..PICTURES).collect::<Vec<_>>(), "on from where the walk was");
    assert_eq!(
        of(1),
        (first..PACKETS).collect::<Vec<_>>(),
        "from the packet the point restarts at"
    );
}

#[test]
fn a_track_turned_on_starts_at_its_next_sample_and_video_at_its_next_sync_sample() {
    let (file, head) = movie();
    let mut reader = profluens_containers::mp4::Mp4Reader::new(&head).expect("tables");
    reader.select(0, false);
    reader.reset_stream();
    let some = packet_at(&head, 60) as usize;
    reader.push_bytes(&file[..some]);
    assert_eq!(drain(&mut reader), (0..60).map(|n| (1, n)).collect::<Vec<_>>());
    reader.select(0, true);
    reader.push_bytes(&file[some..]);
    let after = drain(&mut reader);
    let pictures: Vec<u32> = after.iter().filter(|(t, _)| *t == 0).map(|(_, n)| *n).collect();
    assert_eq!(pictures, (50..PICTURES).collect::<Vec<_>>());
    assert_eq!(after.iter().filter(|(t, _)| *t == 1).count(), (PACKETS - 60) as usize);
}

#[test]
fn a_pipeline_selects_one_track_and_the_other_costs_nothing() {
    use profluens_core::ctx::StreamKind;
    let (file, head) = movie();
    let mut p = Pipeline::new();
    p.set_select_all(false);
    let seek = p.control();
    let ids = Arc::new(Mutex::new((ElementId(0), ElementId(0))));
    let jump = Jump::Nowhere { to_time: Timestamp::ZERO };
    let src = p.add(SeekSrc { data: file, pos: 0, seek, jump, sought: true, ids });
    let demux = p.add(Mp4Demux::new(head));
    p.link(src.src(SeekSrc::OUT), demux.sink(Mp4Demux::IN)).expect("src -> demux");
    assert!(p.preroll().expect("preroll").srcs.is_empty(), "describing tracks adds no pad");
    let kinds: Vec<_> = p.streams(demux).iter().map(|s| (s.kind, s.codec, &*s.name)).collect();
    assert_eq!(
        kinds,
        [(StreamKind::Video, "vp9", "src_track1"), (StreamKind::Audio, "aac", "src_track2")]
    );
    let pad = p.select(demux, 0).expect("select");
    let rec = Arc::new(Mutex::new(Recorded::default()));
    let sink = p.add(RecSink { rec: Arc::clone(&rec) });
    p.link(demux.src(pad), sink.sink(RecSink::IN)).expect("pad -> sink");
    p.run().expect("the run ends cleanly");
    assert_eq!(rec.lock().unwrap().bufs, pictures(0));
    let counters = p.counters(demux);
    assert_eq!((counters.buffers_out, counters.drops), (u64::from(PICTURES), 0));
}

fn tiny_head() -> Vec<u8> {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mp4/tiny_av.mp4");
    let file = std::fs::read(&path).expect("the fixture");
    let mut at = 0usize;
    while at + 8 <= file.len() && &file[at + 4..at + 8] != b"mdat" {
        let size =
            u32::from_be_bytes([file[at], file[at + 1], file[at + 2], file[at + 3]]) as usize;
        at += size.max(8);
    }
    file[..at.min(file.len())].to_vec()
}

fn find(head: &[u8], needle: &[u8], n: usize) -> usize {
    let hits = head.windows(needle.len()).enumerate().filter(|(_, w)| *w == needle);
    hits.map(|(at, _)| at).nth(n).unwrap_or_else(|| panic!("{needle:?} number {n}"))
}

#[test]
fn a_track_says_its_language_and_its_title() {
    let head = tiny_head();
    let reader = Mp4Reader::new(&head).expect("resolves");
    let said: Vec<_> = reader.tracks().iter().map(|t| (t.language, t.title.as_str())).collect();
    assert_eq!(said, [(*b"und", ""), (*b"und", "")], "ffmpeg's own words name nothing");

    let mut named = head.clone();
    // The second `mdhd`, version 0. The language sits behind the timescale and duration.
    let mdhd = find(&named, b"mdhd", 1);
    assert_eq!(named[mdhd + 4], 0, "version 0");
    let packed: u16 = b"nob".iter().fold(0, |code, c| code << 5 | u16::from(c - 0x60));
    named[mdhd + 24..mdhd + 26].copy_from_slice(&packed.to_be_bytes());
    let name = find(&named, b"SoundHandler", 0);
    named[name..name + 12].copy_from_slice(b"Kommentarer\0");
    let reader = Mp4Reader::new(&named).expect("resolves");
    let said: Vec<_> = reader.tracks().iter().map(|t| (t.language, t.title.as_str())).collect();
    assert_eq!(said, [(*b"und", ""), (*b"nob", "Kommentarer")]);

    named[mdhd + 24..mdhd + 26].copy_from_slice(&[0xff, 0xff]);
    named[name..name + 4].copy_from_slice(&[0xff, 0xfe, 0xfd, 0xfc]);
    let reader = Mp4Reader::new(&named).expect("resolves");
    assert_eq!((reader.tracks()[1].language, reader.tracks()[1].title.as_str()), (*b"und", ""));
}

#[test]
fn the_streams_carry_the_language_and_the_title() {
    let mut head = tiny_head();
    let mdhd = find(&head, b"mdhd", 1);
    let packed: u16 = b"deu".iter().fold(0, |code, c| code << 5 | u16::from(c - 0x60));
    head[mdhd + 24..mdhd + 26].copy_from_slice(&packed.to_be_bytes());
    let title = "Regiekommentar";
    let mut udta = Vec::new();
    udta.extend_from_slice(&(16 + title.len() as u32).to_be_bytes());
    udta.extend_from_slice(b"udta");
    udta.extend_from_slice(&(8 + title.len() as u32).to_be_bytes());
    udta.extend_from_slice(b"name");
    udta.extend_from_slice(title.as_bytes());
    let (moov, trak) = (find(&head, b"moov", 0) - 4, find(&head, b"trak", 1) - 4);
    let size = |head: &[u8], at: usize| {
        u32::from_be_bytes([head[at], head[at + 1], head[at + 2], head[at + 3]])
    };
    let end = trak + size(&head, trak) as usize;
    for at in [moov, trak] {
        let grown = size(&head, at) + udta.len() as u32;
        head[at..at + 4].copy_from_slice(&grown.to_be_bytes());
    }
    head.splice(end..end, udta);

    let mut p = Pipeline::new();
    let demux = p.add(Mp4Demux::new(head));
    p.preroll().expect("preroll");
    let said: Vec<_> = p.streams(demux).iter().map(|s| (&*s.language, &*s.title)).collect();
    assert_eq!(said, [("und", ""), ("deu", "Regiekommentar")]);
}

struct Feed {
    data: Vec<u8>,
    pos: usize,
}

impl Element for Feed {
    fn desc(&self) -> &'static ElementDesc {
        &SRC_DESC
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        if self.pos >= self.data.len() {
            return Ok(Flow::Eos);
        }
        let Some(mut buf) = ctx.try_alloc() else {
            return Ok(Flow::Ok);
        };
        let n = 512.min(buf.memory.capacity()).min(self.data.len() - self.pos);
        buf.memory.as_mut_full()[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        buf.memory.set_len(n);
        ctx.out(SrcPad(0)).push(buf);
        self.pos += n;
        Ok(Flow::Ok)
    }
}

#[test]
fn a_link_that_joins_a_pad_that_plays_is_greeted_with_the_codec_head() {
    use profluens_core::clock::MockClock;
    use profluens_core::sched::Outcome;
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mp4/tiny_av.mp4");
    let file = std::fs::read(&path).expect("the fixture");
    let head = tiny_head();
    let reader = Mp4Reader::new(&head).expect("resolves");
    let asc = reader.tracks()[1].codec_head().to_vec();
    assert!(reader.tracks()[1].family() == "aac" && asc.len() >= 2, "an AudioSpecificConfig");

    let clock = MockClock::starting_at(Timestamp::from_secs(1));
    let mut p =
        Pipeline::with(profluens_core::log::DebugSpec::default(), false, Arc::new(clock.clone()));
    let src = p.add(Feed { data: file, pos: 0 });
    let demux = p.add(Mp4Demux::new(head));
    p.link(src.src(SrcPad(0)), demux.sink(Mp4Demux::IN)).expect("src -> demux");
    let pads = p.preroll().expect("preroll").srcs;
    let recs: Vec<Arc<Mutex<Recorded>>> = (0..3).map(|_| Arc::default()).collect();
    for (pad, rec) in pads.iter().zip(&recs) {
        let sink = p.add(RecSink { rec: Arc::clone(rec) });
        p.link(pad.element.src(pad.pad), sink.sink(RecSink::IN)).expect("pad -> sink");
    }
    let (plays, joins) = (&recs[1], &recs[2]);
    let mut run = p.step(Arc::new(clock)).expect("step");
    let pass = |run: &mut profluens_core::sched::Stepped| {
        run.service();
        let ready: Vec<usize> = (0..run.groups()).filter(|g| run.ready(*g)).collect();
        for g in &ready {
            run.pass(*g).expect("pass");
        }
        !ready.is_empty()
    };
    while plays.lock().unwrap().bufs.len() < 12 {
        assert!(pass(&mut run), "the stream runs");
    }
    let tap = p.add(RecSink { rec: Arc::clone(joins) });
    p.link(pads[1].element.src(pads[1].pad), tap.sink(RecSink::IN))
        .expect("a second link on the pad");
    p.commit().expect("commit");
    while pass(&mut run) {}
    assert!((0..run.groups()).all(|g| run.outcome(g) == Some(Outcome::Exit)), "the run ends");
    run.finish().expect("finish");

    let (plays, joins) = (plays.lock().unwrap(), joins.lock().unwrap());
    let played: Vec<&[u8]> = plays.bufs.iter().map(|b| &b.bytes[..]).collect();
    assert_eq!(played.len(), 1 + 48, "the head and forty eight packets");
    assert_eq!(
        played.iter().filter(|b| **b == &asc[..]).count(),
        1,
        "the link that plays is handed the head once"
    );
    let joined: Vec<&[u8]> = joins.bufs.iter().map(|b| &b.bytes[..]).collect();
    assert_eq!(joined[0], &asc[..], "the link that joins is handed the head first");
    let packets = &joined[1..];
    assert_eq!(packets.len(), 48 - 11, "from the packet behind the eleven that had been played");
    assert_eq!(
        packets,
        &played[played.len() - packets.len()..],
        "and then the packets the other is handed, each whole"
    );

    let found = std::process::Command::new("which")
        .arg("ffmpeg")
        .output()
        .ok()
        .filter(|out| out.status.success());
    let Some(ffmpeg) = found.map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
    else {
        eprintln!("no ffmpeg, the packets are not handed to it");
        return;
    };
    // Object type, sampling index and channels out of the head's two bytes.
    let (object, index, channels) =
        (asc[0] >> 3, (asc[0] & 7) << 1 | asc[1] >> 7, (asc[1] >> 3) & 15);
    let mut adts = Vec::new();
    for packet in packets {
        let len = packet.len() + 7;
        adts.extend_from_slice(&[
            0xff,
            0xf1,
            (object - 1) << 6 | index << 2 | channels >> 2,
            (channels & 3) << 6 | (len >> 11) as u8,
            (len >> 3) as u8,
            ((len & 7) as u8) << 5 | 0x1f,
            0xfc,
        ]);
        adts.extend_from_slice(packet);
    }
    let framed = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("joined.aac");
    std::fs::write(&framed, adts).expect("write the framed packets");
    let decoded = std::process::Command::new(ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(&framed)
        .args(["-f", "null", "-"])
        .output()
        .expect("run ffmpeg");
    assert!(
        decoded.status.success() && decoded.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&decoded.stderr)
    );
}

/// Keeps every buffer it takes until it is taken out, a sink whose link waits.
struct Hold {
    rec: Arc<Mutex<Recorded>>,
    kept: Vec<profluens_core::buffer::Buffer>,
}

impl Element for Hold {
    fn desc(&self) -> &'static ElementDesc {
        &SINK_DESC
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(buf) = inputs.pop() {
            let key = buf.flags.contains(BufferFlags::KEYFRAME);
            let out = Out { bytes: buf.memory.data().to_vec(), pts: buf.pts.nanos(), key };
            self.rec.lock().unwrap().bufs.push(out);
            self.kept.push(buf);
        }
        Ok(Flow::Ok)
    }
}

/// Passes every ready group until none is, false when the run did not end.
fn step_through(run: &mut profluens_core::sched::Stepped) -> bool {
    loop {
        run.service();
        let ready: Vec<usize> = (0..run.groups()).filter(|g| run.ready(*g)).collect();
        if ready.is_empty() {
            break;
        }
        for g in ready {
            run.pass(g).expect("pass");
        }
    }
    let exit = Some(profluens_core::sched::Outcome::Exit);
    (0..run.groups()).all(|g| run.outcome(g) == exit)
}

/// An audio sink that keeps its packets dries the pool, and the demuxer parks the next sample
/// it read, of the audio or of the video. The audio moved to another sink with a restart starts
/// at its restart point behind its head, not at a packet it parked ahead, and the video loses no
/// picture it parked. The pool sizes park a sample of each.
#[test]
fn a_restart_drops_what_the_track_parked_and_the_other_track_keeps_its_own() {
    use profluens_core::clock::MockClock;
    use profluens_core::topology::Leave;
    let (file, head) = movie();
    for slots in 60..68 {
        let clock = MockClock::starting_at(Timestamp::from_secs(1));
        let debug = profluens_core::log::DebugSpec::default();
        let mut p = Pipeline::with(debug, false, Arc::new(clock.clone()));
        p.set_pool(4096, slots);
        p.set_select_all(false);
        let ids = Arc::new(Mutex::new((ElementId(0), ElementId(0))));
        let jump = Jump::Nowhere { to_time: Timestamp::ZERO };
        let feed =
            SeekSrc { data: file.clone(), pos: 0, seek: p.control(), jump, sought: true, ids };
        let src = p.add(feed);
        let demux = p.add(Mp4Demux::new(head.clone()));
        p.link(src.src(SeekSrc::OUT), demux.sink(Mp4Demux::IN)).expect("src -> demux");
        p.preroll().expect("preroll");
        let (video, held, moved) = (Arc::default(), Arc::default(), Arc::default());
        let pad = p.select(demux, 0).expect("select the video");
        let sink = p.add(RecSink { rec: Arc::clone(&video) });
        p.link(demux.src(pad), sink.sink(RecSink::IN)).expect("pad -> sink");
        let pad = p.select(demux, 1).expect("select the audio");
        let hold = p.add(Hold { rec: Arc::clone(&held), kept: Vec::new() });
        p.link(demux.src(pad), hold.sink(RecSink::IN)).expect("pad -> hold");
        let mut run = p.step(Arc::new(clock)).expect("step");
        assert!(!step_through(&mut run), "the pool runs dry, {slots} slots");

        let position = held.lock().unwrap().bufs.last().and_then(|b| b.pts).expect("held");
        let index = p.index(demux).expect("an index");
        let (byte, at) = index.restart_for(1, Timestamp(position)).expect("a restart");
        p.remove(hold, Leave::Cut).expect("remove");
        let sink = p.add(RecSink { rec: Arc::clone(&moved) });
        p.link(demux.src(pad), sink.sink(RecSink::IN)).expect("pad -> sink");
        p.commit_at(Timestamp(position), &[(src, byte, at), (demux, byte, at)]).expect("commit");
        assert!(step_through(&mut run), "the run ends, {slots} slots");
        run.finish().expect("finish");

        assert_eq!(video.lock().unwrap().bufs, pictures(0), "every picture once, {slots} slots");
        assert!(at.0 > 0, "the restart is a sync sample past the first");
        let moved = std::mem::take(&mut moved.lock().unwrap().bufs);
        let led = moved.first().is_some_and(|b| b.bytes == ASC);
        assert!(led, "the head leads, not a packet parked ahead, {slots} slots");
        let first = (0..PACKETS).find(|n| packet_at(&head, *n) >= byte).expect("a packet");
        assert_eq!(moved, packets(first), "on from the restart, {slots} slots");
    }
}

struct PullAskSrc {
    data: Vec<u8>,
    asks: Arc<Mutex<Vec<(u64, u32)>>>,
}

impl Element for PullAskSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC_DESC
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        ctx.offer_ranges(SeekSrc::OUT);
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(ask) = ctx.next_ask(SeekSrc::OUT) {
            self.asks.lock().unwrap().push((ask.offset, ask.len));
            let from = ask.offset.min(self.data.len() as u64) as usize;
            let mut buf = ask.buf;
            let count = (ask.len as usize).min(self.data.len() - from).min(buf.memory.capacity());
            buf.memory.as_mut_full()[..count].copy_from_slice(&self.data[from..from + count]);
            buf.memory.set_len(count);
            ctx.serve(SeekSrc::OUT, ask.tag, buf);
        }
        Ok(if ctx.asks_over(SeekSrc::OUT) { Flow::Eos } else { Flow::Ok })
    }
}

#[test]
fn still_seek_reads_and_emits_only_one_video_sync_sample() {
    use profluens_core::clock::MockClock;
    use profluens_core::pipeline::SeekMode;

    let (file, head) = movie();
    let clock = MockClock::starting_at(Timestamp::from_secs(1));
    let debug = profluens_core::log::DebugSpec::default();
    let mut pipeline = Pipeline::with(debug, false, Arc::new(clock.clone()));
    pipeline.set_pool(64 << 10, 128);
    let asks = Arc::new(Mutex::new(Vec::new()));
    let src = pipeline.add(PullAskSrc { data: file, asks: Arc::clone(&asks) });
    let demux = pipeline.add(Mp4Demux::new(head.clone()));
    pipeline.link(src.src(SeekSrc::OUT), demux.sink(Mp4Demux::IN)).expect("src -> demux");
    let pads = pipeline.preroll().expect("preroll").srcs;
    assert_eq!(pads.len(), 2);
    let video = Arc::new(Mutex::new(Recorded::default()));
    let audio = Arc::new(Mutex::new(Recorded::default()));
    for (pad, rec) in pads.iter().zip([&video, &audio]) {
        let sink = pipeline.add(RecSink { rec: Arc::clone(rec) });
        pipeline.link(pad.element.src(pad.pad), sink.sink(RecSink::IN)).expect("pad -> sink");
    }
    let control = pipeline.control();
    let mut run = pipeline.step(Arc::new(clock)).expect("step");

    // Issue SeekMode::Key to picture 50 (a sync sample, GOP is 25) and drive until idle.
    let target_ns = picture_ns(50);
    control.seek(Timestamp(target_ns), SeekMode::Key).expect("still seek");
    assert!(!step_through(&mut run), "still seek must keep pipeline alive");

    let still_asks = asks.lock().unwrap().clone();
    assert_eq!(still_asks.len(), 1, "expected one exact sample ask, got {still_asks:?}");
    assert_eq!(still_asks[0], (picture_at(&head, 50), SAMPLE as u32));

    let video_bufs = video.lock().unwrap().bufs.clone();
    let audio_bufs = audio.lock().unwrap().bufs.clone();
    assert_eq!(video_bufs.len(), 1, "expected only one video keyframe, got {}", video_bufs.len());
    assert!(video_bufs[0].key);
    assert_eq!(video_bufs[0].pts, Some(target_ns));
    assert_eq!(video_bufs[0].bytes, sample(b'V', 50));
    assert!(audio_bufs.is_empty(), "still seek must not emit audio");

    // Resume normal playback with SeekMode::Keyframe and verify both tracks reach EOS.
    video.lock().unwrap().bufs.clear();
    audio.lock().unwrap().bufs.clear();
    control.seek(Timestamp(picture_ns(75)), SeekMode::Keyframe).expect("normal seek");
    assert!(step_through(&mut run), "resumed playback should reach EOS");
    run.finish().expect("finish");

    assert_eq!(video.lock().unwrap().bufs, pictures(75));
    let audio_after = &audio.lock().unwrap().bufs;
    assert!(!audio_after.is_empty(), "audio must resume after normal seek");
}

struct PushAllMp4Src {
    data: Vec<u8>,
    pos: usize,
}

impl Element for PushAllMp4Src {
    fn desc(&self) -> &'static ElementDesc {
        &SRC_DESC
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        if self.pos >= self.data.len() {
            return Ok(Flow::Eos);
        }
        let chunk = &self.data[self.pos..];
        let Some(mut buf) = ctx.alloc_exact(chunk.len()) else {
            return Ok(Flow::Ok);
        };
        buf.memory.as_mut_full()[..chunk.len()].copy_from_slice(chunk);
        buf.memory.set_len(chunk.len());
        self.pos = self.data.len();
        ctx.out(SeekSrc::OUT).push(buf);
        Ok(Flow::Eos)
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if matches!(event, Event::FlushStart) {
            self.pos = ctx.seek_target().map_or(0, |target| target.to_byte as usize);
        }
        Ok(())
    }
}

#[test]
fn pushed_still_seek_with_immediate_eos_emits_only_one_video_sample() {
    use profluens_core::clock::MockClock;
    use profluens_core::pipeline::SeekMode;

    let (file, head) = movie();
    let clock = MockClock::starting_at(Timestamp::from_secs(1));
    let debug = profluens_core::log::DebugSpec::default();
    let mut pipeline = Pipeline::with(debug, false, Arc::new(clock.clone()));
    let src = pipeline.add(PushAllMp4Src { data: file, pos: 0 });
    let demux = pipeline.add(Mp4Demux::new(head));
    pipeline.link(src.src(SeekSrc::OUT), demux.sink(Mp4Demux::IN)).expect("src -> demux");
    let pads = pipeline.preroll().expect("preroll").srcs;
    let video = Arc::new(Mutex::new(Recorded::default()));
    let audio = Arc::new(Mutex::new(Recorded::default()));
    for (pad, rec) in pads.iter().zip([&video, &audio]) {
        let sink = pipeline.add(RecSink { rec: Arc::clone(rec) });
        pipeline.link(pad.element.src(pad.pad), sink.sink(RecSink::IN)).expect("pad -> sink");
    }
    let control = pipeline.control();
    let mut run = pipeline.step(Arc::new(clock)).expect("step");
    let target_ns = picture_ns(50);
    control.seek(Timestamp(target_ns), SeekMode::Key).expect("still seek");
    let _ = step_through(&mut run);
    run.finish().expect("finish");

    let video_bufs = video.lock().unwrap().bufs.clone();
    assert_eq!(video_bufs.len(), 1, "EOS must not drain past the still picture");
    assert_eq!(video_bufs[0].pts, Some(target_ns));
    assert!(audio.lock().unwrap().bufs.is_empty());
}

#[test]
fn unlinking_audio_while_parked_on_still_does_not_advance_mp4_picture() {
    use profluens_core::clock::MockClock;
    use profluens_core::pipeline::SeekMode;
    use profluens_core::topology::Leave;

    let (file, head) = movie();
    let clock = MockClock::starting_at(Timestamp::from_secs(1));
    let debug = profluens_core::log::DebugSpec::default();
    let mut pipeline = Pipeline::with(debug, false, Arc::new(clock.clone()));
    pipeline.set_pool(64 << 10, 128);
    let asks = Arc::new(Mutex::new(Vec::new()));
    let src = pipeline.add(PullAskSrc { data: file, asks: Arc::clone(&asks) });
    let demux = pipeline.add(Mp4Demux::new(head));
    pipeline.link(src.src(SeekSrc::OUT), demux.sink(Mp4Demux::IN)).expect("src -> demux");
    let pads = pipeline.preroll().expect("preroll").srcs;
    let video = Arc::new(Mutex::new(Recorded::default()));
    let audio = Arc::new(Mutex::new(Recorded::default()));
    let video_sink = pipeline.add(RecSink { rec: Arc::clone(&video) });
    let audio_sink = pipeline.add(RecSink { rec: Arc::clone(&audio) });
    pipeline.link(pads[0].element.src(pads[0].pad), video_sink.sink(RecSink::IN)).expect("v");
    pipeline.link(pads[1].element.src(pads[1].pad), audio_sink.sink(RecSink::IN)).expect("a");

    let control = pipeline.control();
    let mut run = pipeline.step(Arc::new(clock)).expect("step");
    control.seek(Timestamp(picture_ns(50)), SeekMode::Key).expect("still seek");
    assert!(!step_through(&mut run));
    assert_eq!(video.lock().unwrap().bufs.len(), 1);

    pipeline.remove(audio_sink, Leave::Cut).expect("remove audio");
    pipeline.commit().expect("commit");
    assert!(!step_through(&mut run));
    assert_eq!(
        video.lock().unwrap().bufs.len(),
        1,
        "unlinking audio must not emit a second video keyframe"
    );
    let _ = run.finish();
}

#[test]
fn empty_sync_sample_does_not_complete_mp4_still_seek_without_a_picture() {
    use profluens_core::clock::MockClock;
    use profluens_core::pipeline::SeekMode;

    let ftyp = boxed(b"ftyp", b"isom\0\0\0\0isom");
    let mut tkhd_body = vec![0u8; 8];
    tkhd_body.extend(be32(&[1, 0, 0]));
    tkhd_body.extend([0u8; 52]);
    tkhd_body.extend(be32(&[64 << 16, 48 << 16]));
    let tkhd = full(b"tkhd", &tkhd_body);
    let mut mdhd_body = vec![0u8; 8];
    mdhd_body.extend(be32(&[1_000, 120, 0]));
    let mdhd = full(b"mdhd", &mdhd_body);
    let mut vp09 = vec![0u8; 78];
    vp09[7] = 1;
    vp09[24..28].copy_from_slice(&[0, 64, 0, 48]);
    let make_head = |offset: u32| {
        let mut stsd = be32(&[1]);
        stsd.extend(boxed(b"vp09", &vp09));
        let mut stbl = full(b"stsd", &stsd);
        stbl.extend(full(b"stts", &be32(&[1, 3, 40])));
        // Sample 1: empty sync, Sample 2: delta, Sample 3: non-empty sync.
        stbl.extend(full(b"stsz", &be32(&[0, 3, 0, SAMPLE as u32, SAMPLE as u32])));
        stbl.extend(full(b"stsc", &be32(&[1, 1, 3, 1])));
        stbl.extend(full(b"stco", &be32(&[1, offset])));
        stbl.extend(full(b"stss", &be32(&[2, 1, 3])));
        let mdia = boxed(b"mdia", &[mdhd.clone(), boxed(b"minf", &boxed(b"stbl", &stbl))].concat());
        let moov = boxed(b"moov", &boxed(b"trak", &[tkhd.clone(), mdia].concat()));
        [ftyp.clone(), moov].concat()
    };
    let data_offset = make_head(0).len() as u32 + 8;
    let head = make_head(data_offset);
    let mut body = Vec::new();
    body.extend(sample(b'V', 1));
    body.extend(sample(b'V', 2));
    let file = [head.clone(), boxed(b"mdat", &body)].concat();

    let clock = MockClock::starting_at(Timestamp::from_secs(1));
    let debug = profluens_core::log::DebugSpec::default();
    let mut pipeline = Pipeline::with(debug, false, Arc::new(clock.clone()));
    pipeline.set_pool(64 << 10, 128);
    let asks = Arc::new(Mutex::new(Vec::new()));
    let src = pipeline.add(PullAskSrc { data: file, asks: Arc::clone(&asks) });
    let demux = pipeline.add(Mp4Demux::new(head));
    pipeline.link(src.src(SeekSrc::OUT), demux.sink(Mp4Demux::IN)).expect("src -> demux");
    let pads = pipeline.preroll().expect("preroll").srcs;
    let video = Arc::new(Mutex::new(Recorded::default()));
    let sink = pipeline.add(RecSink { rec: Arc::clone(&video) });
    pipeline.link(pads[0].element.src(pads[0].pad), sink.sink(RecSink::IN)).expect("v");

    let control = pipeline.control();
    let mut run = pipeline.step(Arc::new(clock)).expect("step");
    control.seek(Timestamp::ZERO, SeekMode::Key).expect("still seek");
    assert!(!step_through(&mut run));
    let bufs = video.lock().unwrap().bufs.clone();
    assert_eq!(bufs.len(), 1, "must skip empty sync sample and emit sample 2");
    assert_eq!(bufs[0].bytes, sample(b'V', 2));
    let _ = run.finish();
}

/// A VP9 track in ms with what `edits` holds and the sample `tables` behind its `stsd`.
fn vp09_trak(id: u32, edits: &[u8], tables: &[u8]) -> Vec<u8> {
    let mut vp09 = vec![0u8; 78];
    vp09[7] = 1;
    vp09[24..28].copy_from_slice(&[0, 64, 0, 48]);
    let mut tkhd = vec![0u8; 8];
    tkhd.extend(be32(&[id, 0, 0]));
    tkhd.extend([0u8; 52]);
    tkhd.extend(be32(&[64 << 16, 48 << 16]));
    let mdhd = [vec![0u8; 8], be32(&[1_000, 0, 0])].concat();
    let stsd = full(b"stsd", &[be32(&[1]), boxed(b"vp09", &vp09)].concat());
    let minf = boxed(b"minf", &boxed(b"stbl", &[&stsd, tables].concat()));
    let mdia = boxed(b"mdia", &[full(b"mdhd", &mdhd), minf].concat());
    boxed(b"trak", &[&full(b"tkhd", &tkhd), edits, &mdia].concat())
}

/// Two VP9 tracks of ten pictures each in one fragment, the second stored whole ahead of the
/// first. The first has keys at pictures 0 and 5, the second at 0 and 3.
fn two_videos() -> (Vec<u8>, Vec<u8>) {
    let none = [
        full(b"stts", &be32(&[0])),
        full(b"stsz", &be32(&[0, 0])),
        full(b"stsc", &be32(&[0])),
        full(b"stco", &be32(&[0])),
    ];
    let trak = |id: u32| vp09_trak(id, &[], &none.concat());
    let trex = |id: u32| full(b"trex", &be32(&[id, 1, 40, SAMPLE as u32, 0]));
    let mvex = boxed(b"mvex", &[trex(1), trex(2)].concat());
    let moov = boxed(b"moov", &[trak(1), trak(2), mvex].concat());
    let head = [boxed(b"ftyp", b"isom\0\0\0\0isom"), moov].concat();
    // a trun of sample flags at the data offset `at`, the default base the moof
    let traf = |id: u32, at: u32, key: u32| {
        let flags = (0..10).map(|n| if n == 0 || n == key { 0x0200_0000 } else { 0x0101_0000 });
        let flags: Vec<u32> = flags.collect();
        let tfhd = boxed(b"tfhd", &be32(&[0x02_0000, id]));
        let trun = boxed(b"trun", &[be32(&[0x401, 10, at]), be32(&flags)].concat());
        boxed(b"traf", &[tfhd, full(b"tfdt", &be32(&[0])), trun].concat())
    };
    let moof = |at: u32| {
        let trafs = [traf(1, at + 10 * SAMPLE as u32, 5), traf(2, at, 3)].concat();
        boxed(b"moof", &[full(b"mfhd", &be32(&[1])), trafs].concat())
    };
    let moof = moof(moof(0).len() as u32 + 8);
    let body: Vec<u8> = b"WV"
        .map(|track| (0..10).map(move |n| sample(track, n)))
        .into_iter()
        .flatten()
        .flatten()
        .collect();
    (head.clone(), [head, moof, boxed(b"mdat", &body)].concat())
}

/// A Key seek shows the picture of the first video linked. The key of another one stored ahead of
/// it was taken for it, and the first video showed none.
#[test]
fn a_still_is_of_the_first_video_linked_and_not_the_one_stored_first() {
    use profluens_core::clock::MockClock;
    use profluens_core::pipeline::SeekMode;

    let (head, file) = two_videos();
    for (first, to, want) in [
        (0, 280, sample(b'V', 5)),
        (0, 9_000, sample(b'V', 5)),
        (1, 280, sample(b'W', 3)),
        (1, 9_000, sample(b'W', 3)),
    ] {
        let clock = MockClock::starting_at(Timestamp::from_secs(1));
        let debug = profluens_core::log::DebugSpec::default();
        let mut pipeline = Pipeline::with(debug, false, Arc::new(clock.clone()));
        let src = pipeline.add(PushAllMp4Src { data: file.clone(), pos: 0 });
        let demux = pipeline.add(Mp4Demux::new(head.clone()));
        pipeline.link(src.src(SeekSrc::OUT), demux.sink(Mp4Demux::IN)).expect("src -> demux");
        let pads = pipeline.preroll().expect("preroll").srcs;
        let rec = Arc::new(Mutex::new(Recorded::default()));
        for pad in &pads[first..] {
            let sink = pipeline.add(RecSink { rec: Arc::clone(&rec) });
            pipeline.link(pad.element.src(pad.pad), sink.sink(RecSink::IN)).expect("a video");
        }
        let control = pipeline.control();
        let mut run = pipeline.step(Arc::new(clock)).expect("step");
        control.seek(MS(to), SeekMode::Key).expect("still seek");
        step_through(&mut run);
        let bufs = &rec.lock().unwrap().bufs;
        let took: Vec<&Vec<u8>> = bufs.iter().map(|out| &out.bytes).collect();
        assert_eq!(took, [&want], "from video {first} to {to}");
    }
}

/// A seek ahead of the first picture of one video gives another its pictures from the point on.
/// They started at its last key before the first one of the other.
#[test]
fn a_seek_ahead_of_one_video_starts_the_other_at_the_point() {
    use profluens_core::clock::MockClock;
    use profluens_core::pipeline::SeekMode;

    // ten pictures each 40 ms apart with keys at 0, 3 and 6, the first track shown from 400 ms
    let trak = |id: u32, edits: &[u8], at: u32| {
        let tables = [
            full(b"stts", &be32(&[1, 10, 40])),
            full(b"stss", &be32(&[3, 1, 4, 7])),
            full(b"stsz", &be32(&[SAMPLE as u32, 10])),
            full(b"stsc", &be32(&[1, 1, 10, 1])),
            full(b"stco", &be32(&[1, at])),
        ];
        vp09_trak(id, edits, &tables.concat())
    };
    let mvhd = full(b"mvhd", &[be32(&[0, 0, 1_000, 800]), vec![0u8; 80]].concat());
    let late = full(b"elst", &be32(&[2, 400, u32::MAX, 1 << 16, 400, 0, 1 << 16]));
    let late = boxed(b"edts", &late);
    let head = |at: u32| {
        let second = trak(2, &[], at);
        let first = trak(1, &late, at + 10 * SAMPLE as u32);
        let moov = boxed(b"moov", &[mvhd.clone(), first, second].concat());
        [boxed(b"ftyp", b"isom\0\0\0\0isom"), moov].concat()
    };
    let head = head(head(0).len() as u32 + 8);
    let samples = |track| (0..10).flat_map(move |n| sample(track, n));
    let body: Vec<u8> = samples(b'W').chain(samples(b'V')).collect();
    let file = [head.clone(), boxed(b"mdat", &body)].concat();
    for pulled in [true, false] {
        for (to, first) in [(0, 0), (100, 0), (200, 3)] {
            let clock = MockClock::starting_at(Timestamp::from_secs(1));
            let debug = profluens_core::log::DebugSpec::default();
            let mut pipeline = Pipeline::with(debug, false, Arc::new(clock.clone()));
            let src = match pulled {
                true => pipeline.add(PullAskSrc { data: file.clone(), asks: Arc::default() }),
                false => pipeline.add(PushAllMp4Src { data: file.clone(), pos: 0 }),
            };
            let demux = pipeline.add(Mp4Demux::new(head.clone()));
            pipeline.link(src.src(SeekSrc::OUT), demux.sink(Mp4Demux::IN)).expect("src -> demux");
            let pads = pipeline.preroll().expect("preroll").srcs;
            let recs = [Arc::default(), Arc::<Mutex<Recorded>>::default()];
            for (pad, rec) in pads.iter().zip(&recs) {
                let sink = pipeline.add(RecSink { rec: Arc::clone(rec) });
                pipeline.link(pad.element.src(pad.pad), sink.sink(RecSink::IN)).expect("a video");
            }
            let control = pipeline.control();
            let mut run = pipeline.step(Arc::new(clock)).expect("step");
            control.seek(MS(to), SeekMode::Accurate).expect("a seek");
            step_through(&mut run);
            for (rec, track, first) in [(&recs[0], b'V', 0), (&recs[1], b'W', first)] {
                let took: Vec<Vec<u8>> =
                    rec.lock().unwrap().bufs.iter().map(|out| out.bytes.clone()).collect();
                let want: Vec<Vec<u8>> = (first..10).map(|n| sample(track, n)).collect();
                assert_eq!(took, want, "pulled {pulled}, track {} to {to}", track as char);
            }
            let _ = run.finish();
        }
    }
}

/// The head and the whole of a movie of H.264 `samples` 40 ms apart, the sync samples `stss`
/// names and the partial ones `stps` does.
fn avc_movie(samples: &[&[u8]], stss: &[u32], stps: &[u32]) -> (Vec<u8>, Vec<u8>) {
    // Minimal avcC (length_size = 4, 1 SPS, 1 PPS).
    let sps = [0x67u8, 0x42, 0x00, 0x1E, 0xAB, 0x40, 0x50, 0x1E, 0xD0, 0x80];
    let pps = [0x68u8, 0xCE, 0x38, 0x80];
    let mut avcc = vec![1, 0x42, 0x00, 0x1E, 0xFF, 0xE1];
    avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    avcc.extend_from_slice(&sps);
    avcc.push(1);
    avcc.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    avcc.extend_from_slice(&pps);

    let count = samples.len() as u32;
    let ftyp = boxed(b"ftyp", b"isom\0\0\0\0isom");
    let mut tkhd_body = vec![0u8; 8];
    tkhd_body.extend(be32(&[1, 0, 0]));
    tkhd_body.extend([0u8; 52]);
    tkhd_body.extend(be32(&[64 << 16, 48 << 16]));
    let tkhd = full(b"tkhd", &tkhd_body);
    let mut mdhd_body = vec![0u8; 8];
    mdhd_body.extend(be32(&[1_000, count * 40, 0]));
    let mdhd = full(b"mdhd", &mdhd_body);
    let mut avc1 = vec![0u8; 78];
    avc1[7] = 1;
    avc1[24..28].copy_from_slice(&[0, 64, 0, 48]);
    avc1.extend(boxed(b"avcC", &avcc));

    let list = |numbers: &[u32]| be32(&[&[numbers.len() as u32], numbers].concat());
    let sizes: Vec<u32> = samples.iter().map(|sample| sample.len() as u32).collect();
    let make_head = |offset: u32| {
        let mut stsd = be32(&[1]);
        stsd.extend(boxed(b"avc1", &avc1));
        let mut stbl = full(b"stsd", &stsd);
        stbl.extend(full(b"stts", &be32(&[1, count, 40])));
        stbl.extend(full(b"stsz", &[be32(&[0]), list(&sizes)].concat()));
        stbl.extend(full(b"stsc", &be32(&[1, 1, count, 1])));
        stbl.extend(full(b"stco", &be32(&[1, offset])));
        stbl.extend(full(b"stss", &list(stss)));
        if !stps.is_empty() {
            stbl.extend(full(b"stps", &list(stps)));
        }
        let mdia = boxed(b"mdia", &[mdhd.clone(), boxed(b"minf", &boxed(b"stbl", &stbl))].concat());
        let moov = boxed(b"moov", &boxed(b"trak", &[tkhd.clone(), mdia].concat()));
        [ftyp.clone(), moov].concat()
    };
    let head = make_head(make_head(0).len() as u32 + 8);
    let file = [head.clone(), boxed(b"mdat", &samples.concat())].concat();
    (head, file)
}

const IDR: [u8; 8] = [0, 0, 0, 4, 0x65, 0x88, 0x84, 0x21];
const NON_IDR: [u8; 8] = [0, 0, 0, 4, 0x41, 0x9A, 0x01, 0x02];
/// An I picture that is no IDR and that no recovery point leads, as QuickTime's encoder writes
/// the start of an open group.
const OPEN_I: [u8; 8] = [0, 0, 0, 4, 0x41, 0x88, 0x84, 0x21];

/// A partial sync sample that is an I picture is a restart point for the index and for the
/// demuxer, one the `stss` alone names stays none. So is a pair of fields whose second refers to
/// the first. It was indexed as a key and then refused, so a pushed seek to it put no picture out.
#[test]
fn a_seek_restarts_at_the_i_picture_a_partial_sync_table_names() {
    use profluens_core::clock::MockClock;
    use profluens_core::pipeline::SeekMode;

    // the sixth sample, its bytes and the table that names it, then where a seek past it starts
    // pulled and pushed
    let pair = [OPEN_I, NON_IDR].concat();
    let cases: [(&[u8], bool, u64, Option<u64>); 4] = [
        (&OPEN_I, true, 200, Some(200)),
        (&pair, true, 200, Some(200)),
        (&OPEN_I, false, 0, None),
        (&NON_IDR, true, 0, None),
    ];
    for (sixth, partial, from, pushed_from) in cases {
        let mut samples = vec![&NON_IDR[..]; 10];
        (samples[0], samples[5]) = (&IDR[..], sixth);
        let (stss, stps): (&[u32], &[u32]) = if partial { (&[1], &[6]) } else { (&[1, 6], &[]) };
        let (head, file) = avc_movie(&samples, stss, stps);
        for (pulled, from) in [(true, Some(from)), (false, pushed_from)] {
            let clock = MockClock::starting_at(Timestamp::from_secs(1));
            let debug = profluens_core::log::DebugSpec::default();
            let mut pipeline = Pipeline::with(debug, false, Arc::new(clock.clone()));
            let src = match pulled {
                true => pipeline.add(PullAskSrc { data: file.clone(), asks: Arc::default() }),
                false => pipeline.add(PushAllMp4Src { data: file.clone(), pos: 0 }),
            };
            let demux = pipeline.add(Mp4Demux::new(head.clone()));
            pipeline.link(src.src(SeekSrc::OUT), demux.sink(Mp4Demux::IN)).expect("src -> demux");
            let pads = pipeline.preroll().expect("preroll").srcs;
            let video = Arc::new(Mutex::new(Recorded::default()));
            let sink = pipeline.add(RecSink { rec: Arc::clone(&video) });
            pipeline.link(pads[0].element.src(pads[0].pad), sink.sink(RecSink::IN)).expect("v");
            let control = pipeline.control();
            let mut run = pipeline.step(Arc::new(clock)).expect("step");
            control.seek(MS(280), SeekMode::Keyframe).expect("a seek");
            assert!(step_through(&mut run), "pulled {pulled}, the run ends");
            let video = video.lock().unwrap();
            let samples = [NON_IDR.len(), pair.len()];
            let bufs = video.bufs.iter().filter(|out| samples.contains(&out.bytes.len()));
            let took: Vec<(u64, bool)> =
                bufs.map(|out| (out.pts.unwrap() / 1_000_000, out.key)).collect();
            let want: Vec<(u64, bool)> = from
                .map(|from| (from..400).step_by(40).map(|at| (at, at == from)).collect())
                .unwrap_or_default();
            assert_eq!(took, want, "pulled {pulled}, partial {partial}");
            let _ = run.finish();
        }
    }
}

#[test]
fn pulled_still_seek_on_avc_inspects_unflagged_idr_past_false_sync() {
    use profluens_core::clock::MockClock;
    use profluens_core::pipeline::SeekMode;

    // Sample 1 is a false sync with none before it, sample 2 an IDR no table names, sample 3 a
    // later one in the stss. The scan goes forward past the false sync to the unnamed one.
    let (head, file) = avc_movie(&[&NON_IDR, &IDR, &IDR], &[1, 3], &[]);

    let clock = MockClock::starting_at(Timestamp::from_secs(1));
    let debug = profluens_core::log::DebugSpec::default();
    let mut pipeline = Pipeline::with(debug, false, Arc::new(clock.clone()));
    pipeline.set_pool(64 << 10, 128);
    let asks = Arc::new(Mutex::new(Vec::new()));
    let src = pipeline.add(PullAskSrc { data: file, asks: Arc::clone(&asks) });
    let demux = pipeline.add(Mp4Demux::new(head));
    pipeline.link(src.src(SeekSrc::OUT), demux.sink(Mp4Demux::IN)).expect("src -> demux");
    let pads = pipeline.preroll().expect("preroll").srcs;
    let video = Arc::new(Mutex::new(Recorded::default()));
    let sink = pipeline.add(RecSink { rec: Arc::clone(&video) });
    pipeline.link(pads[0].element.src(pads[0].pad), sink.sink(RecSink::IN)).expect("v");

    let control = pipeline.control();
    let mut run = pipeline.step(Arc::new(clock)).expect("step");
    control.seek(Timestamp::ZERO, SeekMode::Key).expect("still seek");
    assert!(!step_through(&mut run));

    // RecSink receives HEADER + sample 2 (unflagged IDR at 40 ms), not sample 3 (80 ms).
    let bufs = video.lock().unwrap().bufs.clone();
    let keyframes: Vec<Option<u64>> = bufs.iter().filter(|b| b.key).map(|b| b.pts).collect();
    assert_eq!(
        keyframes,
        vec![Some(40_000_000)],
        "must inspect unflagged IDR at 40ms instead of skipping to stss sample at 80ms"
    );
    let _ = run.finish();
}

#[test]
fn held_start_reads_nothing_until_seek() {
    use profluens_core::clock::MockClock;
    use profluens_core::pipeline::SeekMode;

    let (file, head) = movie();
    for seek_target in [Timestamp::from_secs(2), Timestamp::ZERO] {
        let clock = MockClock::starting_at(Timestamp::from_secs(1));
        let debug = profluens_core::log::DebugSpec::default();
        let mut pipeline = Pipeline::with(debug, false, Arc::new(clock.clone()));
        pipeline.set_pool(64 << 10, 128);
        let asks = Arc::new(Mutex::new(Vec::new()));
        let src = pipeline.add(PullAskSrc { data: file.clone(), asks: Arc::clone(&asks) });
        let demux = pipeline.add(Mp4Demux::new(head.clone()).with_held_start());
        pipeline.link(src.src(SeekSrc::OUT), demux.sink(Mp4Demux::IN)).expect("src -> demux");
        let pads = pipeline.preroll().expect("preroll").srcs;
        let video = Arc::new(Mutex::new(Recorded::default()));
        let sink = pipeline.add(RecSink { rec: Arc::clone(&video) });
        pipeline.link(pads[0].element.src(pads[0].pad), sink.sink(RecSink::IN)).expect("video");

        let control = pipeline.control();
        let mut run = pipeline.step(Arc::new(clock)).expect("step");
        assert!(!step_through(&mut run));
        assert!(
            asks.lock().unwrap().is_empty(),
            "held start must issue zero pull reads before seek"
        );
        assert!(
            video.lock().unwrap().bufs.is_empty(),
            "held start must emit no samples before seek"
        );

        control.seek(seek_target, SeekMode::Accurate).expect("seek");
        assert!(step_through(&mut run));
        let recorded_asks = asks.lock().unwrap().clone();
        assert!(!recorded_asks.is_empty(), "seek must release hold and read samples");
        if seek_target > Timestamp::ZERO {
            let first_offset = recorded_asks[0].0;
            let expected_start = pipeline
                .index(demux)
                .expect("index")
                .keyframe(seek_target)
                .expect("keyframe")
                .restart;
            assert!(
                first_offset >= expected_start,
                "first read {first_offset} must start at seek target {expected_start}, not byte 0"
            );
        }
        assert!(
            video.lock().unwrap().bufs.iter().any(|buf| buf.pts.is_some()),
            "seek must emit video frames"
        );
        let _ = run.finish();
    }
}

#[test]
fn held_start_push_mode_fragmented_mp4_holds_until_seek() {
    use profluens_core::clock::MockClock;
    use profluens_core::pipeline::SeekMode;

    struct PushSrc {
        data: Vec<u8>,
        pos: usize,
        sought: bool,
    }
    impl Element for PushSrc {
        fn desc(&self) -> &'static ElementDesc {
            &SRC_DESC
        }
        fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
            if !self.sought && self.pos >= 4096 {
                return Ok(Flow::Ok);
            }
            if self.pos >= self.data.len() {
                return Ok(Flow::Eos);
            }
            let Some(mut buf) = ctx.try_alloc() else {
                return Ok(Flow::Ok);
            };
            let take = 4096.min(buf.memory.capacity()).min(self.data.len() - self.pos);
            buf.memory.as_mut_full()[..take].copy_from_slice(&self.data[self.pos..self.pos + take]);
            buf.memory.set_len(take);
            ctx.out(SeekSrc::OUT).push(buf);
            self.pos += take;
            Ok(Flow::Ok)
        }
        fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
            if matches!(event, Event::FlushStart) {
                self.sought = true;
                self.pos = ctx.seek_target().map_or(0, |target| target.to_byte as usize);
            }
            Ok(())
        }
    }

    let mut path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("tests/fixtures/mp4/frag/frag_sidx.mp4");
    let file = std::fs::read(&path).expect("frag_sidx.mp4");
    let mut head_end = 0usize;
    while &file[head_end + 4..head_end + 8] != b"mdat" {
        head_end += u32::from_be_bytes(file[head_end..head_end + 4].try_into().unwrap()) as usize;
    }
    let head = file[..head_end].to_vec();

    for source_only in [false, true] {
        for seek_target in [Timestamp::from_secs(1), Timestamp::ZERO] {
            if source_only && seek_target > Timestamp::ZERO {
                continue;
            }
            let clock = MockClock::starting_at(Timestamp::from_secs(1));
            let debug = profluens_core::log::DebugSpec::default();
            let mut pipeline = Pipeline::with(debug, false, Arc::new(clock.clone()));
            pipeline.set_pool(64 << 10, 128);
            let src = pipeline.add(PushSrc { data: file.clone(), pos: 0, sought: false });
            let demux = pipeline.add(Mp4Demux::new(head.clone()).with_held_start());
            pipeline.link(src.src(SeekSrc::OUT), demux.sink(Mp4Demux::IN)).expect("src -> demux");
            let pads = pipeline.preroll().expect("preroll").srcs;
            let video = Arc::new(Mutex::new(Recorded::default()));
            let sink = pipeline.add(RecSink { rec: Arc::clone(&video) });
            pipeline.link(pads[0].element.src(pads[0].pad), sink.sink(RecSink::IN)).expect("video");

            let control = pipeline.control();
            let mut run = pipeline.step(Arc::new(clock)).expect("step");
            assert!(!step_through(&mut run));
            assert!(
                video.lock().unwrap().bufs.is_empty(),
                "held push-mode fragmented demuxer must emit nothing before seek"
            );

            if source_only {
                control
                    .seek_bytes(Timestamp::ZERO, &[(src, 0, Timestamp::ZERO)])
                    .expect("source-only seek_bytes");
            } else {
                control.seek(seek_target, SeekMode::Accurate).expect("seek");
            }
            assert!(step_through(&mut run));
            let pts_list: Vec<u64> =
                video.lock().unwrap().bufs.iter().filter_map(|buf| buf.pts).collect();
            assert!(!pts_list.is_empty(), "seek must release hold and emit video frames");
            if source_only {
                assert_eq!(pts_list.len(), 46, "source-only seek to 0 must emit every video frame");
            } else if seek_target > Timestamp::ZERO {
                assert!(
                    pts_list[0] >= seek_target.0.saturating_sub(200_000_000),
                    "first pts {} must land near seek target {}",
                    pts_list[0],
                    seek_target.0
                );
            }
            let _ = run.finish();
        }
    }
}
