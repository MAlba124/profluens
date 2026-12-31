//! `tsdemux` on the ts fixtures against `ffprobe`, decoding, rollover, splices, segments, restarts.

#![cfg(feature = "ts_demux")]
#![allow(clippy::disallowed_methods)] // test fixtures

use std::sync::{Arc, Mutex};

use profluens_containers::tsdemux::TsDemux;
use profluens_core::batch::Inputs;
use profluens_core::buffer::BufferFlags;
use profluens_core::ctx::{Ctx, StreamKind};
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::format::{ConstraintDesc, FieldDesc, OfferDesc, Value};
use profluens_core::id::{ElementId, SinkPad, SrcPad};
use profluens_core::pipeline::Pipeline;
use profluens_core::time::Timestamp;
use profluens_core_elements::flow::Queue;
use profluens_libav::LibavAudioDec;
use profluens_libav::LibavH264Dec as H264Dec;

const SECOND: u64 = 1_000_000_000;

/// The crate's own fixtures first, then pf-ts's.
fn fixture_path(name: &str, ext: &str) -> String {
    let own = format!("{}/tests/fixtures/tsdemux/{name}.{ext}", env!("CARGO_MANIFEST_DIR"));
    match std::path::Path::new(&own).exists() {
        true => own,
        false => format!("{}/tests/fixtures/mpegts/{name}.{ext}", env!("CARGO_MANIFEST_DIR")),
    }
}

fn fixture(name: &str) -> Vec<u8> {
    let path = fixture_path(name, "ts");
    std::fs::read(&path).unwrap_or_else(|e| panic!("read {path}: {e}"))
}

#[derive(Clone, Copy, Debug)]
struct Packet {
    stream: usize,
    pts: i64,
    dts: i64,
    size: usize,
    key: bool,
}

fn packets(name: &str) -> Vec<Packet> {
    let path = fixture_path(name, "packets.csv");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    text.lines()
        .map(|line| {
            let f: Vec<&str> = line.split(',').collect();
            let num = |s: &str| s.parse::<i64>().unwrap_or_else(|_| panic!("{line}"));
            Packet {
                stream: num(f[0]) as usize,
                pts: num(f[1]),
                dts: num(f[2]),
                size: num(f[3]) as usize,
                key: f[5].contains('K'),
            }
        })
        .collect()
}

fn ns(ticks: i64, origin: i64) -> u64 {
    (i128::from(ticks) * 100_000 / 9 - i128::from(origin) * 100_000 / 9).max(0) as u64
}

static BYTES: [OfferDesc; 1] = [OfferDesc::any("bytes")];
static SRC_PADS: [PadDesc; 1] = [PadDesc { name: "src", offers: &BYTES }];
static SRC_DESC: ElementDesc = ElementDesc {
    name: "piecesrc",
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
struct Mark {
    reset: bool,
    stream_ns: Option<u64>,
}

struct PieceSrc {
    segments: Vec<(Option<Mark>, Vec<u8>)>,
    chunk: usize,
    at: (usize, usize),
}

impl PieceSrc {
    const OUT: SrcPad = SrcPad(0);

    fn file(data: Vec<u8>, chunk: usize) -> Self {
        Self { segments: vec![(None, data)], chunk, at: (0, 0) }
    }
}

impl Element for PieceSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC_DESC
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        let (segment, pos) = self.at;
        let Some((mark, bytes)) = self.segments.get(segment) else { return Ok(Flow::Eos) };
        let Some(mut buf) = ctx.try_alloc() else { return Ok(Flow::Ok) };
        let n = self.chunk.min(buf.memory.capacity()).min(bytes.len() - pos);
        buf.memory.as_mut_full()[..n].copy_from_slice(&bytes[pos..pos + n]);
        buf.memory.set_len(n);
        if let (0, Some(mark)) = (pos, mark) {
            buf.flags = BufferFlags::SEGMENT;
            if mark.reset {
                buf.flags |= BufferFlags::DISCONT;
            }
            buf.pts = mark.stream_ns.map_or(Timestamp::NONE, Timestamp);
        }
        ctx.out(Self::OUT).push(buf);
        self.at = if pos + n == bytes.len() { (segment + 1, 0) } else { (segment, pos + n) };
        Ok(Flow::Ok)
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if let (Event::FlushStart, Some(target)) = (event, ctx.seek_target()) {
            self.at = (0, target.to_byte as usize);
        }
        Ok(())
    }
}

static ANY: ConstraintDesc = ConstraintDesc::Any;
static AAC_FIELDS: [FieldDesc; 2] = [
    FieldDesc { field: "rate", allowed: ANY, preferred: None },
    FieldDesc { field: "channels", allowed: ANY, preferred: None },
];
static REC_OFFERS: [OfferDesc; 11] = [
    OfferDesc::any("h264/annexb"),
    OfferDesc::any("h265/annexb"),
    OfferDesc::any("mpeg1"),
    OfferDesc::any("mpeg2"),
    OfferDesc::any("mpeg4/asp"),
    OfferDesc::any("subtitle/dvb"),
    OfferDesc { family: "aac", fields: &AAC_FIELDS },
    OfferDesc::any("ac3"),
    OfferDesc::any("eac3"),
    OfferDesc::any("mp3"),
    OfferDesc::any("bytes"),
];
static REC_PADS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &REC_OFFERS }];
static REC_DESC: ElementDesc = ElementDesc {
    name: "recsink",
    sinks: &REC_PADS,
    srcs: &[],
    props: &[],
    sched: SchedHint::Active,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: None,
    io: false,
    couplings: &[],
};

#[derive(Default, Debug, Clone, PartialEq, Eq)]
struct Recorded {
    units: Vec<(Option<u64>, usize, u32)>,
    bytes: Vec<u8>,
    formats: Vec<(String, Option<i64>, Option<i64>)>,
}

struct RecSink {
    rec: Arc<Mutex<Recorded>>,
}

impl RecSink {
    const IN: SinkPad = SinkPad(0);
}

impl Element for RecSink {
    fn desc(&self) -> &'static ElementDesc {
        &REC_DESC
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let mut rec = self.rec.lock().unwrap();
        while let Some(buf) = inputs.pop() {
            rec.bytes.extend_from_slice(buf.memory.data());
            rec.units.push((buf.pts.nanos(), buf.memory.len(), buf.flags.0));
        }
        Ok(Flow::Ok)
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if let Event::FormatChange(format) = event {
            let int = |name: &str| match ctx.field_id(name).and_then(|id| format.get(id)) {
                Some(Value::Int(v)) => Some(v),
                _ => None,
            };
            let family = ctx.family_name(format.family).unwrap_or("?").to_string();
            self.rec.lock().unwrap().formats.push((family, int("rate"), int("channels")));
        }
        Ok(())
    }
}

fn run(
    src: PieceSrc,
    head: &[u8],
    select: Option<StreamKind>,
) -> Vec<(StreamKind, &'static str, Recorded)> {
    let mut p = Pipeline::new();
    let src = p.add(src);
    let demux = p.add(TsDemux::new(head.to_vec()));
    p.link(src.src(PieceSrc::OUT), demux.sink(TsDemux::IN)).expect("src to demux");
    p.set_select_all(select.is_none());
    let added = p.preroll().expect("preroll").srcs;
    let streams: Vec<(StreamKind, &'static str)> =
        p.streams(demux).iter().map(|s| (s.kind, s.codec)).collect();
    let mut pads: Vec<(usize, ElementId, SrcPad)> =
        added.iter().enumerate().map(|(n, a)| (n, a.element, a.pad)).collect();
    if let Some(kind) = select {
        for (n, (k, _)) in streams.iter().enumerate().filter(|(_, (k, _))| *k == kind) {
            let _ = k;
            pads.push((n, demux, p.select(demux, n as u32).expect("select")));
        }
    }
    let mut out = Vec::new();
    for (n, element, pad) in pads {
        let rec = Arc::new(Mutex::new(Recorded::default()));
        let sink = p.add(RecSink { rec: Arc::clone(&rec) });
        p.link(element.src(pad), sink.sink(RecSink::IN)).expect("pad to sink");
        out.push((n, rec));
    }
    p.run().expect("the run ends");
    out.into_iter()
        .map(|(n, rec)| (streams[n].0, streams[n].1, rec.lock().unwrap().clone()))
        .collect()
}

fn whole(name: &str, chunk: usize) -> Vec<(StreamKind, &'static str, Recorded)> {
    let data = fixture(name);
    run(PieceSrc::file(data.clone(), chunk), &data, None)
}

fn origin(of: &[Packet]) -> i64 {
    let first = |stream: usize| of.iter().find(|p| p.stream == stream).map(|p| p.dts);
    (0..4).filter_map(first).min().expect("a packet")
}

#[test]
fn h264_and_aac_leave_as_ffprobe_lists_them() {
    let theirs = packets("h264_aac");
    let base = origin(&theirs);
    let out = whole("h264_aac", 4096);
    assert_eq!(out.len(), 2);
    let (kind, codec, video) = &out[0];
    assert_eq!((*kind, *codec), (StreamKind::Video, "h264/annexb"));
    let rows: Vec<&Packet> = theirs.iter().filter(|p| p.stream == 0).collect();
    assert_eq!(video.units.len(), rows.len());
    for (ours, row) in video.units.iter().zip(&rows) {
        assert_eq!((ours.0, ours.1), (Some(ns(row.pts, base)), row.size), "{row:?}");
    }
    assert_eq!(video.formats, [("h264/annexb".to_string(), None, None)]);
    assert!(
        video.units[0].2 & BufferFlags::KEYFRAME.0 != 0,
        "the first picture is one to start at"
    );
    assert_eq!(&video.bytes[..4], [0, 0, 0, 1], "Annex B");

    let (kind, codec, audio) = &out[1];
    assert_eq!((*kind, *codec), (StreamKind::Audio, "aac"));
    let rows: Vec<&Packet> = theirs.iter().filter(|p| p.stream == 1).collect();
    assert_eq!(audio.formats, [("aac".to_string(), Some(48_000), Some(2))]);
    assert_eq!(audio.units[0].1, 2, "the config leads");
    assert!(audio.units[0].2 & BufferFlags::HEADER.0 != 0, "the config is the head");
    assert!(audio.units[1..].iter().all(|u| u.2 & BufferFlags::HEADER.0 == 0), "the units are not");
    assert_eq!(&audio.bytes[..2], [0x11, 0x90], "AAC-LC, 48 kHz, stereo");
    assert_eq!(audio.units.len(), rows.len() + 1);
    for (ours, row) in audio.units[1..].iter().zip(&rows) {
        assert_eq!(ours.1 + 7, row.size, "{row:?}");
        // Frames behind the first of a PES are stamped by samples since, ffprobe counts ticks.
        let at = ours.0.expect("stamped");
        assert!(at.abs_diff(ns(row.pts, base)) <= 1, "{at} against {row:?}");
    }
    assert_eq!(audio.units[1].0, Some(0), "the audio starts first, at zero");
}

#[test]
fn hevc_and_ac3_leave_as_ffprobe_lists_them() {
    for (name, family) in [("hevc_ac3", "ac3"), ("hevc_eac3_dvb", "eac3")] {
        let theirs = packets(name);
        let base = origin(&theirs);
        let out = whole(name, 4096);
        let (kind, codec, video) = &out[0];
        assert_eq!((*kind, *codec), (StreamKind::Video, "h265/annexb"));
        let rows: Vec<&Packet> = theirs.iter().filter(|p| p.stream == 0).collect();
        assert_eq!(video.units.len(), rows.len(), "{name}");
        for (ours, row) in video.units.iter().zip(&rows) {
            assert_eq!((ours.0, ours.1), (Some(ns(row.pts, base)), row.size), "{name} {row:?}");
        }
        let (kind, codec, audio) = &out[1];
        assert_eq!((*kind, *codec), (StreamKind::Audio, family));
        let rows: Vec<&Packet> = theirs.iter().filter(|p| p.stream == 1).collect();
        assert_eq!(audio.bytes.len(), rows.iter().map(|p| p.size).sum::<usize>(), "{name}");
        assert_eq!(audio.units[0].0, Some(ns(rows[0].pts, base)));
        assert_eq!(audio.formats.len(), 1);
        assert_eq!(audio.formats[0].0, family);
        assert_eq!(&audio.bytes[..2], [0x0B, 0x77], "an AC-3 sync word");
    }
}

#[test]
fn reordered_pictures_keep_their_presentation_times() {
    let theirs = packets("bframes");
    let base = origin(&theirs);
    let out = whole("bframes", 1000);
    let video = &out[0].2;
    assert_eq!(video.units.len(), theirs.len());
    for (ours, row) in video.units.iter().zip(&theirs) {
        assert_eq!((ours.0, ours.1), (Some(ns(row.pts, base)), row.size), "{row:?}");
    }
    assert!(theirs.iter().any(|p| p.pts != p.dts), "the fixture reorders");
    let stamps: Vec<u64> = video.units.iter().filter_map(|u| u.0).collect();
    assert!(stamps.windows(2).any(|w| w[1] < w[0]), "decode order is not presentation order");
}

#[test]
fn layer_two_audio_is_mp3() {
    let out = whole("audio_mp2", 4096);
    assert_eq!(
        (out[0].0, out[0].1),
        (StreamKind::Audio, "mp3"),
        "layer II is mp3 as in Matroska and MP4"
    );
    assert_eq!(out[0].2.bytes.len(), packets("audio_mp2").iter().map(|p| p.size).sum::<usize>());
}

#[test]
fn mpeg_video_leaves_as_ffprobe_lists_it() {
    for (name, family) in
        [("mpeg2", "mpeg2"), ("mpeg2_bframes", "mpeg2"), ("mpeg1", "mpeg1"), ("mpeg4", "mpeg4/asp")]
    {
        let theirs = packets(name);
        let base = origin(&theirs);
        let out = whole(name, 4096);
        assert_eq!(out.len(), 1, "{name}");
        let (kind, codec, video) = &out[0];
        assert_eq!((*kind, *codec), (StreamKind::Video, family), "{name}");
        assert_eq!(video.formats, [(family.to_string(), None, None)], "{name}");
        assert_eq!(video.units.len(), theirs.len(), "{name}");
        for (ours, row) in video.units.iter().zip(&theirs) {
            assert_eq!((ours.0, ours.1), (Some(ns(row.pts, base)), row.size), "{name} {row:?}");
            let key = ours.2 & BufferFlags::KEYFRAME.0 != 0;
            assert_eq!(key, row.key, "{name} {row:?}");
        }
        let keys = theirs.iter().filter(|p| p.key).count();
        assert!(keys >= 2, "{name} has {keys} keys");
        assert_eq!(&video.bytes[..4], [0, 0, 1, if family == "mpeg4/asp" { 0xB0 } else { 0xB3 }]);
    }
    assert!(packets("mpeg2_bframes").iter().any(|p| p.pts != p.dts), "the fixture reorders");
}

#[test]
fn mpeg_video_cut_anywhere_is_the_same() {
    for name in ["mpeg2_bframes", "mpeg4"] {
        let reference = whole(name, 1 << 20);
        for chunk in [1usize, 188, 1000] {
            assert_eq!(whole(name, chunk), reference, "{name} in pieces of {chunk}");
        }
    }
}

#[test]
fn dvb_subtitles_leave_whole_behind_their_page_ids() {
    let theirs = packets("dvbsub");
    let base = origin(&theirs);
    let out = whole("dvbsub", 4096);
    assert_eq!(out.len(), 2);
    assert_eq!((out[0].0, out[0].1), (StreamKind::Video, "mpeg2"));
    let (kind, codec, subs) = &out[1];
    assert_eq!((*kind, *codec), (StreamKind::Text, "subtitle/dvb"));
    assert_eq!(subs.formats, [("subtitle/dvb".to_string(), None, None)]);
    let rows: Vec<&Packet> = theirs.iter().filter(|p| p.stream == 1).collect();
    assert_eq!(subs.units.len(), rows.len() + 1, "the page ids lead");
    let head = subs.units[0];
    assert!(head.2 & BufferFlags::HEADER.0 != 0 && head.1 == 5, "{head:?}");
    // ffmpeg's subtitling_descriptor, page 1 for both, type 0x10, normal.
    assert_eq!(&subs.bytes[..5], [0, 1, 0, 1, 0x10]);
    let mut at = 5;
    for (ours, row) in subs.units[1..].iter().zip(&rows) {
        // ffprobe counts the segments alone.
        assert_eq!((ours.0, ours.1), (Some(ns(row.pts, base)), row.size + 3), "{row:?}");
        assert!(ours.2 & BufferFlags::HEADER.0 == 0);
        let unit = &subs.bytes[at..at + ours.1];
        assert_eq!(&unit[..3], [0x20, 0x00, 0x0F], "the whole PES data field, EN 300 743 table 3");
        assert_eq!(unit[unit.len() - 1], 0xFF, "with its end marker");
        at += ours.1;
    }
}

/// A DVB subtitle PES data field of a segment of each of `types`, each with `len` octets.
fn dvb_field(types: &[u8], len: usize) -> Vec<u8> {
    let mut field = vec![0x20, 0x00];
    for &kind in types {
        field.extend_from_slice(&[0x0F, kind, 0, 1, (len >> 8) as u8, len as u8]);
        field.extend(std::iter::repeat_n(kind, len));
    }
    field.push(0xFF);
    field
}

/// MPEG audio on 0x101, a unit every 24 ms for `ms`, and DVB subtitles on 0x102, each field sent
/// ahead of the audio unit at its first number of ms with its second as its stamp.
fn captioned_ts(ms: u64, fields: &[(u64, u64, Vec<u8>)]) -> Vec<u8> {
    let mut out = ts_section(0, &[0, 0, 0, 0, 1, 0xC1, 0, 0, 0, 1, 0xF0, 0x00]);
    let map = [2, 0, 0, 0, 1, 0xC1, 0, 0, 0xE1, 0x01, 0xF0, 0, 0x03, 0xE1, 0x01, 0xF0, 0];
    let subtitling = [0x59, 8, b'e', b'n', b'g', 0x10, 0, 1, 0, 1];
    let entry = [0x06, 0xE1, 0x02, 0xF0, subtitling.len() as u8];
    out.extend(ts_section(0x1000, &[&map[..], &entry, &subtitling].concat()));
    let (mut audio, mut text) = (0, 0);
    let mut fields = fields.iter().peekable();
    for at in (0..ms).step_by(24) {
        while let Some((_, pts, field)) = fields.next_if(|field| field.0 <= at) {
            let pes = pes_with_pts(0xBD, 900_000 + pts * 90, field, true);
            pes_packets(&mut out, 0x102, &mut text, &pes);
        }
        let pes = pes_with_pts(0xC0, 900_000 + at * 90, &[0x55; 100], true);
        pes_packets(&mut out, 0x101, &mut audio, &pes);
    }
    out
}

/// A display set in several PES packets of one stamp (EN 300 743) goes out whole once its end
/// segment came, or without one at the next stamp, a little past its own or at the end.
#[test]
fn a_dvb_display_set_in_several_packets_goes_out_whole() {
    const MS: u64 = 1_000_000;
    let captions = |ms: u64, fields: &[(u64, u64, Vec<u8>)]| {
        let file = captioned_ts(ms, fields);
        [188, 4096].map(|chunk| {
            let out = run(PieceSrc::file(file.clone(), chunk), &file, None);
            let subs = &out[1].2;
            let mut at = subs.units[0].1;
            let took = |&(pts, len, _): &(Option<u64>, usize, u32)| {
                at += len;
                (pts.unwrap() / MS, subs.bytes[at - len..at].to_vec())
            };
            subs.units[1..].iter().map(took).collect::<Vec<_>>()
        })
    };
    let whole = dvb_field(&[0x10, 0x11, 0x12, 0x13, 0x80], 200);
    let parts = |at: u64, pts: u64| {
        [&[0x10, 0x11][..], &[0x12], &[0x13, 0x80]].map(|types| (at, pts, dvb_field(types, 200)))
    };
    let fields = [&parts(240, 480)[..], &[(960, 1200, whole.clone())], &parts(1440, 1440)].concat();
    for got in captions(2_400, &fields) {
        assert_eq!(got, [(480, whole.clone()), (1200, whole.clone()), (1440, whole.clone())]);
    }

    let open = |at: u64, pts: u64, kind: u8| (at, pts, dvb_field(&[0x10, kind], 50));
    let fields = [open(240, 480, 0x11), open(264, 600, 0x12), open(288, 600, 0x13)];
    for got in captions(960, &fields) {
        let each = fields.clone().map(|(_, pts, field)| (pts, field));
        assert_eq!(got, each, "no end segment and another stamp, the stream has none then");
    }
    // the sound is stamped ahead of what arrives beside it
    let slow = [open(1200, 1300, 0x11), (2000, 1300, dvb_field(&[0x80], 0))];
    for got in captions(2_400, &slow) {
        let mut whole = dvb_field(&[0x10, 0x11], 50);
        whole.splice(whole.len() - 1.., dvb_field(&[0x80], 0).split_off(2));
        assert_eq!(got, [(1300, whole)], "the rest comes 700 ms of sound past the stamp");
    }
    let late = [open(240, 480, 0x11), (1800, 480, dvb_field(&[0x80], 0))];
    for got in captions(2_400, &late) {
        assert_eq!(got, late.clone().map(|(_, pts, field)| (pts, field)), "well past its stamp");
    }
    for got in captions(480, &[open(240, 480, 0x11)]) {
        assert_eq!(got, [(480, dvb_field(&[0x10, 0x11], 50))], "the end");
    }
    // a field that does not read as segments is no part of one
    let odd = [open(240, 480, 0x11), (240, 480, vec![0x20, 0, 0x0F, 0x80, 0, 1, 9, 9, 0xFF])];
    for got in captions(960, &odd) {
        assert_eq!(got, odd.clone().map(|(_, pts, field)| (pts, field)), "cut short");
    }
}

/// The stamp in ms and the bytes of each unit behind the page ids.
fn sets_of(subs: &Recorded) -> Vec<(u64, Vec<u8>)> {
    let mut at = 0;
    let took = subs.units.iter().map(|&(pts, len, flags)| {
        at += len;
        (pts.unwrap_or(0) / 1_000_000, flags, subs.bytes[at - len..at].to_vec())
    });
    took.filter(|unit| unit.1 & BufferFlags::HEADER.0 == 0).map(|unit| (unit.0, unit.2)).collect()
}

/// The start of a display set is dropped with the PID it came on, and what the new one has is no
/// rest of it.
#[test]
fn a_dvb_stream_moved_inside_a_display_set_starts_anew() {
    let rest = dvb_field(&[0x13, 0x80], 50);
    let whole = dvb_field(&[0x10, 0x80], 50);
    for (pts, behind) in [(480, rest), (720, whole)] {
        let fields = [(240, 480, dvb_field(&[0x10, 0x11], 50)), (288, pts, behind.clone())];
        let file = captioned_ts(960, &fields);
        let starts = |packet: &[u8]| packet[1] == 0x41 && packet[2] == 0x02;
        let packets = file.as_chunks::<188>().0;
        let cut = packets.iter().enumerate().filter(|(_, packet)| starts(&packet[..])).nth(1);
        let cut = cut.expect("the second field").0 * 188;
        // the tables lead again, one version on
        let tail = moved(&[&file[..2 * 188], &file[cut..]].concat(), 0x102, 0x103);
        for chunk in [188, 4096] {
            let src = PieceSrc::file([&file[..cut], &tail].concat(), chunk);
            let out = run(src, &file, None);
            assert_eq!(sets_of(&out[1].2), [(pts, behind.clone())], "{pts} ms in {chunk}");
        }
    }
}

/// A sink linked anew inside a display set gets none of the start read ahead of it.
#[test]
fn a_dvb_track_linked_anew_inside_a_display_set_starts_anew() {
    use profluens_core::clock::MockClock;
    use profluens_core::topology::Leave;
    let whole = dvb_field(&[0x10, 0x80], 50);
    let fields = [(240, 480, dvb_field(&[0x10, 0x11], 50)), (432, 720, whole.clone())];
    let file = captioned_ts(960, &fields);
    let clock = MockClock::starting_at(Timestamp::from_secs(1));
    let debug = profluens_core::log::DebugSpec::default();
    let mut p = Pipeline::with(debug, false, Arc::new(clock.clone()));
    let src = p.add(PieceSrc::file(file.clone(), 188));
    let demux = p.add(TsDemux::new(file));
    p.link(src.src(PieceSrc::OUT), demux.sink(TsDemux::IN)).expect("src to demux");
    p.set_select_all(false);
    p.preroll().expect("preroll");
    let (sound, before, after) = (Arc::default(), Arc::default(), Arc::default());
    let pad = p.select(demux, 0).expect("select the sound");
    let sink = p.add(RecSink { rec: Arc::clone(&sound) });
    p.link(demux.src(pad), sink.sink(RecSink::IN)).expect("pad to sink");
    let pad = p.select(demux, 1).expect("select the captions");
    let old = p.add(RecSink { rec: Arc::clone(&before) });
    p.link(demux.src(pad), old.sink(RecSink::IN)).expect("pad to sink");
    let mut run = p.step(Arc::new(clock)).expect("step");
    let pass = |run: &mut profluens_core::sched::Stepped| {
        run.service();
        let group = (0..run.groups()).find(|group| run.ready(*group)).expect("a ready group");
        run.pass(group).expect("pass");
    };
    let heard = |sound: &Arc<Mutex<Recorded>>| sound.lock().unwrap().units.len();
    // the start of the set is read and its rest is not
    while heard(&sound) < 12 {
        pass(&mut run);
    }
    p.remove(old, Leave::Cut).expect("remove");
    let sink = p.add(RecSink { rec: Arc::clone(&after) });
    p.link(demux.src(pad), sink.sink(RecSink::IN)).expect("pad to sink");
    p.commit().expect("commit");
    while p.changing() {
        pass(&mut run);
    }
    assert!(heard(&sound) < 18, "the link is made ahead of the next set");
    assert!(step_through(&mut run), "the run ends");
    run.finish().expect("finish");
    assert_eq!(sets_of(&before.lock().unwrap()), []);
    assert_eq!(sets_of(&after.lock().unwrap()), [(720, whole)]);
}

#[test]
fn timestamps_go_on_across_the_rollover() {
    let theirs = packets("wrap");
    assert!(origin(&theirs) < 0 && theirs.iter().any(|p| p.dts > 0));
    let theirs: Vec<Packet> = theirs
        .iter()
        .map(|p| Packet { pts: p.pts + (1 << 33), dts: p.dts + (1 << 33), ..*p })
        .collect();
    let base = origin(&theirs);
    let out = whole("wrap", 4096);
    let video = &out[0].2;
    let rows: Vec<&Packet> = theirs.iter().filter(|p| p.stream == 0).collect();
    assert_eq!(video.units.len(), rows.len());
    for (ours, row) in video.units.iter().zip(&rows) {
        assert_eq!((ours.0, ours.1), (Some(ns(row.pts, base)), row.size), "{row:?}");
    }
    let last = video.units.iter().filter_map(|u| u.0).max().unwrap();
    assert!(last > SECOND && last < 3 * SECOND, "two seconds of video, {last}");
}

#[test]
fn how_the_input_is_cut_changes_nothing() {
    for name in ["h264_aac", "hevc_ac3", "wrap"] {
        let reference = whole(name, 1 << 20);
        for chunk in [1usize, 7, 188, 1000, 4096] {
            assert_eq!(whole(name, chunk), reference, "{name} in pieces of {chunk}");
        }
    }
}

#[test]
fn only_what_is_selected_is_put_out() {
    let data = fixture("h264_aac");
    let all = run(PieceSrc::file(data.clone(), 4096), &data, None);
    let audio = run(PieceSrc::file(data.clone(), 4096), &data, Some(StreamKind::Audio));
    assert_eq!(audio.len(), 1);
    assert_eq!(audio[0], all[1], "the audio is what it is with the video beside it");
}

#[test]
fn a_stream_spliced_onto_itself_goes_on_from_where_it_was() {
    let data = fixture("h264_aac");
    let twice = [data.clone(), data.clone()].concat();
    let once = run(PieceSrc::file(data.clone(), 4096), &data, None);
    let out = run(PieceSrc::file(twice, 4096), &data, None);
    let (first, both) = (&once[0].2.units, &out[0].2.units);
    assert!(both.len() >= 2 * first.len() - 1 && both.len() <= 2 * first.len());
    let stamps: Vec<u64> = both.iter().filter_map(|u| u.0).collect();
    assert!(stamps.windows(2).all(|w| w[0] <= w[1]), "no B-frames, so the stamps ascend");
    let end = first.last().unwrap().0.unwrap();
    let second = stamps[first.len()];
    assert!(second >= end && second <= end + SECOND / 5, "{second} behind {end}");
    assert!(*stamps.last().unwrap() > 2 * end - SECOND / 2);
}

#[test]
fn a_segment_lands_where_its_source_says() {
    let data = fixture("h264_aac");
    let theirs = packets("h264_aac");
    let first_seen = origin(&theirs);
    let at = |stream_ns| Some(Mark { reset: true, stream_ns: Some(stream_ns) });
    let segments = vec![(at(4 * SECOND), data.clone()), (at(10 * SECOND), data.clone())];
    let out = run(PieceSrc { segments, chunk: 3000, at: (0, 0) }, &data, None);
    let video = &out[0].2.units;
    let rows: Vec<&Packet> = theirs.iter().filter(|p| p.stream == 0).collect();
    assert_eq!(video.len(), 2 * rows.len());
    for (n, (ours, row)) in video.iter().zip(rows.iter().chain(&rows)).enumerate() {
        let start = if n < rows.len() { 4 * SECOND } else { 10 * SECOND };
        assert_eq!(ours.0, Some(start + ns(row.pts, first_seen)), "unit {n}");
    }
    assert_eq!(out[1].2.formats.len(), 1, "an unchanged format is sent on once");
    let configs = out[1].2.units.iter().filter(|u| u.1 == 2).count();
    assert_eq!(configs, 2, "the config leads each stretch");
}

#[test]
fn a_segment_with_no_time_goes_on_in_the_stretch_it_is_in() {
    let data = fixture("h264_aac");
    let half = (data.len() / 2 / 188) * 188;
    let mark = |reset| Some(Mark { reset, stream_ns: None });
    let start = Some(Mark { reset: true, stream_ns: Some(0) });
    let reference = run(
        PieceSrc { segments: vec![(start, data.clone())], chunk: 4096, at: (0, 0) },
        &data,
        None,
    );
    let segments = vec![(start, data[..half].to_vec()), (mark(false), data[half..].to_vec())];
    let out = run(PieceSrc { segments, chunk: 4096, at: (0, 0) }, &data, None);
    assert_eq!(out, reference);
}

#[test]
fn the_page_ids_lead_once_across_spliced_segments() {
    let data = fixture("dvbsub");
    let at = |stream_ns| Some(Mark { reset: true, stream_ns: Some(stream_ns) });
    let segments = vec![(at(0), data.clone()), (at(10 * SECOND), data.clone())];
    let out = run(PieceSrc { segments, chunk: 3000, at: (0, 0) }, &data, None);
    let subs = &out[1].2;
    assert_eq!(out[1].1, "subtitle/dvb");
    let heads: Vec<usize> =
        (0..subs.units.len()).filter(|n| subs.units[*n].2 & BufferFlags::HEADER.0 != 0).collect();
    // A decoder past a splice is not waiting for them and would read them as a broken set.
    assert_eq!(heads, [0], "{:?}", subs.units);
    assert_eq!(subs.units.len(), 1 + 2 * 4);
}

static RAW_PADS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &RAW_OFFERS }];
static RAW_OFFERS: [OfferDesc; 3] =
    [OfferDesc::any("video/raw"), OfferDesc::any("audio/raw"), OfferDesc::any("subtitle/bitmap")];
static RAW_DESC: ElementDesc = ElementDesc {
    name: "rawsink",
    sinks: &RAW_PADS,
    srcs: &[],
    props: &[],
    sched: SchedHint::Active,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: None,
    io: false,
    couplings: &[],
};

struct RawSink {
    rec: Arc<Mutex<Recorded>>,
}

impl Element for RawSink {
    fn desc(&self) -> &'static ElementDesc {
        &RAW_DESC
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let mut rec = self.rec.lock().unwrap();
        while let Some(buf) = inputs.pop() {
            rec.units.push((buf.pts.nanos(), buf.memory.len(), buf.flags.0));
            rec.bytes.extend_from_slice(buf.memory.data());
        }
        Ok(Flow::Ok)
    }
}

/// Each stream through a queue and its decoder into a [`RawSink`], none for a stream left out.
/// The queue makes a passive decoder a group of its own beside the others.
fn decode(
    name: &str,
    chunk: usize,
    decoders: impl Fn(&mut Pipeline, StreamKind) -> Option<(ElementId, SinkPad, SrcPad)>,
) -> Vec<(StreamKind, Recorded)> {
    let data = fixture(name);
    let mut p = Pipeline::new();
    let src = p.add(PieceSrc::file(data.clone(), chunk));
    let demux = p.add(TsDemux::new(data));
    p.link(src.src(PieceSrc::OUT), demux.sink(TsDemux::IN)).expect("src to demux");
    p.set_select_all(false);
    p.preroll().expect("preroll");
    let kinds: Vec<StreamKind> = p.streams(demux).iter().map(|s| s.kind).collect();
    let mut out = Vec::new();
    for (n, kind) in kinds.into_iter().enumerate() {
        let Some((dec, dec_in, dec_out)) = decoders(&mut p, kind) else { continue };
        let pad = p.select(demux, n as u32).expect("select");
        let rec = Arc::new(Mutex::new(Recorded::default()));
        let sink = p.add(RawSink { rec: Arc::clone(&rec) });
        let queue = p.add(Queue::new());
        p.link(demux.src(pad), queue.sink(Queue::IN)).expect("demux to queue");
        p.link(queue.src(Queue::OUT), dec.sink(dec_in)).expect("queue to decoder");
        p.link(dec.src(dec_out), sink.sink(SinkPad(0))).expect("decoder to sink");
        out.push((kind, rec));
    }
    p.run().expect("the run ends");
    let mut warnings = Vec::new();
    while let Some(message) = p.bus().try_recv() {
        if let profluens_core::bus::BusMessage::Warning { error, .. } = message {
            warnings.push(error.to_string());
        }
    }
    assert!(warnings.is_empty(), "{name} {warnings:?}");
    out.into_iter().map(|(kind, rec)| (kind, rec.lock().unwrap().clone())).collect()
}

#[test]
fn mpeg_video_decodes() {
    use profluens_libav::{LibavMpeg2Dec, LibavMpeg4Dec};
    for name in ["mpeg1", "mpeg2_bframes", "mpeg4"] {
        let out = decode(name, 777, |p, kind| {
            (kind == StreamKind::Video).then(|| match name {
                "mpeg4" => (p.add(LibavMpeg4Dec::new()), LibavMpeg4Dec::IN, LibavMpeg4Dec::OUT),
                _ => (p.add(LibavMpeg2Dec::new()), LibavMpeg2Dec::IN, LibavMpeg2Dec::OUT),
            })
        });
        let pictures = &out[0].1;
        assert_eq!(pictures.units.len(), 50, "{name}, two seconds at 25 pictures a second");
        assert!(pictures.units.iter().all(|u| u.1 == 128 * 96 * 3 / 2), "{name}");
        let stamps: Vec<u64> = pictures.units.iter().filter_map(|u| u.0).collect();
        assert_eq!(stamps.len(), 50, "{name}");
        assert!(stamps.windows(2).all(|w| w[1] == w[0] + SECOND / 25), "{name} {stamps:?}");
    }
}

#[test]
fn dvb_subtitles_decode_to_bitmaps_over_mpeg2() {
    use profluens_libav::LibavMpeg2Dec;
    use profluens_text::DvbSubDec;
    let theirs = packets("dvbsub");
    let base = origin(&theirs);
    let first_cue = theirs.iter().find(|p| p.stream == 1).expect("a cue").pts;
    let out = decode("dvbsub", 1000, |p, kind| match kind {
        StreamKind::Video => {
            Some((p.add(LibavMpeg2Dec::new()), LibavMpeg2Dec::IN, LibavMpeg2Dec::OUT))
        }
        StreamKind::Text => Some((p.add(DvbSubDec::new()), DvbSubDec::IN, DvbSubDec::OUT)),
        _ => None,
    });
    assert_eq!(out.len(), 2);
    assert_eq!(out[0].1.units.len(), 150, "six seconds of pictures");
    let (kind, subs) = &out[1];
    assert_eq!(*kind, StreamKind::Text);
    let mut at = 0;
    let mut shown = Vec::new();
    for unit in &subs.units {
        let ds =
            profluens_text::pgs::decode_bitmap(&subs.bytes[at..at + unit.1]).expect("a bitmap");
        at += unit.1;
        shown.push((unit.0.expect("timed"), ds));
    }
    let shows: Vec<&(u64, _)> = shown.iter().filter(|(_, ds)| !ds.is_clear()).collect();
    assert_eq!((shown.len(), shows.len()), (4, 2), "two cues, a clear behind each");
    let (pts, ds) = shows[0];
    assert_eq!(*pts, ns(first_cue, base));
    assert_eq!((ds.x, ds.y, ds.width, ds.height), (260, 480, 200, 40));
    assert_eq!((ds.video_width, ds.video_height), (720, 576), "the authoring grid");
    assert_eq!(shown[1].0 - shown[0].0, 2 * SECOND, "the clear two seconds on");
    assert_eq!(shows[1].0 - shows[0].0, 3 * SECOND);
    // Index 1 is white in the cue's palette.
    let ink = ds.rgba.as_chunks::<4>().0.iter().filter(|p| p[3] > 0).count();
    assert_eq!(ink, 200 * 40, "the whole box is inked");
}

#[test]
fn the_streams_decode() {
    let data = fixture("h264_aac");
    for chunk in [777usize, 1 << 16] {
        let mut p = Pipeline::new();
        let src = p.add(PieceSrc::file(data.clone(), chunk));
        let demux = p.add(TsDemux::new(data.clone()));
        p.link(src.src(PieceSrc::OUT), demux.sink(TsDemux::IN)).expect("src to demux");
        let added = p.preroll().expect("preroll").srcs;
        let (pictures, sound) =
            (Arc::new(Mutex::new(Recorded::default())), Arc::new(Mutex::new(Recorded::default())));
        let video = p.add(H264Dec::new());
        let video_sink = p.add(RawSink { rec: Arc::clone(&pictures) });
        p.link(added[0].element.src(added[0].pad), video.sink(H264Dec::IN))
            .expect("demux to h264dec");
        p.link(video.src(H264Dec::OUT), video_sink.sink(SinkPad(0))).expect("h264dec to sink");
        let audio = p.add(LibavAudioDec::aac());
        let audio_sink = p.add(RawSink { rec: Arc::clone(&sound) });
        p.link(added[1].element.src(added[1].pad), audio.sink(LibavAudioDec::IN))
            .expect("demux to libavaacdec");
        p.link(audio.src(LibavAudioDec::OUT), audio_sink.sink(SinkPad(0)))
            .expect("libavaacdec to sink");
        p.run().expect("the run ends");

        let pictures = pictures.lock().unwrap();
        assert_eq!(pictures.units.len(), 30, "two seconds at 15 pictures a second");
        assert!(pictures.units.iter().all(|u| u.1 == 128 * 96 * 3 / 2));
        let stamps: Vec<u64> = pictures.units.iter().filter_map(|u| u.0).collect();
        assert!(stamps.windows(2).all(|w| w[0] < w[1]));
        let sound = sound.lock().unwrap();
        let octets: usize = sound.units.iter().map(|u| u.1).sum();
        assert!(octets > 0 && sound.units.len() > 20, "{} buffers of sound", sound.units.len());
    }
}

struct SoundSink {
    formats: Arc<Mutex<Vec<(i64, usize)>>>,
}

static SOUND_FIELDS: [FieldDesc; 2] = [
    FieldDesc { field: "rate", allowed: ANY, preferred: None },
    FieldDesc { field: "channels", allowed: ANY, preferred: None },
];
static SOUND_OFFERS: [OfferDesc; 1] = [OfferDesc { family: "audio/raw", fields: &SOUND_FIELDS }];
static SOUND_PADS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &SOUND_OFFERS }];
static SOUND_DESC: ElementDesc = ElementDesc {
    name: "soundsink",
    sinks: &SOUND_PADS,
    srcs: &[],
    props: &[],
    sched: SchedHint::Active,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: None,
    io: false,
    couplings: &[],
};

impl Element for SoundSink {
    fn desc(&self) -> &'static ElementDesc {
        &SOUND_DESC
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let mut formats = self.formats.lock().unwrap();
        while inputs.pop().is_some() {
            if let Some(last) = formats.last_mut() {
                last.1 += 1;
            }
        }
        Ok(Flow::Ok)
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if let Event::FormatChange(format) = event
            && let Some(Value::Int(rate)) = ctx.field_id("rate").and_then(|id| format.get(id))
        {
            self.formats.lock().unwrap().push((rate, 0));
        }
        Ok(())
    }
}

#[test]
fn sound_that_changes_its_rate_at_a_splice_is_decoded_on_at_the_new_one() {
    let first = fixture("h264_aac");
    let path = format!("{}/tests/fixtures/tsdemux/aac_24k.ts", env!("CARGO_MANIFEST_DIR"));
    let second = std::fs::read(&path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    let mark = |at| Some(Mark { reset: true, stream_ns: Some(at) });
    let segments = vec![
        (mark(0), first.clone()),
        (mark(2 * SECOND), second),
        (mark(3 * SECOND), first.clone()),
    ];
    let mut p = Pipeline::new();
    let src = p.add(PieceSrc { segments, chunk: 4096, at: (0, 0) });
    let demux = p.add(TsDemux::new(first));
    p.link(src.src(PieceSrc::OUT), demux.sink(TsDemux::IN)).expect("src to demux");
    p.set_select_all(false);
    p.preroll().expect("preroll");
    let sound = p
        .streams(demux)
        .iter()
        .position(|s| s.kind == StreamKind::Audio)
        .expect("a stream of sound");
    let pad = p.select(demux, sound as u32).expect("select");
    let dec = p.add(LibavAudioDec::aac());
    let formats = Arc::new(Mutex::new(Vec::new()));
    let sink = p.add(SoundSink { formats: Arc::clone(&formats) });
    p.link(demux.src(pad), dec.sink(LibavAudioDec::IN)).expect("demux to libavaacdec");
    p.link(dec.src(LibavAudioDec::OUT), sink.sink(SinkPad(0))).expect("libavaacdec to sink");
    p.run().expect("the run ends");
    let mut warnings = Vec::new();
    while let Some(message) = p.bus().try_recv() {
        if let profluens_core::bus::BusMessage::Warning { error, .. } = message {
            warnings.push(error.to_string());
        }
    }
    assert!(warnings.is_empty(), "{warnings:?}");
    let formats = formats.lock().unwrap().clone();
    let rates: Vec<i64> = formats.iter().map(|f| f.0).collect();
    assert_eq!(rates, [48_000, 24_000, 48_000]);
    assert!((90..=96).contains(&formats[0].1), "{formats:?}");
    assert!((20..=26).contains(&formats[1].1), "{formats:?}");
    assert!((90..=96).contains(&formats[2].1), "{formats:?}");
}

/// Keeps every buffer it takes until it is taken out, a sink whose link waits.
struct Hold {
    rec: Arc<Mutex<Recorded>>,
    kept: Vec<profluens_core::buffer::Buffer>,
}

impl Element for Hold {
    fn desc(&self) -> &'static ElementDesc {
        &REC_DESC
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let mut rec = self.rec.lock().unwrap();
        while let Some(buf) = inputs.pop() {
            rec.units.push((buf.pts.nanos(), buf.memory.len(), buf.flags.0));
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

/// An audio sink that keeps its frames dries the pool, and the demuxer parks the next unit it
/// read, of the audio or of the video. The audio moved to another sink with a restart starts at
/// the first unit behind the restart, behind its config, not at a frame it parked ahead, and the
/// video loses no picture it parked and gets none twice, also with the audio moved on again
/// right behind. The pool sizes park a unit of each.
#[test]
fn a_restart_drops_what_the_track_parked_and_the_other_tracks_keep_theirs() {
    use profluens_core::clock::MockClock;
    use profluens_core::topology::Leave;
    let data = fixture("h264_aac");
    let mut whole = Pipeline::new();
    let src = whole.add(PieceSrc::file(data.clone(), 1880));
    let demux = whole.add(TsDemux::new(data.clone()));
    whole.link(src.src(PieceSrc::OUT), demux.sink(TsDemux::IN)).expect("src to demux");
    whole.set_select_all(false);
    whole.preroll().expect("preroll");
    let (video_all, audio_all) = (Arc::default(), Arc::default());
    for (stream, rec) in [(0, &video_all), (1, &audio_all)] {
        let pad = whole.select(demux, stream).expect("select");
        let sink = whole.add(RecSink { rec: Arc::clone(rec) });
        whole.link(demux.src(pad), sink.sink(RecSink::IN)).expect("pad to sink");
    }
    whole.run().expect("the run ends");
    let index = whole.index(demux).expect("an index grown to the end");
    let (video_all, audio_all) = (video_all.lock().unwrap().clone(), audio_all.lock().unwrap());
    // The first frame of each audio PES as ffprobe lists it, and where the PES starts.
    let theirs = std::fs::read_to_string(fixture_path("h264_aac", "packets.csv")).expect("csv");
    let base = origin(&packets("h264_aac"));
    let starts: Vec<(u64, u64)> = theirs
        .lines()
        .map(|line| line.split(',').collect::<Vec<_>>())
        .filter(|f| f[0] == "1" && f[4] != "N/A")
        .map(|f| (f[4].parse().expect("pos"), ns(f[1].parse().expect("pts"), base)))
        .collect();

    for (slots, twice) in (40..48).chain(64..72).flat_map(|n| [(n, false), (n, true)]) {
        let case = format!("{slots} slots, moved twice {twice}");
        let clock = MockClock::starting_at(Timestamp::from_secs(1));
        let debug = profluens_core::log::DebugSpec::default();
        let mut p = Pipeline::with(debug, false, Arc::new(clock.clone()));
        p.set_pool(4096, slots);
        p.set_select_all(false);
        let src = p.add(PieceSrc::file(data.clone(), 1880));
        let demux = p.add(TsDemux::new(data.clone()));
        p.link(src.src(PieceSrc::OUT), demux.sink(TsDemux::IN)).expect("src to demux");
        p.preroll().expect("preroll");
        let (video, held, mut moved) = (Arc::default(), Arc::default(), Arc::default());
        let pad = p.select(demux, 0).expect("select the video");
        let sink = p.add(RecSink { rec: Arc::clone(&video) });
        p.link(demux.src(pad), sink.sink(RecSink::IN)).expect("pad to sink");
        let pad = p.select(demux, 1).expect("select the audio");
        let hold = p.add(Hold { rec: Arc::clone(&held), kept: Vec::new() });
        p.link(demux.src(pad), hold.sink(RecSink::IN)).expect("pad to hold");
        let mut run = p.step(Arc::new(clock)).expect("step");
        assert!(!step_through(&mut run), "the pool runs dry, {case}");

        let position = held.lock().unwrap().units.last().and_then(|u| u.0).expect("held");
        let (byte, at) = index.restart_for(1, Timestamp(position)).expect("a restart");
        p.remove(hold, Leave::Cut).expect("remove");
        let sink = p.add(RecSink { rec: Arc::clone(&moved) });
        p.link(demux.src(pad), sink.sink(RecSink::IN)).expect("pad to sink");
        p.commit_at(Timestamp(position), &[(src, byte, at), (demux, byte, at)]).expect("commit");
        if twice {
            // The audio moves on again before the video read past what it put out.
            while p.changing() {
                run.service();
                if let Some(g) = (0..run.groups()).find(|g| run.ready(*g)) {
                    run.pass(g).expect("pass");
                }
            }
            p.remove(sink, Leave::Cut).expect("remove");
            moved = Arc::default();
            let sink = p.add(RecSink { rec: Arc::clone(&moved) });
            p.link(demux.src(pad), sink.sink(RecSink::IN)).expect("pad to sink");
            let targets = [(src, byte, at), (demux, byte, at)];
            p.commit_at(Timestamp(position), &targets).expect("commit");
        }
        assert!(step_through(&mut run), "the run ends, {case}");
        run.finish().expect("finish");

        let video = video.lock().unwrap();
        assert_eq!(video.units, video_all.units, "every picture once, {case}");
        let moved = moved.lock().unwrap();
        let head = moved.units.first().copied().expect("the config");
        assert!(head.2 & BufferFlags::HEADER.0 != 0, "the config leads, {case}");
        let &(_, first) = starts.iter().find(|(pos, _)| *pos >= byte).expect("a PES behind");
        let frame = |u: &(Option<u64>, usize, u32)| u.2 & BufferFlags::HEADER.0 == 0;
        let at_first = |u: &(Option<u64>, usize, u32)| u.0.is_some_and(|t| t.abs_diff(first) <= 1);
        let from = audio_all.units.iter().position(|u| frame(u) && at_first(u));
        let from = from.expect("the frame in the whole run");
        assert_eq!(moved.units[1..], audio_all.units[from..], "on from the restart, {case}");
        eprintln!("{case}: position {position}, restart {byte} at {at:?}");
    }
}

/// `ts` with every PCR, PTS and DTS `by` ticks later, modulo 2^33.
fn shifted(ts: &[u8], by: u64) -> Vec<u8> {
    const M: u64 = 1 << 33;
    let stamp = |b: &mut [u8]| {
        let old = u64::from(b[0] >> 1 & 7) << 30
            | u64::from(b[1]) << 22
            | u64::from(b[2] >> 1) << 15
            | u64::from(b[3]) << 7
            | u64::from(b[4] >> 1);
        let v = (old + by) % M;
        b[0] = (b[0] & 0xF0) | ((v >> 29) as u8 & 0x0E) | 1;
        b[1] = (v >> 22) as u8;
        b[2] = ((v >> 14) as u8 & 0xFE) | 1;
        b[3] = (v >> 7) as u8;
        b[4] = ((v << 1) as u8) | 1;
    };
    let mut out = ts.to_vec();
    for p in out.as_chunks_mut::<188>().0 {
        let field = (p[3] >> 4) & 3;
        let mut payload = 4;
        if field & 2 != 0 {
            if p[4] >= 7 && p[5] & 0x10 != 0 {
                let base = u64::from(p[6]) << 25
                    | u64::from(p[7]) << 17
                    | u64::from(p[8]) << 9
                    | u64::from(p[9]) << 1
                    | u64::from(p[10] >> 7);
                let v = (base + by) % M;
                p[6..10].copy_from_slice(&((v >> 1) as u32).to_be_bytes());
                p[10] = (p[10] & 0x7F) | ((v as u8 & 1) << 7);
            }
            payload = 5 + usize::from(p[4]);
        }
        let start = p[1] & 0x40 != 0;
        let pes = &mut p[payload.min(188)..];
        if field & 1 == 0 || !start || pes.len() < 19 || pes[..3] != [0, 0, 1] {
            continue;
        }
        let flags = pes[7] >> 6;
        if flags & 2 != 0 {
            stamp(&mut pes[9..14]);
        }
        if flags == 3 {
            stamp(&mut pes[14..19]);
        }
    }
    out
}

/// A file whose clock restarts midway, its first part 10 h on as `-output_ts_offset` writes it.
/// Each keyframe sought to after the read went past the restart stamps as the whole run did.
#[test]
fn a_seek_across_a_clock_reset_stamps_as_the_read_did() {
    use profluens_core::clock::MockClock;
    let data = fixture("h264_aac");
    let file = [shifted(&data, 36_000 * 90_000), data.clone()].concat();
    let pipeline = |p: &mut Pipeline| {
        let src = p.add(PieceSrc::file(file.clone(), 1880));
        let demux = p.add(TsDemux::new(file.clone()));
        p.link(src.src(PieceSrc::OUT), demux.sink(TsDemux::IN)).expect("src to demux");
        p.set_select_all(false);
        p.preroll().expect("preroll");
        let rec = Arc::new(Mutex::new(Recorded::default()));
        for stream in [0, 1] {
            let pad = p.select(demux, stream).expect("select");
            let rec = if stream == 0 { Arc::clone(&rec) } else { Arc::default() };
            let sink = p.add(RecSink { rec });
            p.link(demux.src(pad), sink.sink(RecSink::IN)).expect("pad to sink");
        }
        (demux, rec)
    };
    let mut whole = Pipeline::new();
    let (demux, rec) = pipeline(&mut whole);
    whole.run().expect("the run ends");
    let index = whole.index(demux).expect("an index grown to the end");
    let stamps = |units: &[(Option<u64>, usize, u32)]| -> Vec<(Option<u64>, usize)> {
        units.iter().map(|u| (u.0, u.1)).collect()
    };
    let units = rec.lock().unwrap().units.clone();
    let all = stamps(&units);
    let ascend: Vec<u64> = all.iter().filter_map(|u| u.0).collect();
    assert!(ascend.windows(2).all(|w| w[0] <= w[1]), "one line across the reset, {ascend:?}");
    let half = data.len() as u64;
    let keys: Vec<(u64, u64)> = index.entries.iter().map(|e| (e.byte, e.time_ns)).collect();
    assert!(keys.iter().any(|k| k.0 < half) && keys.iter().any(|k| k.0 >= half), "{keys:?}");

    for &(byte, time_ns) in &keys {
        let clock = MockClock::starting_at(Timestamp::from_secs(1));
        let debug = profluens_core::log::DebugSpec::default();
        let mut p = Pipeline::with(debug, false, Arc::new(clock.clone()));
        let (_, rec) = pipeline(&mut p);
        let (control, mut run) = (p.control(), p.step(Arc::new(clock)).expect("step"));
        while rec.lock().unwrap().units.len() < 36 {
            run.service();
            let g = (0..run.groups()).find(|g| run.ready(*g)).expect("read past the reset");
            run.pass(g).expect("pass");
        }
        let before = rec.lock().unwrap().units.len();
        assert!(before < all.len(), "the seek is ahead of the end");
        let at = Timestamp(time_ns);
        control.seek_bytes(at, &[(profluens_core::command::ALL, byte, at)]).expect("a seek");
        assert!(step_through(&mut run), "the run ends");
        run.finish().expect("finish");
        let after = stamps(&rec.lock().unwrap().units[before..]);
        let key = |u: &(Option<u64>, usize, u32)| u.2 & BufferFlags::KEYFRAME.0 != 0;
        let from = units.iter().position(|u| u.0 == Some(time_ns) && key(u)).expect("the key");
        assert_eq!(after, all[from..], "sought to {time_ns} at byte {byte}");
    }
}

/// `ts` with the stream on PID `from` on `to`, in its packets and a program map one version on.
fn moved(ts: &[u8], from: u16, to: u16) -> Vec<u8> {
    let payload = |p: &[u8]| match (p[3] >> 4) & 3 {
        2 | 3 => 5 + usize::from(p[4]),
        _ => 4,
    };
    let pid_of = |p: &[u8]| u16::from(p[1] & 0x1F) << 8 | u16::from(p[2]);
    let pmt = ts
        .as_chunks::<188>()
        .0
        .iter()
        .map(|p| &p[..])
        .find(|p| pid_of(p) == 0 && p[1] & 0x40 != 0)
        .map(|p| {
            let sec = &p[payload(p) + 1 + usize::from(p[payload(p)])..];
            u16::from(sec[10] & 0x1F) << 8 | u16::from(sec[11])
        })
        .expect("a PAT");
    let mut out = ts.to_vec();
    for p in out.as_chunks_mut::<188>().0 {
        if pid_of(p) == from {
            p[1] = (p[1] & 0xE0) | (to >> 8) as u8;
            p[2] = to as u8;
        }
        if pid_of(p) != pmt || p[1] & 0x40 == 0 {
            continue;
        }
        let at = payload(p) + 1 + usize::from(p[payload(p)]);
        let sec = &mut p[at..];
        let total = 3 + (usize::from(sec[1] & 0x0F) << 8 | usize::from(sec[2]));
        sec[5] = (sec[5] & 0xC1) | ((((sec[5] >> 1) + 1) & 0x1F) << 1);
        let swap = |hi: &mut u8, lo: &mut u8| {
            if u16::from(*hi & 0x1F) << 8 | u16::from(*lo) == from {
                (*hi, *lo) = ((*hi & 0xE0) | (to >> 8) as u8, to as u8);
            }
        };
        let (pcr_hi, rest) = sec[8..].split_at_mut(1);
        swap(&mut pcr_hi[0], &mut rest[0]);
        let mut es = 12 + (usize::from(sec[10] & 0x0F) << 8 | usize::from(sec[11]));
        while es + 5 <= total - 4 {
            let (hi, rest) = sec[es + 1..].split_at_mut(1);
            swap(&mut hi[0], &mut rest[0]);
            es += 5 + (usize::from(sec[es + 3] & 0x0F) << 8 | usize::from(sec[es + 4]));
        }
        let crc = profluens_containers::mpegts::crc32(&sec[..total - 4]);
        sec[total - 4..total].copy_from_slice(&crc.to_be_bytes());
    }
    out
}

/// The video moves to another PID behind a new program map and goes on there, as the run of
/// the same bytes on one PID does.
#[test]
fn a_stream_moved_to_another_pid_goes_on_there() {
    let data = fixture("h264_aac");
    let second = moved(&data, 0x100, 0x200);
    let same = run(PieceSrc::file([data.clone(), data.clone()].concat(), 4096), &data, None);
    let out = run(PieceSrc::file([data.clone(), second].concat(), 4096), &data, None);
    let units = |o: &[(StreamKind, &'static str, Recorded)]| -> Vec<(Option<u64>, usize)> {
        o[0].2.units.iter().map(|u| (u.0, u.1)).collect()
    };
    let once = run(PieceSrc::file(data.clone(), 4096), &data, None);
    assert!(units(&same).len() > 2 * units(&once).len() - 4, "the reference reads both");
    assert_eq!(units(&out), units(&same), "every picture");
    assert_eq!(out[1].2, same[1].2, "the audio stayed");
}

/// From unit `at` on, a program's PCR and stamps are `ticks` later, with discontinuity_indicator
/// on its PCR there when `flagged`.
#[derive(Clone, Copy)]
struct Jump {
    at: usize,
    ticks: u64,
    flagged: bool,
}

const UNIT_TICKS: u64 = 2160;
const UNITS: usize = 40;
const BREAK_AT: usize = 20;

/// One packet, behind an adaptation field stuffed to fill, `payload` under 170 bytes.
fn ts_packet(
    pid: u16,
    start: bool,
    cc: u8,
    af_flags: u8,
    pcr: Option<u64>,
    payload: &[u8],
) -> Vec<u8> {
    let mut packet = vec![0xFFu8; 188];
    let room = 184 - payload.len();
    packet[..4].copy_from_slice(&[
        0x47,
        u8::from(start) << 6 | (pid >> 8) as u8 & 0x1F,
        pid as u8,
        0x20 | u8::from(!payload.is_empty()) << 4 | cc & 0x0F,
    ]);
    packet[4] = (room - 1) as u8;
    packet[5] = af_flags | if pcr.is_some() { 0x10 } else { 0 };
    if let Some(pcr) = pcr {
        let (base, ext) = (pcr / 300, pcr % 300);
        packet[6..10].copy_from_slice(&((base >> 1) as u32).to_be_bytes());
        packet[10] = ((base & 1) as u8) << 7 | 0x7E | (ext >> 8) as u8;
        packet[11] = ext as u8;
    }
    packet[4 + room..].copy_from_slice(payload);
    packet
}

fn ts_section(pid: u16, body: &[u8]) -> Vec<u8> {
    let mut section = body.to_vec();
    let length = section.len() - 3 + 4;
    section[1] = 0xB0 | (length >> 8) as u8;
    section[2] = length as u8;
    let crc = profluens_containers::mpegts::crc32(&section);
    section.extend_from_slice(&crc.to_be_bytes());
    ts_packet(pid, true, 0, 0, None, &[[0].as_slice(), &section].concat())
}

/// Programs 1 and 2, each an MPEG audio stream with its PCR on a PID of its own, a unit every
/// 24 ms on both. With `split` each unit of program 1 spans two packets, program 2's between.
fn two_programs(jump_a: Option<Jump>, jump_b: Option<Jump>, split: bool) -> Vec<u8> {
    let mut out = ts_section(0, &[0, 0, 0, 0, 1, 0xC1, 0, 0, 0, 1, 0xF0, 0x00, 0, 2, 0xF0, 0x01]);
    for (number, pmt, pcr, audio) in
        [(1u16, 0x1000u16, 0x100u16, 0x101u16), (2, 0x1001, 0x200, 0x201)]
    {
        let body = [
            [2, 0, 0, (number >> 8) as u8, number as u8, 0xC1, 0, 0].as_slice(),
            &[0xE0 | (pcr >> 8) as u8, pcr as u8, 0xF0, 0],
            &[0x03, 0xE0 | (audio >> 8) as u8, audio as u8, 0xF0, 0],
        ]
        .concat();
        out.extend(ts_section(pmt, &body));
    }
    let programs = [(0x100u16, 0x101u16, 900_000u64, jump_a), (0x200, 0x201, 5_000_000, jump_b)];
    let mut counters = [0u8; 2];
    for unit in 0..UNITS {
        let mut tail = None;
        for (at, &(pcr_pid, audio, base, jump)) in programs.iter().enumerate() {
            let moved = jump.filter(|jump| unit >= jump.at).map_or(0, |jump| jump.ticks);
            let flagged = jump.is_some_and(|jump| jump.flagged && unit == jump.at);
            let pts = base + unit as u64 * UNIT_TICKS + moved;
            let flags = if flagged { 0x80 } else { 0 };
            out.extend(ts_packet(pcr_pid, false, 0, flags, Some((pts - 9000) * 300), &[]));
            let stamp = [
                0x21 | ((pts >> 29) as u8 & 0x0E),
                (pts >> 22) as u8,
                (pts >> 14) as u8 | 1,
                (pts >> 7) as u8,
                (pts << 1) as u8 | 1,
            ];
            let payload = vec![unit as u8; if split && at == 0 { 300 } else { 100 }];
            let length = 3 + stamp.len() + payload.len();
            let head = [0, 0, 1, 0xC0, (length >> 8) as u8, length as u8, 0x80, 0x80, 5];
            let pes = [head.as_slice(), &stamp, &payload].concat();
            let (first, rest) = pes.split_at(pes.len().min(160));
            out.extend(ts_packet(audio, true, counters[at], 0, None, first));
            counters[at] = counters[at].wrapping_add(1);
            if !rest.is_empty() {
                tail = Some(ts_packet(audio, false, counters[at], 0, None, rest));
                counters[at] = counters[at].wrapping_add(1);
            }
        }
        out.extend(tail.unwrap_or_default());
    }
    out
}

fn program_one(data: Vec<u8>) -> Recorded {
    let out = run(PieceSrc::file(data.clone(), 4096), &data, None);
    assert_eq!(out.len(), 1, "program 1 alone is played");
    assert_eq!((out[0].0, out[0].1), (StreamKind::Audio, "mp3"));
    out[0].2.clone()
}

/// Another program's time base is not the played one's (H.222.0 2.4.4.9 PCR_PID per program), so
/// its PCR jumping, announced or not, moves no stamp of the program played.
#[test]
fn another_programs_pcr_break_moves_nothing_of_the_one_played() {
    // Split, a unit of program 1 is in progress when program 2's PCR breaks.
    for split in [false, true] {
        let reference = program_one(two_programs(None, None, split));
        assert_eq!(reference.units.len(), UNITS);
        let stamps: Vec<u64> = reference.units.iter().map(|u| u.0.expect("stamped")).collect();
        let expected: Vec<u64> = (0..UNITS as u64).map(|n| n * 24_000_000).collect();
        assert_eq!(stamps, expected, "24 ms apart from zero, split {split}");
        for flagged in [false, true] {
            let jump = Jump { at: BREAK_AT, ticks: 90_000 * 3600, flagged };
            let out = program_one(two_programs(None, Some(jump), split));
            let case = format!("program 2 jumped, indicator {flagged}, split {split}");
            assert_eq!(out.units, reference.units, "{case}");
        }
    }
}

/// A break on the played program's own PCR_PID still lands its next unit where the stream was.
#[test]
fn the_played_programs_own_pcr_break_reanchors() {
    let jump = Jump { at: BREAK_AT, ticks: 3 * 90_000, flagged: true };
    let out = program_one(two_programs(Some(jump), None, false));
    assert_eq!(out.units.len(), UNITS);
    let stamps: Vec<u64> = out.units.iter().map(|u| u.0.expect("stamped")).collect();
    assert_eq!(
        stamps[..BREAK_AT],
        (0..BREAK_AT as u64).map(|n| n * 24_000_000).collect::<Vec<_>>()
    );
    let last = stamps[BREAK_AT - 1];
    assert!(stamps[BREAK_AT] >= last && stamps[BREAK_AT] <= last + 24_000_000, "{stamps:?}");
    for pair in stamps[BREAK_AT..].windows(2) {
        assert_eq!(pair[1] - pair[0], 24_000_000, "on from the new anchor, {stamps:?}");
    }
}

/// A PES packet with a PTS, the length set when `bounded`.
fn pes_with_pts(stream_id: u8, pts: u64, payload: &[u8], bounded: bool) -> Vec<u8> {
    let stamp = [
        0x21 | ((pts >> 29) as u8 & 0x0E),
        (pts >> 22) as u8,
        (pts >> 14) as u8 | 1,
        (pts >> 7) as u8,
        (pts << 1) as u8 | 1,
    ];
    let length = if bounded { 3 + stamp.len() + payload.len() } else { 0 };
    let head = [0, 0, 1, stream_id, (length >> 8) as u8, length as u8, 0x80, 0x80, 5];
    [head.as_slice(), &stamp, payload].concat()
}

/// The start of `pes` in a packet of its own, the rest 160 bytes a packet.
fn pes_packets(out: &mut Vec<u8>, pid: u16, counter: &mut u8, pes: &[u8]) {
    for (at, chunk) in pes.chunks(160).enumerate() {
        out.extend(ts_packet(pid, at == 0, *counter, 0, None, chunk));
        *counter = counter.wrapping_add(1);
    }
}

#[derive(Clone, Copy, Debug)]
enum Lost {
    /// Past the demuxer's 4 MiB unit limit.
    Oversized,
    BadHeader,
    /// PES level scrambling, read by the demuxer and dropped here.
    Scrambled,
}

const LOSSY_KEY: usize = 3;

/// H.264 on 0x100 and MPEG audio on 0x101, eight units each. Units 0, 3 and 6 are IDR pictures,
/// the rest are not, and video unit `LOSSY_KEY` is lost to `lost`. Video unit `n` holds 400 + n
/// bytes.
fn lossy_gops(lost: Option<Lost>) -> Vec<u8> {
    let mut out = ts_section(0, &[0, 0, 0, 0, 1, 0xC1, 0, 0, 0, 1, 0xF0, 0x00]);
    let map = [
        [2, 0, 0, 0, 1, 0xC1, 0, 0, 0xE1, 0x00, 0xF0, 0].as_slice(),
        &[0x1B, 0xE1, 0x00, 0xF0, 0],
        &[0x03, 0xE1, 0x01, 0xF0, 0],
    ]
    .concat();
    out.extend(ts_section(0x1000, &map));
    let (mut video_counter, mut audio_counter) = (0u8, 0u8);
    for unit in 0..8usize {
        let pts = 900_000 + unit as u64 * 3600;
        let nal = if unit % 3 == 0 { 0x65 } else { 0x41 };
        let mut picture = vec![0, 0, 0, 1, nal];
        picture.resize(400 + unit, 0xAB);
        let mut video = pes_with_pts(0xE0, pts, &picture, false);
        match lost.filter(|_| unit == LOSSY_KEY) {
            None => {}
            Some(Lost::Oversized) => video.resize(video.len() + (4 << 20), 0xAB),
            Some(Lost::BadHeader) => video[6] = 0x40,
            Some(Lost::Scrambled) => video[6] |= 0x10,
        }
        pes_packets(&mut out, 0x100, &mut video_counter, &video);
        let sound = pes_with_pts(0xC0, pts, &[unit as u8; 100], true);
        pes_packets(&mut out, 0x101, &mut audio_counter, &sound);
    }
    out
}

/// A lost key unit leaves the next unit of its PID marked. Video waits for the next key unit, which
/// goes out as a key and a discontinuity, and the audio is untouched.
#[test]
fn a_lost_key_unit_holds_video_to_the_next_key_and_marks_it() {
    let (key, discont) = (BufferFlags::KEYFRAME.0, BufferFlags::DISCONT.0);
    let shape = |out: &[(StreamKind, &'static str, Recorded)]| {
        assert_eq!(out.len(), 2);
        assert_eq!(
            (out[0].0, out[0].1, out[1].0),
            (StreamKind::Video, "h264/annexb", StreamKind::Audio)
        );
        let marks = |rec: &Recorded| -> Vec<(usize, u32)> {
            rec.units.iter().map(|unit| (unit.1, unit.2)).collect()
        };
        (marks(&out[0].2), marks(&out[1].2))
    };
    let clean = lossy_gops(None);
    let (video, audio) = shape(&run(PieceSrc::file(clean.clone(), 4096), &clean, None));
    assert_eq!(
        video,
        (0..8).map(|unit| (400 + unit, if unit % 3 == 0 { key } else { 0 })).collect::<Vec<_>>()
    );
    assert_eq!(audio, vec![(100, 0); 8]);
    for lost in [Lost::Oversized, Lost::BadHeader, Lost::Scrambled] {
        let data = lossy_gops(Some(lost));
        let (video, lossy_audio) = shape(&run(PieceSrc::file(data.clone(), 4096), &data, None));
        assert_eq!(
            video,
            [(400, key), (401, 0), (402, 0), (406, key | discont), (407, 0)],
            "{lost:?}"
        );
        assert_eq!(lossy_audio, audio, "{lost:?}");
    }
}

/// Two segments, each a picture at its start and 14 s of sound, the second on a clock that starts
/// near where the first ends. The picture is handed out at the end of its segment.
#[test]
fn the_picture_of_a_segment_keeps_its_time_however_long_the_sound_goes_on_behind_it() {
    let segment = |starts: u64| {
        let mut segment = lossy_gops(None)[..2 * 188].to_vec();
        let (mut video_counter, mut audio_counter) = (0u8, 0u8);
        let picture = pes_with_pts(0xE0, starts, &[0, 0, 0, 1, 0x65, 0xAB], false);
        pes_packets(&mut segment, 0x100, &mut video_counter, &picture);
        for at in 0..=28 {
            let sound = pes_with_pts(0xC0, starts + at * 45_000, &[at as u8; 100], true);
            pes_packets(&mut segment, 0x101, &mut audio_counter, &sound);
        }
        segment
    };
    let (first, second) = (segment(10 * 90_000), segment(20 * 90_000));
    let at = |stream_ns| Some(Mark { reset: true, stream_ns: Some(stream_ns) });
    let segments = vec![(at(4 * SECOND), first.clone()), (at(30 * SECOND), second)];
    let out = run(PieceSrc { segments, chunk: 3000, at: (0, 0) }, &first, None);
    let stamps = |of: usize| out[of].2.units.iter().filter_map(|unit| unit.0).collect::<Vec<_>>();
    assert_eq!(stamps(0), [4 * SECOND, 30 * SECOND]);
    let sounds = |from: u64| (0..=28).map(move |at| from * SECOND + at * SECOND / 2);
    assert_eq!(stamps(1), sounds(4).chain(sounds(30)).collect::<Vec<_>>());
}

/// Seeking onto or ahead of a PCR discontinuity_indicator reuses the recorded time base instead
/// of re-anchoring onto stale pre-seek timestamps.
#[test]
fn a_seek_onto_a_pcr_discontinuity_keeps_its_recorded_time_base() {
    use profluens_core::clock::MockClock;
    let base = fixture("h264_aac");
    let mut part2 = base.clone();
    // Set discontinuity_indicator on the first PCR packet of part 2.
    let marked = part2.as_chunks_mut::<188>().0.iter_mut().any(|packet| {
        let pid = u16::from(packet[1] & 0x1F) << 8 | u16::from(packet[2]);
        let afc = (packet[3] >> 4) & 3;
        if pid == 0x100 && afc >= 2 && packet[4] >= 7 && packet[5] & 0x10 != 0 {
            packet[5] |= 0x80;
            true
        } else {
            false
        }
    });
    assert!(marked, "first PCR packet of part 2 found");
    let file = [shifted(&base, 20 * 90_000), part2].concat();

    let build = |pipe: &mut Pipeline| {
        let src = pipe.add(PieceSrc::file(file.clone(), 1880));
        let demux = pipe.add(TsDemux::new(file.clone()));
        pipe.link(src.src(PieceSrc::OUT), demux.sink(TsDemux::IN)).expect("link");
        pipe.set_select_all(false);
        let _ = pipe.preroll().expect("preroll");
        let video_rec = Arc::new(Mutex::new(Recorded::default()));
        for stream_idx in [0u32, 1] {
            let pad = pipe.select(demux, stream_idx).expect("select");
            let rec = if stream_idx == 0 { Arc::clone(&video_rec) } else { Arc::default() };
            let sink = pipe.add(RecSink { rec });
            pipe.link(demux.src(pad), sink.sink(RecSink::IN)).expect("link sink");
        }
        (demux, video_rec)
    };

    let mut linear = Pipeline::new();
    let (demux_id, linear_rec) = build(&mut linear);
    linear.run().expect("linear run");
    let index = linear.index(demux_id).expect("grown index");
    let linear_units = linear_rec.lock().unwrap().units.clone();
    let to_stamps = |list: &[(Option<u64>, usize, u32)]| -> Vec<(Option<u64>, usize)> {
        list.iter().map(|entry| (entry.0, entry.1)).collect()
    };
    let expected_all = to_stamps(&linear_units);
    let half = base.len() as u64;
    let keys: Vec<(u64, u64)> =
        index.entries.iter().map(|entry| (entry.byte, entry.time_ns)).collect();
    assert!(keys.iter().any(|entry| entry.0 < half) && keys.iter().any(|entry| entry.0 >= half));

    for &(byte, time_ns) in &keys {
        let clock = MockClock::starting_at(Timestamp::from_secs(1));
        let debug = profluens_core::log::DebugSpec::default();
        let mut pipe = Pipeline::with(debug, false, Arc::new(clock.clone()));
        let (_, rec) = build(&mut pipe);
        let control = pipe.control();
        let mut stepped = pipe.step(Arc::new(clock)).expect("step");
        while rec.lock().unwrap().units.len() < 36 {
            stepped.service();
            let group =
                (0..stepped.groups()).find(|idx| stepped.ready(*idx)).expect("ready before seek");
            stepped.pass(group).expect("pass");
        }
        let before = rec.lock().unwrap().units.len();
        let target_ts = Timestamp(time_ns);
        control
            .seek_bytes(target_ts, &[(profluens_core::command::ALL, byte, target_ts)])
            .expect("seek_bytes");
        assert!(step_through(&mut stepped), "seek run ends");
        stepped.finish().expect("finish");
        let after = to_stamps(&rec.lock().unwrap().units[before..]);
        let start = linear_units
            .iter()
            .position(|unit| unit.0 == Some(time_ns) && (unit.2 & BufferFlags::KEYFRAME.0 != 0))
            .expect("matching keyframe");
        assert_eq!(after, expected_all[start..], "seek to {time_ns} at byte {byte}");
    }
}

/// Seeking directly onto an unvisited PCR discontinuity_indicator with a backward clock reset
/// anchors cleanly instead of wrapping +26.5 hours against the initial span.
#[test]
fn a_seek_to_an_unvisited_pcr_discontinuity_does_not_wrap() {
    use profluens_core::clock::MockClock;
    let base = fixture("h264_aac");
    let mut part2 = base.clone();
    let splice_rel = part2
        .as_chunks_mut::<188>()
        .0
        .iter_mut()
        .enumerate()
        .find_map(|(idx, packet)| {
            let pid = u16::from(packet[1] & 0x1F) << 8 | u16::from(packet[2]);
            let afc = (packet[3] >> 4) & 3;
            if pid == 0x100 && afc >= 2 && packet[4] >= 7 && packet[5] & 0x10 != 0 {
                packet[5] |= 0x80;
                Some((idx * 188) as u64)
            } else {
                None
            }
        })
        .expect("first PCR packet of part 2");
    let file = [shifted(&base, 20 * 90_000), part2].concat();
    let splice_byte = base.len() as u64 + splice_rel;

    let clock = MockClock::starting_at(Timestamp::from_secs(1));
    let debug = profluens_core::log::DebugSpec::default();
    let mut pipe = Pipeline::with(debug, false, Arc::new(clock.clone()));
    let src = pipe.add(PieceSrc::file(file.clone(), 1880));
    let demux = pipe.add(TsDemux::new(file.clone()));
    pipe.link(src.src(PieceSrc::OUT), demux.sink(TsDemux::IN)).expect("link");
    pipe.set_select_all(false);
    let _ = pipe.preroll().expect("preroll");
    let video_rec = Arc::new(Mutex::new(Recorded::default()));
    for stream_idx in [0u32, 1] {
        let pad = pipe.select(demux, stream_idx).expect("select");
        let rec = if stream_idx == 0 { Arc::clone(&video_rec) } else { Arc::default() };
        let sink = pipe.add(RecSink { rec });
        pipe.link(demux.src(pad), sink.sink(RecSink::IN)).expect("link sink");
    }
    let control = pipe.control();
    let mut stepped = pipe.step(Arc::new(clock)).expect("step");

    // Read only 2 frames of part 1 so part 2 at splice_byte is completely unvisited.
    while video_rec.lock().unwrap().units.len() < 2 {
        stepped.service();
        let group = (0..stepped.groups()).find(|idx| stepped.ready(*idx)).expect("ready");
        stepped.pass(group).expect("pass");
    }
    let before = video_rec.lock().unwrap().units.len();
    assert!(before < 10);

    let target_ns = 2 * SECOND;
    let target_ts = Timestamp(target_ns);
    control
        .seek_bytes(target_ts, &[(profluens_core::command::ALL, splice_byte, target_ts)])
        .expect("seek to unvisited break");
    assert!(step_through(&mut stepped), "run ends");
    stepped.finish().expect("finish");

    let after_stamps: Vec<u64> =
        video_rec.lock().unwrap().units[before..].iter().filter_map(|unit| unit.0).collect();
    assert_eq!(after_stamps.len(), 30, "all 30 frames of part 2 emitted");
    assert_eq!(after_stamps[0], target_ns, "anchored cleanly at seek target without wrap");
    assert!(after_stamps.windows(2).all(|pair| pair[0] < pair[1]), "monotonic part 2 stamps");
    assert!(*after_stamps.last().unwrap() < 5 * SECOND, "no 26.5-hour wrap");
}

/// Replaying across a recorded PCR discontinuity when a different track arrives first reuses
/// the recorded break span rather than re-anchoring or inserting a duplicate span.
#[test]
fn a_replayed_pcr_discontinuity_with_different_first_track_reuses_span() {
    use profluens_core::clock::MockClock;
    let base = fixture("h264_aac");
    let mut part2 = base.clone();
    let splice_rel = part2
        .as_chunks_mut::<188>()
        .0
        .iter_mut()
        .enumerate()
        .find_map(|(idx, packet)| {
            let pid = u16::from(packet[1] & 0x1F) << 8 | u16::from(packet[2]);
            let afc = (packet[3] >> 4) & 3;
            if pid == 0x100 && afc >= 2 && packet[4] >= 7 && packet[5] & 0x10 != 0 {
                packet[5] |= 0x80;
                Some((idx * 188) as u64)
            } else {
                None
            }
        })
        .expect("first PCR packet of part 2");
    let file = [shifted(&base, 20 * 90_000), part2].concat();
    let splice_byte = base.len() as u64 + splice_rel;

    // Pass 1 records the break span on video at splice_byte.
    let clock = MockClock::starting_at(Timestamp::from_secs(1));
    let debug = profluens_core::log::DebugSpec::default();
    let mut pipe = Pipeline::with(debug, false, Arc::new(clock.clone()));
    let src = pipe.add(PieceSrc::file(file.clone(), 1880));
    let demux = pipe.add(TsDemux::new(file.clone()));
    pipe.link(src.src(PieceSrc::OUT), demux.sink(TsDemux::IN)).expect("link");
    pipe.set_select_all(false);
    let _ = pipe.preroll().expect("preroll");
    let video_rec = Arc::new(Mutex::new(Recorded::default()));
    let audio_rec = Arc::new(Mutex::new(Recorded::default()));
    let video_pad = pipe.select(demux, 0).expect("select video");
    let audio_pad = pipe.select(demux, 1).expect("select audio");
    let video_sink = pipe.add(RecSink { rec: Arc::clone(&video_rec) });
    let audio_sink = pipe.add(RecSink { rec: Arc::clone(&audio_rec) });
    pipe.link(demux.src(video_pad), video_sink.sink(RecSink::IN)).expect("link video");
    pipe.link(demux.src(audio_pad), audio_sink.sink(RecSink::IN)).expect("link audio");
    let control = pipe.control();
    let mut stepped = pipe.step(Arc::new(clock)).expect("step");

    // Play well past the splice so both video and audio timestamps of part 2 are recorded.
    while video_rec.lock().unwrap().units.len() < 40 {
        stepped.service();
        let group = (0..stepped.groups()).find(|idx| stepped.ready(*idx)).expect("ready");
        stepped.pass(group).expect("pass");
    }
    let part2_video_pts = video_rec.lock().unwrap().units[30].0.expect("part 2 video pts");
    // In h264_aac.ts, audio leads video by 1920 ticks (21_333_333 ns).
    let expected_part2_audio_pts = part2_video_pts - 21_333_333;
    assert!(
        audio_rec.lock().unwrap().units.iter().any(|unit| unit.0 == Some(expected_part2_audio_pts)),
        "pass 1 emitted part 2 first audio at {expected_part2_audio_pts}"
    );

    // Seek 1 packet past splice_byte so the video keyframe at splice_byte is skipped and
    // audio is the first track to arrive on the recorded break span.
    let audio_before = audio_rec.lock().unwrap().units.len();
    let land_byte = splice_byte + 188;
    let land_ts = Timestamp(part2_video_pts);
    control
        .seek_bytes(land_ts, &[(profluens_core::command::ALL, land_byte, land_ts)])
        .expect("seek just past video start");
    assert!(step_through(&mut stepped), "replay ends");
    stepped.finish().expect("finish");

    let replay_audio: Vec<u64> = audio_rec.lock().unwrap().units[audio_before..]
        .iter()
        .filter(|unit| unit.2 & BufferFlags::HEADER.0 == 0)
        .filter_map(|unit| unit.0)
        .collect();
    assert!(!replay_audio.is_empty(), "audio emitted after replay seek");
    assert_eq!(
        replay_audio[0], expected_part2_audio_pts,
        "different first track reused the recorded break span on direct seek"
    );
    assert!(replay_audio.windows(2).all(|pair| pair[0] < pair[1]), "replay audio monotonic");

    // Also test non-sought linear crossing of the recorded PCR discontinuity with audio only
    // (video sink removed so audio is the first unit to hit broke == true at splice_byte + delta).
    let clock2 = MockClock::starting_at(Timestamp::from_secs(1));
    let mut pipe2 =
        Pipeline::with(profluens_core::log::DebugSpec::default(), false, Arc::new(clock2.clone()));
    let src2 = pipe2.add(PieceSrc::file(file.clone(), 1880));
    let demux2 = pipe2.add(TsDemux::new(file.clone()));
    pipe2.link(src2.src(PieceSrc::OUT), demux2.sink(TsDemux::IN)).expect("link");
    pipe2.set_select_all(false);
    let _ = pipe2.preroll().expect("preroll");
    let vrec2 = Arc::new(Mutex::new(Recorded::default()));
    let arec2 = Arc::new(Mutex::new(Recorded::default()));
    let vpad2 = pipe2.select(demux2, 0).expect("select video");
    let apad2 = pipe2.select(demux2, 1).expect("select audio");
    let vsink2 = pipe2.add(RecSink { rec: Arc::clone(&vrec2) });
    let asink2 = pipe2.add(RecSink { rec: Arc::clone(&arec2) });
    pipe2.link(demux2.src(vpad2), vsink2.sink(RecSink::IN)).expect("link video");
    pipe2.link(demux2.src(apad2), asink2.sink(RecSink::IN)).expect("link audio");
    let control2 = pipe2.control();
    let mut stepped2 = pipe2.step(Arc::new(clock2)).expect("step");
    while vrec2.lock().unwrap().units.len() < 40 {
        stepped2.service();
        let group = (0..stepped2.groups()).find(|idx| stepped2.ready(*idx)).expect("ready");
        stepped2.pass(group).expect("pass");
    }
    // Remove video sink, then seek back into part 1 and cross splice_byte linearly on audio alone.
    pipe2.remove(vsink2, profluens_core::topology::Leave::Cut).expect("remove video");
    pipe2.commit().expect("commit removal");
    while pipe2.changing() {
        stepped2.service();
        for group in 0..stepped2.groups() {
            if stepped2.ready(group) {
                stepped2.pass(group).expect("drain removal");
            }
        }
    }
    let audio_before2 = arec2.lock().unwrap().units.len();
    let part1_back_byte = (base.len() - 188 * 40) as u64;
    let part1_back_ts = Timestamp(1_500_000_000);
    control2
        .seek_bytes(
            part1_back_ts,
            &[(profluens_core::command::ALL, part1_back_byte, part1_back_ts)],
        )
        .expect("seek into part 1");
    assert!(step_through(&mut stepped2), "audio-only crossing ends");
    stepped2.finish().expect("finish");
    let crossed_audio: Vec<u64> = arec2.lock().unwrap().units[audio_before2..]
        .iter()
        .filter(|unit| unit.2 & BufferFlags::HEADER.0 == 0)
        .filter_map(|unit| unit.0)
        .collect();
    let part2_start = crossed_audio
        .iter()
        .rposition(|&stamp| stamp == expected_part2_audio_pts)
        .unwrap_or_else(|| {
            panic!(
                "audio-only linear crossing reused recorded break span at {expected_part2_audio_pts}, got {:?}",
                &crossed_audio[..crossed_audio.len().min(30)]
            )
        });
    assert!(
        crossed_audio[part2_start..].windows(2).all(|pair| pair[0] < pair[1]),
        "part 2 crossed audio strictly monotonic"
    );
    assert_eq!(
        crossed_audio[part2_start..],
        replay_audio[..],
        "audio-only linear crossing matches direct seek replay exactly"
    );
}

fn mark_first_pcr_discontinuity(bytes: &mut [u8], video_pid: u16) -> u64 {
    bytes
        .as_chunks_mut::<188>()
        .0
        .iter_mut()
        .enumerate()
        .find_map(|(idx, packet)| {
            let pid = u16::from(packet[1] & 0x1F) << 8 | u16::from(packet[2]);
            let afc = (packet[3] >> 4) & 3;
            if pid == video_pid && afc >= 2 && packet[4] >= 7 && packet[5] & 0x10 != 0 {
                packet[5] |= 0x80;
                Some((idx * 188) as u64)
            } else {
                None
            }
        })
        .expect("first PCR packet")
}

/// Seeking to an unvisited PCR discontinuity with a skewed target estimate does not poison
/// recorded spans when seeking back to zero and playing linearly across the splice.
#[test]
fn unvisited_discontinuity_seek_does_not_poison_linear_replay() {
    use profluens_core::clock::MockClock;
    let base = fixture("h264_aac");
    let mut part2 = base.clone();
    let splice_rel = mark_first_pcr_discontinuity(&mut part2, 0x100);
    let file = [shifted(&base, 20 * 90_000), part2].concat();
    let splice_byte = base.len() as u64 + splice_rel;

    let linear_video = run(PieceSrc::file(file.clone(), 1880), &file, None)[0].2.units.clone();
    let linear_stamps: Vec<Option<u64>> = linear_video.iter().map(|unit| unit.0).collect();

    let clock = MockClock::starting_at(Timestamp::from_secs(1));
    let debug = profluens_core::log::DebugSpec::default();
    let mut pipe = Pipeline::with(debug, false, Arc::new(clock.clone()));
    let src = pipe.add(PieceSrc::file(file.clone(), 1880));
    let demux = pipe.add(TsDemux::new(file.clone()));
    pipe.link(src.src(PieceSrc::OUT), demux.sink(TsDemux::IN)).expect("link");
    pipe.set_select_all(false);
    let _ = pipe.preroll().expect("preroll");
    let video_rec = Arc::new(Mutex::new(Recorded::default()));
    for stream_idx in [0u32, 1] {
        let pad = pipe.select(demux, stream_idx).expect("select");
        let rec = if stream_idx == 0 { Arc::clone(&video_rec) } else { Arc::default() };
        let sink = pipe.add(RecSink { rec });
        pipe.link(demux.src(pad), sink.sink(RecSink::IN)).expect("link sink");
    }
    let control = pipe.control();
    let mut stepped = pipe.step(Arc::new(clock)).expect("step");

    while video_rec.lock().unwrap().units.is_empty() {
        stepped.service();
        let group = (0..stepped.groups()).find(|idx| stepped.ready(*idx)).expect("ready");
        stepped.pass(group).expect("pass");
    }

    // Jump to the unvisited splice with a deliberately skewed target estimate (0.2s).
    let skewed_ts = Timestamp(200_000_000);
    control
        .seek_bytes(skewed_ts, &[(profluens_core::command::ALL, splice_byte, skewed_ts)])
        .expect("skewed seek to unvisited break");
    let after_jump_base = video_rec.lock().unwrap().units.len();
    while video_rec.lock().unwrap().units.len() < after_jump_base + 3 {
        stepped.service();
        let group = (0..stepped.groups()).find(|idx| stepped.ready(*idx)).expect("ready");
        stepped.pass(group).expect("pass after skewed seek");
    }

    // Seek back to byte 0 and play linearly across the splice.
    let before_linear = video_rec.lock().unwrap().units.len();
    control
        .seek_bytes(Timestamp::ZERO, &[(profluens_core::command::ALL, 0, Timestamp::ZERO)])
        .expect("seek back to start");
    assert!(step_through(&mut stepped), "linear replay ends");
    stepped.finish().expect("finish");

    let replay_stamps: Vec<Option<u64>> =
        video_rec.lock().unwrap().units[before_linear..].iter().map(|unit| unit.0).collect();
    assert_eq!(replay_stamps, linear_stamps, "linear playback unpoisoned by skewed unvisited seek");
}

/// Seeking directly to an unvisited keyframe past a PCR discontinuity (so broke == false)
/// anchors cleanly instead of wrapping +26.5 hours against the earlier span.
#[test]
fn unvisited_seek_landing_past_pcr_discontinuity_does_not_wrap() {
    use profluens_core::clock::MockClock;
    let base = fixture("h264_aac");
    let mut part2 = base.clone();
    let _ = mark_first_pcr_discontinuity(&mut part2, 0x100);
    // Find the second video keyframe inside part 2, well past the discontinuity packet.
    let mut key_offsets = Vec::new();
    for (idx, packet) in part2.as_chunks::<188>().0.iter().enumerate() {
        let pid = u16::from(packet[1] & 0x1F) << 8 | u16::from(packet[2]);
        let pusi = packet[1] & 0x40 != 0;
        let afc = (packet[3] >> 4) & 3;
        let random_access = afc >= 2 && packet[4] >= 1 && packet[5] & 0x40 != 0;
        if pid == 0x100 && pusi && random_access {
            key_offsets.push((idx * 188) as u64);
        }
    }
    assert!(key_offsets.len() >= 2, "expected at least 2 keyframes in part 2");
    let file = [shifted(&base, 20 * 90_000), part2].concat();
    let late_key_byte = base.len() as u64 + key_offsets[1];

    let clock = MockClock::starting_at(Timestamp::from_secs(1));
    let debug = profluens_core::log::DebugSpec::default();
    let mut pipe = Pipeline::with(debug, false, Arc::new(clock.clone()));
    let src = pipe.add(PieceSrc::file(file.clone(), 1880));
    let demux = pipe.add(TsDemux::new(file.clone()));
    pipe.link(src.src(PieceSrc::OUT), demux.sink(TsDemux::IN)).expect("link");
    pipe.set_select_all(false);
    let _ = pipe.preroll().expect("preroll");
    let video_rec = Arc::new(Mutex::new(Recorded::default()));
    for stream_idx in [0u32, 1] {
        let pad = pipe.select(demux, stream_idx).expect("select");
        let rec = if stream_idx == 0 { Arc::clone(&video_rec) } else { Arc::default() };
        let sink = pipe.add(RecSink { rec });
        pipe.link(demux.src(pad), sink.sink(RecSink::IN)).expect("link sink");
    }
    let control = pipe.control();
    let mut stepped = pipe.step(Arc::new(clock)).expect("step");

    while video_rec.lock().unwrap().units.is_empty() {
        stepped.service();
        let group = (0..stepped.groups()).find(|idx| stepped.ready(*idx)).expect("ready");
        stepped.pass(group).expect("pass");
    }
    let before = video_rec.lock().unwrap().units.len();
    let target_ns = 3 * SECOND;
    let target_ts = Timestamp(target_ns);
    control
        .seek_bytes(target_ts, &[(profluens_core::command::ALL, late_key_byte, target_ts)])
        .expect("seek past discontinuity");
    assert!(step_through(&mut stepped), "run ends");
    stepped.finish().expect("finish");

    let after_stamps: Vec<u64> =
        video_rec.lock().unwrap().units[before..].iter().filter_map(|unit| unit.0).collect();
    assert!(!after_stamps.is_empty(), "emitted part 2 frames after late seek");
    assert!(
        (target_ns..target_ns + SECOND).contains(&after_stamps[0]),
        "anchored near seek target without +26.5h wrap, got {}",
        after_stamps[0]
    );
    assert!(after_stamps.windows(2).all(|pair| pair[0] < pair[1]), "monotonic part 2 stamps");
    assert!(*after_stamps.last().unwrap() < 6 * SECOND, "no wrap");
}

/// Jumping over an unvisited break in a 3-part stream does not misclassify the skipped break as
/// visited or alias it onto an earlier break sharing identical raw timestamps.
#[test]
fn jumping_over_unvisited_second_break_does_not_alias_first_break() {
    use profluens_core::clock::MockClock;
    let base = fixture("h264_aac");
    let mut part2 = base.clone();
    let _ = mark_first_pcr_discontinuity(&mut part2, 0x100);
    let mut part3 = base.clone();
    let break2_rel = mark_first_pcr_discontinuity(&mut part3, 0x100);
    // Part 1 shifted by +20s while Part 2 and Part 3 share the same raw base timestamps.
    let part1 = shifted(&base, 20 * 90_000);
    let break2_byte = (part1.len() + part2.len()) as u64 + break2_rel;
    let mut part3_keys = Vec::new();
    for (idx, packet) in part3.as_chunks::<188>().0.iter().enumerate() {
        let pid = u16::from(packet[1] & 0x1F) << 8 | u16::from(packet[2]);
        let pusi = packet[1] & 0x40 != 0;
        let afc = (packet[3] >> 4) & 3;
        let random_access = afc >= 2 && packet[4] >= 1 && packet[5] & 0x40 != 0;
        if pid == 0x100 && pusi && random_access {
            part3_keys.push((idx * 188) as u64);
        }
    }
    let past_break2_byte = (part1.len() + part2.len()) as u64 + part3_keys[1];
    let file = [part1, part2, part3].concat();

    let clock = MockClock::starting_at(Timestamp::from_secs(1));
    let debug = profluens_core::log::DebugSpec::default();
    let mut pipe = Pipeline::with(debug, false, Arc::new(clock.clone()));
    let src = pipe.add(PieceSrc::file(file.clone(), 1880));
    let demux = pipe.add(TsDemux::new(file.clone()));
    pipe.link(src.src(PieceSrc::OUT), demux.sink(TsDemux::IN)).expect("link");
    pipe.set_select_all(false);
    let _ = pipe.preroll().expect("preroll");
    let video_rec = Arc::new(Mutex::new(Recorded::default()));
    for stream_idx in [0u32, 1] {
        let pad = pipe.select(demux, stream_idx).expect("select");
        let rec = if stream_idx == 0 { Arc::clone(&video_rec) } else { Arc::default() };
        let sink = pipe.add(RecSink { rec });
        pipe.link(demux.src(pad), sink.sink(RecSink::IN)).expect("link sink");
    }
    let control = pipe.control();
    let mut stepped = pipe.step(Arc::new(clock)).expect("step");

    // Play through Part 1 and into Part 2 (recording Break 1), stopping ahead of Break 2.
    while video_rec.lock().unwrap().units.len() < 35 {
        stepped.service();
        let group = (0..stepped.groups()).find(|idx| stepped.ready(*idx)).expect("ready");
        stepped.pass(group).expect("pass");
    }
    let break1_pts = video_rec.lock().unwrap().units[30].0.expect("break 1 pts");

    // Jump past Break 2 into Part 3 (leaving Break 2 unvisited).
    let past_ts = Timestamp(5 * SECOND);
    control
        .seek_bytes(past_ts, &[(profluens_core::command::ALL, past_break2_byte, past_ts)])
        .expect("jump past break 2");
    let after_jump = video_rec.lock().unwrap().units.len();
    while video_rec.lock().unwrap().units.len() < after_jump + 2 {
        stepped.service();
        let group = (0..stepped.groups()).find(|idx| stepped.ready(*idx)).expect("ready");
        stepped.pass(group).expect("pass in part 3");
    }

    // Seek to unvisited Break 2 with target 4s and assert it does not alias Break 1 (~2s).
    let before_break2 = video_rec.lock().unwrap().units.len();
    let target_ns = 4 * SECOND;
    let target_ts = Timestamp(target_ns);
    control
        .seek_bytes(target_ts, &[(profluens_core::command::ALL, break2_byte, target_ts)])
        .expect("seek to unvisited break 2");
    assert!(step_through(&mut stepped), "part 3 finishes");
    stepped.finish().expect("finish");

    let break2_stamps: Vec<u64> =
        video_rec.lock().unwrap().units[before_break2..].iter().filter_map(|unit| unit.0).collect();
    assert_eq!(break2_stamps.len(), 30, "all 30 frames of part 3 emitted");
    assert_ne!(break2_stamps[0], break1_pts, "unvisited break 2 must not alias break 1");
    assert_eq!(break2_stamps[0], target_ns, "unvisited break 2 anchored at target");
}

fn video_keyframe_offsets(bytes: &[u8], video_pid: u16) -> Vec<u64> {
    bytes
        .as_chunks::<188>()
        .0
        .iter()
        .enumerate()
        .filter_map(|(idx, packet)| {
            let pid = u16::from(packet[1] & 0x1F) << 8 | u16::from(packet[2]);
            let pusi = packet[1] & 0x40 != 0;
            let afc = (packet[3] >> 4) & 3;
            let random_access = afc >= 2 && packet[4] >= 1 && packet[5] & 0x40 != 0;
            (pid == video_pid && pusi && random_access).then_some((idx * 188) as u64)
        })
        .collect()
}

/// Seeking non-contiguously into an unvisited forward-shifted part and then crossing a
/// downstream break must not note a poisoned span into `self.spans`.
#[test]
fn non_contiguous_seek_does_not_poison_downstream_break_span() {
    use profluens_core::clock::MockClock;
    let base = fixture("h264_aac");
    let part1 = base.clone();
    let mut part2 = shifted(&base, 5 * 90_000);
    let _ = mark_first_pcr_discontinuity(&mut part2, 0x100);
    let mut part3 = base.clone();
    let _ = mark_first_pcr_discontinuity(&mut part3, 0x100);

    let part2_keys = video_keyframe_offsets(&part2, 0x100);
    assert!(part2_keys.len() >= 2, "part 2 has at least 2 keyframes");
    let part2_mid_byte = part1.len() as u64 + part2_keys[1];
    let file = [part1, part2, part3].concat();

    let linear_stamps: Vec<Option<u64>> = run(PieceSrc::file(file.clone(), 1880), &file, None)[0]
        .2
        .units
        .iter()
        .map(|unit| unit.0)
        .collect();

    let clock = MockClock::starting_at(Timestamp::from_secs(1));
    let debug = profluens_core::log::DebugSpec::default();
    let mut pipe = Pipeline::with(debug, false, Arc::new(clock.clone()));
    let src = pipe.add(PieceSrc::file(file.clone(), 1880));
    let demux = pipe.add(TsDemux::new(file.clone()));
    pipe.link(src.src(PieceSrc::OUT), demux.sink(TsDemux::IN)).expect("link");
    pipe.set_select_all(false);
    let _ = pipe.preroll().expect("preroll");
    let video_rec = Arc::new(Mutex::new(Recorded::default()));
    for stream_idx in [0u32, 1] {
        let pad = pipe.select(demux, stream_idx).expect("select");
        let rec = if stream_idx == 0 { Arc::clone(&video_rec) } else { Arc::default() };
        let sink = pipe.add(RecSink { rec });
        pipe.link(demux.src(pad), sink.sink(RecSink::IN)).expect("link sink");
    }
    let control = pipe.control();
    let mut stepped = pipe.step(Arc::new(clock)).expect("step");

    // Play 1 frame of Part 1, then jump into unvisited Part 2 (non-contiguous, non-transient).
    while video_rec.lock().unwrap().units.is_empty() {
        stepped.service();
        let group = (0..stepped.groups()).find(|idx| stepped.ready(*idx)).expect("ready");
        stepped.pass(group).expect("pass");
    }
    let part2_ts = Timestamp(3 * SECOND);
    control
        .seek_bytes(part2_ts, &[(profluens_core::command::ALL, part2_mid_byte, part2_ts)])
        .expect("seek into unvisited part 2");
    // Play across Break 2 well into Part 3 (would previously note a poisoned Break 2 span).
    let after_jump = video_rec.lock().unwrap().units.len();
    while video_rec.lock().unwrap().units.len() < after_jump + 25 {
        stepped.service();
        let group = (0..stepped.groups()).find(|idx| stepped.ready(*idx)).expect("ready");
        stepped.pass(group).expect("pass across break 2");
    }

    // Rewind to byte 0 and play linearly across Parts 1, 2, and 3.
    let before_linear = video_rec.lock().unwrap().units.len();
    control
        .seek_bytes(Timestamp::ZERO, &[(profluens_core::command::ALL, 0, Timestamp::ZERO)])
        .expect("seek back to 0");
    assert!(step_through(&mut stepped), "linear replay finishes");
    stepped.finish().expect("finish");

    let replay_stamps: Vec<Option<u64>> =
        video_rec.lock().unwrap().units[before_linear..].iter().map(|unit| unit.0).collect();
    assert_eq!(replay_stamps, linear_stamps, "Break 2 span was not poisoned by non-contiguous run");
}

/// A pulled seek to Timestamp::ZERO before any unit is placed lands on the first PES packet
/// after PAT/PMT without freezing contiguous tracking.
#[test]
fn pulled_seek_to_zero_before_first_unit_keeps_contiguous_tracking() {
    use profluens_core::clock::MockClock;
    use profluens_core::pipeline::{SeekMode, SeekPlan, Serves};

    struct PulledFileSrc {
        data: Vec<u8>,
    }

    impl Element for PulledFileSrc {
        fn desc(&self) -> &'static ElementDesc {
            &SRC_DESC
        }

        fn preroll(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
            ctx.publish_serves(Serves::FILE);
            Ok(())
        }

        fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
            ctx.offer_ranges(PieceSrc::OUT);
            Ok(())
        }

        fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
            while let Some(ask) = ctx.next_ask(PieceSrc::OUT) {
                let mut buffer = ask.buf;
                let from = (ask.offset as usize).min(self.data.len());
                let take =
                    (ask.len as usize).min(self.data.len() - from).min(buffer.memory.capacity());
                buffer.memory.as_mut_full()[..take].copy_from_slice(&self.data[from..from + take]);
                buffer.memory.set_len(take);
                ctx.serve(PieceSrc::OUT, ask.tag, buffer);
            }
            Ok(if ctx.asks_over(PieceSrc::OUT) { Flow::Eos } else { Flow::Ok })
        }
    }

    // Strip audio PID 0x101 packets so video PID 0x100 starts at ticks == 0 after PAT/PMT,
    // making Bisect at Timestamp::ZERO land on byte > 0 (the first video PES packet).
    let base_full = fixture("h264_aac");
    let mut base = Vec::with_capacity(base_full.len());
    for packet in base_full.as_chunks::<188>().0 {
        let pid = u16::from(packet[1] & 0x1F) << 8 | u16::from(packet[2]);
        if pid != 0x101 {
            base.extend_from_slice(packet);
        }
    }
    let first_video_offset = video_keyframe_offsets(&base, 0x100)[0];
    assert!(first_video_offset > 0, "first video PES sits after PAT/PMT");

    let mut part2 = base.clone();
    let _ = mark_first_pcr_discontinuity(&mut part2, 0x100);
    let file = [shifted(&base, 20 * 90_000), part2].concat();

    let clock = Arc::new(MockClock::starting_at(Timestamp::from_secs(1)));
    let debug = profluens_core::log::DebugSpec::default();
    let mut pipe = Pipeline::with(debug, false, clock.clone());
    let src = pipe.add(PulledFileSrc { data: file.clone() });
    let demux =
        pipe.add(TsDemux::new(file.clone()).with_len(file.len() as u64).with_duration(4 * SECOND));
    pipe.set_element_pool_bytes(demux, 64 << 10, 16, 4 << 20);
    pipe.link(src.src(PieceSrc::OUT), demux.sink(TsDemux::IN)).expect("link");
    pipe.set_select_all(false);
    let _ = pipe.preroll().expect("preroll");
    let video_rec = Arc::new(Mutex::new(Recorded::default()));
    let video_pad = pipe.select(demux, 0).expect("select video");
    let video_sink = pipe.add(RecSink { rec: Arc::clone(&video_rec) });
    pipe.link(demux.src(video_pad), video_sink.sink(RecSink::IN)).expect("link video");
    let control = pipe.control();
    let mut stepped = pipe.step(clock).expect("step");

    // Immediately issue a pulled seek to Timestamp::ZERO before any unit is placed.
    let plan = control.seek_when_ready(Timestamp::ZERO, SeekMode::Accurate);
    assert!(matches!(plan, Some(Ok(SeekPlan::Seek { .. }))), "expected seek plan, got {plan:?}");

    // Play linearly across the PCR break well into Part 2 (past both Part 2 keyframes).
    while video_rec.lock().unwrap().units.len() < 48 {
        stepped.service();
        let group = (0..stepped.groups()).find(|idx| stepped.ready(*idx)).expect("ready");
        stepped.pass(group).expect("pass");
    }
    let linear_units = video_rec.lock().unwrap().units.clone();
    let recorded_part2_pts = linear_units[30].0.expect("part 2 kf1 pts");
    let part2_kf2_pts = linear_units[45].0.expect("part 2 kf2 pts");
    assert!(recorded_part2_pts < 4 * SECOND, "recorded part 2 pts {recorded_part2_pts}");
    assert!(part2_kf2_pts > recorded_part2_pts, "part 2 kf2 past kf1");

    // Pulled seek into Part 2 (just past kf2). Without contiguous tracking surviving the initial
    // t=0 pulled seek, S1 is never noted so Bisect wraps Part 2 timestamps and lands back in Part
    // 1.
    let before_replay = video_rec.lock().unwrap().units.len();
    let target = Timestamp(part2_kf2_pts + 200_000_000);
    let plan2 = control.seek_when_ready(target, SeekMode::Accurate);
    assert!(matches!(plan2, Some(Ok(SeekPlan::Seek { .. }))), "expected part 2 seek plan");
    assert!(step_through(&mut stepped), "replay finishes");
    stepped.finish().expect("finish");

    let replay_pts = video_rec.lock().unwrap().units[before_replay].0.expect("replayed pts");
    assert!(
        replay_pts >= recorded_part2_pts && replay_pts <= part2_kf2_pts,
        "pulled seek into Part 2 reused recorded break span S1, landed at {replay_pts}"
    );
}

/// Seeking past an unvisited backward reset whose raw DTS is below the active non-zero span's
/// start (but still >= 0 in stream time) anchors transiently near seek_ns instead of jumping back.
#[test]
fn unvisited_backward_reset_relative_to_nonzero_span_start_anchors_transiently() {
    use profluens_core::clock::MockClock;
    let base = fixture("h264_aac");
    // Part 1 + Part 2 advance stream time to ~4s so Part 3's recorded span starts around 4s.
    let part1 = base.clone();
    let part2 = shifted(&base, 2 * 90_000);
    // Part 3 jumps raw timestamps to ~21.4s (recorded span S1 starts at ~4s, shift ~17.4s).
    let mut part3 = shifted(&base, 20 * 90_000);
    let _ = mark_first_pcr_discontinuity(&mut part3, 0x100);
    // Part 4 resets raw timestamps backward by 4s to ~17.4s (within ORIGIN_SLACK of S1, so
    // candidate_ns is ~0s..1s >= 0, while candidate_ns - S1.start() is ~ -3s < -2s).
    let mut part4 = shifted(&base, 16 * 90_000);
    let _ = mark_first_pcr_discontinuity(&mut part4, 0x100);

    let part4_keys = video_keyframe_offsets(&part4, 0x100);
    assert!(part4_keys.len() >= 2, "part 4 has at least 2 keyframes");
    let part4_late_byte = (part1.len() + part2.len() + part3.len()) as u64 + part4_keys[1];
    let file = [part1, part2, part3, part4].concat();

    let clock = MockClock::starting_at(Timestamp::from_secs(1));
    let debug = profluens_core::log::DebugSpec::default();
    let mut pipe = Pipeline::with(debug, false, Arc::new(clock.clone()));
    let src = pipe.add(PieceSrc::file(file.clone(), 1880));
    let demux = pipe.add(TsDemux::new(file.clone()));
    pipe.link(src.src(PieceSrc::OUT), demux.sink(TsDemux::IN)).expect("link");
    pipe.set_select_all(false);
    let _ = pipe.preroll().expect("preroll");
    let video_rec = Arc::new(Mutex::new(Recorded::default()));
    for stream_idx in [0u32, 1] {
        let pad = pipe.select(demux, stream_idx).expect("select");
        let rec = if stream_idx == 0 { Arc::clone(&video_rec) } else { Arc::default() };
        let sink = pipe.add(RecSink { rec });
        pipe.link(demux.src(pad), sink.sink(RecSink::IN)).expect("link sink");
    }
    let control = pipe.control();
    let mut stepped = pipe.step(Arc::new(clock)).expect("step");

    // Play through Part 1 (30), Part 2 (30), and 3 frames of Part 3 so S1 is recorded at ~4s.
    while video_rec.lock().unwrap().units.len() < 63 {
        stepped.service();
        let group = (0..stepped.groups()).find(|idx| stepped.ready(*idx)).expect("ready");
        stepped.pass(group).expect("pass");
    }
    let s1_start = video_rec.lock().unwrap().units[60].0.expect("part 3 start pts");
    assert!(s1_start >= 3 * SECOND, "expected S1 start >= 3s, got {s1_start}");

    // Seek directly to Part 4's second keyframe (past Break 2 so broke == false, unvisited).
    let before = video_rec.lock().unwrap().units.len();
    let target_ns = 7 * SECOND;
    let target_ts = Timestamp(target_ns);
    control
        .seek_bytes(target_ts, &[(profluens_core::command::ALL, part4_late_byte, target_ts)])
        .expect("seek into unvisited part 4");
    assert!(step_through(&mut stepped), "part 4 finishes");
    stepped.finish().expect("finish");

    let after_stamps: Vec<u64> =
        video_rec.lock().unwrap().units[before..].iter().filter_map(|unit| unit.0).collect();
    assert!(!after_stamps.is_empty(), "emitted part 4 frames");
    assert!(
        (target_ns..target_ns + SECOND).contains(&after_stamps[0]),
        "anchored transiently near 7s instead of jumping back to ~1s, got {}",
        after_stamps[0]
    );
    assert!(after_stamps.windows(2).all(|pair| pair[0] < pair[1]), "monotonic part 4 stamps");
}

/// `(presentation ns, bytes)` of each video unit handed out between two seeks.
type Stamps = Vec<(u64, usize)>;

#[derive(Clone, Copy, Debug)]
enum Op {
    /// Runs until this many video units came since the last seek.
    Play(usize),
    Seek {
        byte: u64,
        time_ns: u64,
    },
}

/// Copies of the fixture end to end, each shifted by seconds, a marked break ahead of all but
/// the first. Also the byte of each break.
fn spliced(shifts: &[u64]) -> (Vec<u8>, Vec<u64>) {
    spliced_of("h264_aac", shifts)
}

fn spliced_of(name: &str, shifts: &[u64]) -> (Vec<u8>, Vec<u64>) {
    let base = fixture(name);
    let (mut file, mut breaks) = (Vec::new(), Vec::new());
    for (index, seconds) in shifts.iter().enumerate() {
        let mut part = shifted(&base, seconds * 90_000);
        if index > 0 {
            breaks.push(file.len() as u64 + mark_first_pcr_discontinuity(&mut part, 0x100));
        }
        file.extend_from_slice(&part);
    }
    (file, breaks)
}

/// Plays `file` through `ops` and on to its end, the video per seek. A seek behind the end stops.
fn drive(file: &[u8], ops: &[Op]) -> Vec<Stamps> {
    drive_both(file, ops).into_iter().map(|[video, _]| video).collect()
}

/// As [`drive`], the video and the sound.
fn drive_both(file: &[u8], ops: &[Op]) -> Vec<[Stamps; 2]> {
    use profluens_core::clock::MockClock;
    let clock = MockClock::starting_at(Timestamp::from_secs(1));
    let debug = profluens_core::log::DebugSpec::default();
    let mut pipe = Pipeline::with(debug, false, Arc::new(clock.clone()));
    let src = pipe.add(PieceSrc::file(file.to_vec(), 1880));
    let demux = pipe.add(TsDemux::new(file.to_vec()));
    pipe.link(src.src(PieceSrc::OUT), demux.sink(TsDemux::IN)).expect("link");
    pipe.set_select_all(false);
    let _ = pipe.preroll().expect("preroll");
    let recs: [Arc<Mutex<Recorded>>; 2] = Default::default();
    let video = &recs[0];
    for (stream, rec) in (0..pipe.streams(demux).len() as u32).zip(&recs) {
        let pad = pipe.select(demux, stream).expect("select");
        let sink = pipe.add(RecSink { rec: Arc::clone(rec) });
        pipe.link(demux.src(pad), sink.sink(RecSink::IN)).expect("link sink");
    }
    let control = pipe.control();
    let mut stepped = pipe.step(Arc::new(clock)).expect("step");
    let take = || {
        recs.each_ref().map(|rec| -> Stamps {
            let units = std::mem::take(&mut rec.lock().unwrap().units);
            units.iter().map(|unit| (unit.0.expect("stamped"), unit.1)).collect()
        })
    };
    let mut phases = Vec::new();
    for &op in ops {
        match op {
            Op::Play(count) => {
                while video.lock().unwrap().units.len() < count {
                    stepped.service();
                    let Some(group) = (0..stepped.groups()).find(|idx| stepped.ready(*idx)) else {
                        break;
                    };
                    stepped.pass(group).expect("pass");
                }
            }
            Op::Seek { byte, time_ns } => {
                let at = Timestamp(time_ns);
                let played = take();
                let sought = control.seek_bytes(at, &[(profluens_core::command::ALL, byte, at)]);
                phases.push(played);
                if sought.is_err() {
                    break;
                }
            }
        }
    }
    assert!(step_through(&mut stepped), "run ends");
    stepped.finish().expect("finish");
    phases.push(take());
    phases
}

fn never_steps_back(stamps: &[(u64, usize)]) -> bool {
    stamps.windows(2).all(|pair| pair[0].0 <= pair[1].0)
}

/// A break crossed behind a seek to an unread one keeps time going on, though a break read
/// earlier starts at the same raw stamps.
#[test]
fn a_break_behind_an_unread_one_does_not_take_an_older_time_base() {
    let (file, breaks) = spliced(&[20, 0, 0, 0]);
    let linear = drive(&file, &[]).remove(0);
    let time_ns = linear[60].0;
    let played = drive(&file, &[Op::Play(35), Op::Seek { byte: breaks[1], time_ns }]);
    assert_eq!(played[1], linear[60..]);
}

/// A rewind behind a break crossed since a seek ahead stamps as the read did, whichever way the
/// clock jumped there.
#[test]
fn a_rewind_keeps_a_break_crossed_behind_a_seek_ahead() {
    for jumped in [3630, 54, 30] {
        let (file, _) = spliced(&[30, 32, jumped]);
        let linear = drive(&file, &[]).remove(0);
        let keys = video_keyframe_offsets(&file, 0x100);
        let to_key = |key: usize| Op::Seek { byte: keys[key], time_ns: linear[key * 15].0 };
        let played = drive(&file, &[Op::Play(1), to_key(2), Op::Play(48), to_key(5)]);
        assert_eq!(played[1][..48], linear[30..78], "clock at {jumped} s, read ahead");
        assert_eq!(played[2], linear[75..], "clock at {jumped} s, rewound");
    }
}

/// A seek ahead into the middle of a part guesses its time base. A read that passes there
/// without a break shows the guess wrong, so a seek back there takes the base of that read.
#[test]
fn a_guessed_time_base_goes_once_the_read_passes_it() {
    for jumped in [3630, 54, 5] {
        let (file, _) = spliced(&[30, 32, jumped]);
        let linear = drive(&file, &[]).remove(0);
        let keys = video_keyframe_offsets(&file, 0x100);
        let to_key = |key: usize| Op::Seek { byte: keys[key], time_ns: linear[key * 15].0 };
        let ops = [Op::Play(1), to_key(5), Op::Play(6), to_key(4), Op::Play(27), to_key(5)];
        let played = drive(&file, &ops);
        assert_eq!(played[2], linear[60..60 + played[2].len()], "clock at {jumped} s, passed");
        assert_eq!(played[3], linear[75..], "clock at {jumped} s, sought again");
    }
}

/// A seek into a part not read is told when the keyframe there is shown. A sound that comes out
/// ahead of it, or the reorder of its pictures, moves nothing.
#[test]
fn the_time_of_a_seek_to_an_unread_part_is_that_of_the_picture_there() {
    for (name, key) in [("h264_aac", 2), ("h264_aac", 3), ("bframes", 2), ("bframes", 3)] {
        let (file, _) = spliced_of(name, &[30, 0]);
        let linear = drive(&file, &[]).remove(0);
        let byte = video_keyframe_offsets(&file, 0x100)[key];
        let time_ns = linear[key * 15].0;
        let played = drive(&file, &[Op::Play(3), Op::Seek { byte, time_ns }]);
        assert_eq!(played[1], linear[key * 15..], "{name} at keyframe {key}");
    }
}

/// Random splices and seeks to keyframes. What was read on from the start is stamped as then,
/// and no seek makes time step back.
#[test]
fn random_seeks_over_splices_stamp_as_the_linear_read() {
    const SEEDS: u64 = 400;
    const SHIFTS: [u64; 7] = [0, 0, 5, 20, 40, 3600, 90_000];
    let mut reread = 0;
    for seed in 1..=SEEDS {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut below = |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 20) as usize % bound
        };
        let shifts: Vec<u64> = (0..2 + below(3)).map(|_| SHIFTS[below(SHIFTS.len())]).collect();
        let (file, _) = spliced(&shifts);
        let linear = drive(&file, &[]).remove(0);
        let keys = video_keyframe_offsets(&file, 0x100);
        let (mut ops, mut sought) = (Vec::new(), Vec::new());
        for _ in 0..1 + below(3) {
            ops.push(Op::Play(1 + below(50)));
            let key = below(keys.len());
            ops.push(Op::Seek { byte: keys[key], time_ns: linear[key * 15].0 });
            sought.push(key * 15);
        }
        let played = drive(&file, &ops);
        let mut reached = played[0].len();
        for (stamps, &start) in played[1..].iter().zip(&sought) {
            let case = format!("seed {seed} shifts {shifts:?} ops {ops:?}");
            assert!(never_steps_back(stamps), "{case} stepped back {stamps:?}");
            if start < reached && !stamps.is_empty() {
                assert_eq!(stamps[..], linear[start..start + stamps.len()], "{case}");
                reread += 1;
            }
            if start <= reached {
                reached = reached.max(start + stamps.len());
            }
        }
    }
    assert!(reread > 100, "only {reread} seeks into what was read");
}

/// Moves the sound packets of each group ahead of its pictures, so a break is met on the sound and
/// none follows the last keyframe. The first packet of a part holds its PCR and stays.
fn sound_ahead(part: &mut [u8]) {
    let mut bounds = video_keyframe_offsets(part, 0x100);
    bounds.push(part.len() as u64);
    for (group, bound) in bounds.windows(2).enumerate() {
        let from = bound[0] as usize + if group == 0 { 188 } else { 0 };
        let (sound, rest): (Vec<_>, Vec<_>) = part[from..bound[1] as usize]
            .chunks(188)
            .partition(|packet| (packet[1] & 0x1F, packet[2]) == (1, 1));
        let packets = [sound.concat(), rest.concat()].concat();
        part[from..bound[1] as usize].copy_from_slice(&packets);
    }
}

/// Copies of the fixture with the sound ahead, each shifted by seconds, breaks marked or not. Null
/// packets between them keep a read from running into the next part.
fn spliced_sound_ahead(shifts: &[u64], marked: bool) -> Vec<u8> {
    spliced_sound_ahead_of("h264_aac", shifts, marked)
}

fn spliced_sound_ahead_of(name: &str, shifts: &[u64], marked: bool) -> Vec<u8> {
    let part = |(index, seconds): (usize, &u64)| {
        let mut part = shifted(&fixture(name), seconds * 90_000);
        if marked && index > 0 {
            let _ = mark_first_pcr_discontinuity(&mut part, 0x100);
        }
        sound_ahead(&mut part);
        let mut null = [0xFF; 188];
        null[..4].copy_from_slice(&[0x47, 0x1F, 0xFF, 0x10]);
        part.extend(null.repeat(1400));
        part
    };
    shifts.iter().enumerate().flat_map(part).collect()
}

/// The sound without the config, which goes out ahead of the first unit wherever that is.
fn sound(units: &Stamps) -> &[(u64, usize)] {
    &units[units.iter().take_while(|unit| unit.1 == 2).count()..]
}

/// Behind a seek to the last keyframe of a part no sound is heard ahead of the break, so its
/// stamp alone does not show one. The break is known where the read came by it before.
#[test]
fn an_unmarked_break_read_before_is_one_to_a_sound_not_heard_since_a_seek() {
    for shifts in [[3600, 0], [40, 33], [40, 25]] {
        let file = spliced_sound_ahead(&shifts, false);
        let [linear, linear_sound] = drive_both(&file, &[]).remove(0);
        let key = video_keyframe_offsets(&file, 0x100)[1];
        let back = Op::Seek { byte: key, time_ns: linear[15].0 };
        let [played, heard] = drive_both(&file, &[Op::Play(40), back]).remove(1);
        assert_eq!(played, linear[15..], "clocks at {shifts:?} s");
        assert_eq!(sound(&heard), &sound(&linear_sound)[95..], "clocks at {shifts:?} s");
    }
}

/// A step back not read before looks like a late sound, but the sound was read further than that
/// ahead of the keyframe. All goes on as read from the start, there again too.
#[test]
fn an_unmarked_step_back_first_met_on_the_sound_is_held_to_the_sound_read_before() {
    let file = spliced_sound_ahead(&[0, 8, 5, 5], false);
    let [linear, linear_sound] = drive_both(&file, &[]).remove(0);
    let key = video_keyframe_offsets(&file, 0x100)[3];
    let back = Op::Seek { byte: key, time_ns: linear[45].0 };
    let start = Op::Seek { byte: 0, time_ns: 0 };
    let mut runs = drive_both(&file, &[Op::Play(46), back, Op::Play(60), start]);
    let [again, again_sound] = runs.remove(2);
    let [played, heard] = runs.remove(1);
    assert_eq!(played, linear[45..45 + played.len()]);
    let heard = sound(&heard);
    assert!(linear_sound.windows(heard.len()).any(|read| read == heard), "{heard:?}");
    assert_eq!((again, again_sound), (linear, linear_sound));
}

/// As above where the sound would even lie ahead of the start of the stream. That tells it.
#[test]
fn an_unmarked_step_back_ahead_of_the_start_of_the_stream_is_one_to_a_sound() {
    for back_to in [35, 0] {
        let file = spliced_sound_ahead(&[40, 42, back_to], false);
        let linear = drive(&file, &[]).remove(0);
        let key = video_keyframe_offsets(&file, 0x100)[3];
        let sought = Op::Seek { byte: key, time_ns: linear[45].0 };
        let [played, heard] = drive_both(&file, &[Op::Play(3), sought]).remove(1);
        assert!(never_steps_back(&played), "{played:?}");
        let first = sound(&heard).iter().map(|unit| unit.0).min();
        assert!(first >= Some(linear[45].0), "{back_to} s, sound from {first:?}");
    }
}

/// The clock of a part not read yet is an hour ahead and nothing marks it. That is no hour of the
/// film, the picture is shown at the time sought.
#[test]
fn an_unread_part_with_its_clock_far_ahead_is_shown_at_the_time_sought() {
    for marked in [false, true] {
        let file = spliced_sound_ahead(&[0, 3600], marked);
        let linear = drive(&file, &[]).remove(0);
        let byte = video_keyframe_offsets(&file, 0x100)[3];
        let sought = Op::Seek { byte, time_ns: linear[45].0 };
        let played = drive(&file, &[Op::Play(3), sought]).remove(1);
        assert_eq!(played, linear[45..], "marked {marked}");
    }
}

/// The sound of the clip ends behind its pictures, so the next part starts behind the sound. That
/// was read ahead of the keyframe sought and is not heard again.
#[test]
fn a_break_behind_a_seek_back_starts_behind_a_sound_read_before_it() {
    for marked in [false, true] {
        let file = spliced_sound_ahead_of("wrap", &[0, 3600], marked);
        let linear = drive(&file, &[]).remove(0);
        let key = video_keyframe_offsets(&file, 0x100)[1];
        let back = Op::Seek { byte: key, time_ns: linear[15].0 };
        let played = drive(&file, &[Op::Play(20), back]).remove(1);
        assert_eq!(played, linear[15..], "marked {marked}");
    }
}

/// The last picture of a part ends at the packet that marks the break and is of the old clock.
#[test]
fn a_picture_that_ends_at_a_marked_break_leaves_the_break_to_the_next() {
    for shifts in [[0, 3600], [0, 5], [40, 37]] {
        let file = spliced_sound_ahead(&shifts, true);
        let linear = drive(&file, &[]).remove(0);
        let last = linear[29].0 - linear[28].0;
        assert!((66_000_000..67_000_000).contains(&last), "{shifts:?} last picture {last} ns on");
        let next = linear[30].0.checked_sub(linear[28].0);
        assert!(next.is_some_and(|ns| ns < 100_000_000), "{shifts:?} next part {next:?} ns on");
    }
}
