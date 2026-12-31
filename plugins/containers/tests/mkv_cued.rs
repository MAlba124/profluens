//! A selection of subtitle tracks alone is read where the Cues place its blocks.

#![cfg(all(feature = "mkv_demux", feature = "mkv_mux"))]
// Test code. The allocation ban is for element hot paths.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use profluens_containers::mkv::ebml::{self, id};
use profluens_containers::mkv::{
    Cue, Cues, MatroskaWriter, MkvDemux, TrackConfig, parse_cue_tracks, parse_seek_head,
};
use profluens_core::batch::Inputs;
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::format::OfferDesc;
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::pull::Ask;

const MS: u64 = 1_000_000;
const PICTURE: usize = 20_000;

static BYTES: [OfferDesc; 1] = [OfferDesc::any("bytes")];
static SRC_PADS: [PadDesc; 1] = [PadDesc { name: "src", offers: &BYTES }];
static SRC: ElementDesc = ElementDesc {
    name: "memsrc",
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
static ANY: [OfferDesc; 1] = [OfferDesc::wildcard()];
static REC_PADS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &ANY }];
static REC: ElementDesc = ElementDesc {
    name: "rec",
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

struct MemSrc {
    data: Vec<u8>,
    pull: bool,
    pos: usize,
    served: Arc<AtomicU64>,
}

impl Element for MemSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        if self.pull {
            ctx.offer_ranges(SrcPad(0));
        }
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        if self.pull {
            while let Some(Ask { offset, len, tag, mut buf }) = ctx.next_ask(SrcPad(0)) {
                let from = (offset as usize).min(self.data.len());
                let to = (from + len as usize).min(self.data.len());
                buf.memory.as_mut_full()[..to - from].copy_from_slice(&self.data[from..to]);
                buf.memory.set_len(to - from);
                self.served.fetch_add((to - from) as u64, Ordering::Relaxed);
                ctx.serve(SrcPad(0), tag, buf);
            }
            return Ok(if ctx.asks_over(SrcPad(0)) { Flow::Eos } else { Flow::Ok });
        }
        if self.pos >= self.data.len() {
            return Ok(Flow::Eos);
        }
        let Some(mut buf) = ctx.try_alloc() else {
            return Ok(Flow::Ok);
        };
        let n = buf.memory.capacity().min(self.data.len() - self.pos);
        buf.memory.as_mut_full()[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        buf.memory.set_len(n);
        self.served.fetch_add(n as u64, Ordering::Relaxed);
        ctx.out(SrcPad(0)).push(buf);
        self.pos += n;
        Ok(Flow::Ok)
    }
}

type Frames = Vec<(u64, Vec<u8>)>;
/// Each buffer's pts, duration and bytes.
type Timed = Vec<(u64, Option<u64>, Vec<u8>)>;
type Got = Arc<Mutex<Timed>>;

struct Rec(Got);

impl Element for Rec {
    fn desc(&self) -> &'static ElementDesc {
        &REC
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(buf) = inputs.pop() {
            let at = (buf.pts.0, buf.duration.nanos(), buf.memory.data().to_vec());
            self.0.lock().unwrap().push(at);
        }
        Ok(Flow::Ok)
    }
}

fn film() -> Vec<u8> {
    film_of(1_000, 1_200, PICTURE)
}

fn film_of(key: u64, every: u64, picture: usize) -> Vec<u8> {
    let text = TrackConfig::audio(2, "S_TEXT/UTF8", Vec::new(), 0.0, 0, 0);
    let mut w = MatroskaWriter::new(vec![TrackConfig::vp8(1, 320, 240), text]);
    w.enable_cues();
    w.set_duration_ns(10_000 * MS);
    let mut out = Vec::new();
    w.write_header(&mut out).unwrap();
    let picture = vec![7u8; picture];
    for t in (0..10_000u64).step_by(40) {
        w.write_frame(&mut out, 1, t * MS, &picture, t % key == 0).unwrap();
        if t % every == 0 {
            w.write_frame(&mut out, 2, t * MS, format!("caption {}", t / every).as_bytes(), true)
                .unwrap();
        }
    }
    w.finalize(&mut out);
    out
}

fn header(file: &[u8]) -> Vec<u8> {
    file[..file.windows(4).position(|w| w == id::CLUSTER).expect("a Cluster")].to_vec()
}

fn run(file: &[u8], pull: bool, tracks: &[u64]) -> (Vec<Frames>, u64) {
    run_with(file, pull, tracks, None)
}

fn run_with(file: &[u8], pull: bool, tracks: &[u64], slots: Option<u32>) -> (Vec<Frames>, u64) {
    let (got, served) = run_timed(file, pull, tracks, slots);
    let untimed = |t: Timed| t.into_iter().map(|(pts, _, bytes)| (pts, bytes)).collect();
    (got.into_iter().map(untimed).collect(), served)
}

fn run_timed(file: &[u8], pull: bool, tracks: &[u64], slots: Option<u32>) -> (Vec<Timed>, u64) {
    run_demux(MkvDemux::new(header(file)), file, pull, tracks, slots)
}

fn run_demux(
    demux: MkvDemux,
    file: &[u8],
    pull: bool,
    tracks: &[u64],
    slots: Option<u32>,
) -> (Vec<Timed>, u64) {
    let mut p = profluens_reactor::pipeline();
    if let Some(n) = slots {
        p.set_pool(4096, n);
    }
    let served = Arc::new(AtomicU64::new(0));
    let src = p.add(MemSrc { data: file.to_vec(), pull, pos: 0, served: Arc::clone(&served) });
    let demux = p.add(demux);
    p.link(src.src(SrcPad(0)), demux.sink(MkvDemux::IN)).expect("src ! demux");
    let pads = p.preroll().expect("preroll").srcs;
    let mut got = Vec::new();
    for (n, pad) in pads.iter().enumerate().filter(|(n, _)| tracks.contains(&(*n as u64 + 1))) {
        let g: Got = Arc::default();
        let rec = p.add(Rec(Arc::clone(&g)));
        p.link(pad.element.src(pad.pad), rec.sink(SinkPad(0)))
            .unwrap_or_else(|e| panic!("pad {n}: {e}"));
        got.push(g);
    }
    p.run().expect("run");
    let got = got.iter().map(|g| g.lock().unwrap().clone()).collect();
    (got, served.load(Ordering::Relaxed))
}

#[test]
fn the_writer_cues_every_subtitle_block_with_its_place() {
    let file = film();
    let info = parse_seek_head(&header(&file)).expect("a SeekHead");
    let at = (info.segment_data_start + info.cues_pos.expect("Cues")) as usize;
    let cues = parse_cue_tracks(&file[at..], info.segment_data_start, info.timestamp_scale);
    let text: Vec<_> = cues.iter().filter(|c| c.track == 2).collect();
    assert_eq!(text.len(), 9, "a caption every 1.2 s over 10 s");
    assert!(text.iter().all(|c| c.relative.is_some()));
    assert!(
        cues.iter().filter(|c| c.track == 1).all(|c| c.relative.is_none()),
        "keyframes cue their Cluster"
    );
}

#[test]
fn subtitles_alone_are_read_at_their_cues_and_the_same_as_walked() {
    let file = film();
    let (pushed, _) = run(&file, false, &[2]);
    let (cued, served) = run(&file, true, &[2]);
    let (walked, walked_served) = run(&file, true, &[1, 2]);
    let captions: Vec<(u64, String)> =
        pushed[0].iter().map(|(t, b)| (t / MS, String::from_utf8_lossy(b).into_owned())).collect();
    assert_eq!(captions.len(), 9, "{captions:?}");
    assert_eq!(captions[1], (1_200, "caption 1".to_string()));
    assert_eq!(cued[0], pushed[0], "read at the cues as walked pushed");
    assert_eq!(walked[1], pushed[0], "walked pulled with the picture");
    let len = file.len() as u64;
    assert!(served < len / 100, "{served} of {len} read");
    assert!(walked_served > len / 2, "a walk reads the file, {walked_served} of {len}");
}

fn off_by_one(file: &[u8]) -> Vec<u8> {
    let info = parse_seek_head(&header(file)).expect("a SeekHead");
    let at = (info.segment_data_start + info.cues_pos.expect("Cues")) as usize;
    let mut out = file.to_vec();
    let mut i = at;
    while i + 2 < out.len() {
        if out[i] == id::CUE_RELATIVE_POSITION[0] && out[i + 1] == 0x81 && out[i + 2] < 255 {
            out[i + 2] += 1;
            i += 3;
        } else if out[i] == id::CUE_RELATIVE_POSITION[0] && out[i + 1] == 0x82 {
            let v = u16::from_be_bytes([out[i + 2], out[i + 3]]).wrapping_add(1);
            out[i + 2..i + 4].copy_from_slice(&v.to_be_bytes());
            i += 4;
        } else {
            i += 1;
        }
    }
    out
}

#[test]
fn positions_that_are_off_have_the_file_walked() {
    let file = film();
    let bad = off_by_one(&file);
    let (pushed, _) = run(&file, false, &[2]);
    let (got, served) = run(&bad, true, &[2]);
    assert_eq!(got[0], pushed[0], "every caption, once");
    assert!(served > bad.len() as u64 / 2, "walked, {served} read");
}

#[test]
fn more_captions_than_buffers_all_come_out() {
    let file = film_of(80, 80, 600);
    let (pushed, _) = run_with(&file, false, &[2], Some(16));
    let (cued, _) = run_with(&file, true, &[2], Some(16));
    assert_eq!(pushed[0].len(), 125);
    assert_eq!(cued[0], pushed[0]);
}

/// A video, a PGS and a text track, a caption on each every `every` ms, their blocks without a
/// BlockDuration.
fn captioned(every: u64, cues: bool) -> Vec<u8> {
    let pgs = TrackConfig::audio(2, "S_HDMV/PGS", Vec::new(), 0.0, 0, 0);
    let text = TrackConfig::audio(3, "S_TEXT/UTF8", Vec::new(), 0.0, 0, 0);
    let mut w = MatroskaWriter::new(vec![TrackConfig::vp8(1, 320, 240), pgs, text]);
    if cues {
        w.enable_cues();
    }
    w.set_duration_ns(10_000 * MS);
    let mut out = Vec::new();
    w.write_header(&mut out).unwrap();
    let picture = vec![7u8; 2_000];
    for t in (0..10_000u64).step_by(40) {
        w.write_frame(&mut out, 1, t * MS, &picture, t % 1_000 == 0).unwrap();
        if t % every == 0 {
            w.write_frame(&mut out, 2, t * MS, &[0x16, (t / every) as u8], true).unwrap();
            w.write_frame(&mut out, 3, t * MS, format!("caption {}", t / every).as_bytes(), true)
                .unwrap();
        }
    }
    w.finalize(&mut out);
    out
}

/// Each caption's start and duration in ms.
fn spans(got: &Timed) -> Vec<(u64, Option<u64>)> {
    got.iter().map(|(pts, dur, _)| (pts / MS, dur.map(|d| d / MS))).collect()
}

/// Every caption of a track `every` ms apart over 10 s ends at the next, the last at none.
fn each_until_the_next(every: u64) -> Vec<(u64, Option<u64>)> {
    let starts: Vec<u64> = (0..10_000).step_by(every as usize).collect();
    let last = starts.len() - 1;
    starts.iter().enumerate().map(|(i, &t)| (t, (i < last).then_some(every))).collect()
}

#[test]
fn a_caption_without_a_block_duration_ends_at_its_tracks_next_by_the_cues() {
    let file = captioned(1_600, true);
    let want = each_until_the_next(1_600);
    for (tracks, how) in [(&[2u64, 3][..], "read at the cues"), (&[1, 2, 3][..], "walked")] {
        let (got, _) = run_timed(&file, true, tracks, None);
        let (pgs, text) = (&got[got.len() - 2], &got[got.len() - 1]);
        assert_eq!(spans(pgs), want, "bitmap {how}");
        assert_eq!(spans(text), want, "text {how}");
    }
}

/// Old files have a block for each segment of a PGS set, all of one time. They go out as one with
/// the duration of the first, however the captions are read.
#[test]
fn a_pgs_set_of_several_blocks_goes_out_whole() {
    let segment = |kind: u8, len: u8| [&[kind, 0, len][..], &vec![kind; len as usize]].concat();
    let set = [segment(0x16, 19), segment(0x17, 10), segment(0x15, 90), segment(0x80, 0)];
    // the sets behind `endless` have an end
    let film = |endless: u64, cues: bool| {
        let pgs = TrackConfig::audio(2, "S_HDMV/PGS", Vec::new(), 0.0, 0, 0);
        let mut w = MatroskaWriter::new(vec![TrackConfig::vp8(1, 320, 240), pgs]);
        if cues {
            w.enable_cues();
        }
        w.set_duration_ns(10_000 * MS);
        let mut out = Vec::new();
        w.write_header(&mut out).unwrap();
        for t in (0..10_000u64).step_by(40) {
            w.write_frame(&mut out, 1, t * MS, &[7; 2_000], t % 1_000 == 0).unwrap();
            if t % 800 == 0 {
                for part in &set[..if t < endless { 3 } else { 4 }] {
                    w.write_frame(&mut out, 2, t * MS, part, true).unwrap();
                }
            }
        }
        w.finalize(&mut out);
        out
    };
    for (cues, pull, tracks) in [
        (false, false, &[1u64, 2][..]),
        (false, true, &[1, 2]),
        (true, true, &[1, 2]),
        (true, true, &[2]),
    ] {
        let how = format!("cues {cues}, pull {pull}, {tracks:?}");
        let (got, _) = run_timed(&film(0, cues), pull, tracks, None);
        let pgs = got.last().unwrap();
        assert_eq!(spans(pgs), each_until_the_next(800), "{how}");
        assert!(pgs.iter().all(|(_, _, bytes)| *bytes == set.concat()), "{how}");
        // the first shows that the track has no end segments, the others wait for none
        let (got, _) = run_timed(&film(u64::MAX, cues), pull, tracks, None);
        let pgs = got.last().unwrap();
        assert_eq!(pgs[0].2, set[..3].concat(), "{how}");
        assert_eq!(pgs.len(), 1 + 12 * 3, "{how}");
        // the end of the third is not joined to it, the ones behind it are whole again
        let (got, _) = run_timed(&film(1_600, cues), pull, tracks, None);
        let pgs = got.last().unwrap();
        assert_eq!(pgs.len(), 1 + 3 + 4 + 10, "{how}");
        assert!(pgs[8..].iter().all(|(_, _, bytes)| *bytes == set.concat()), "{how}");
    }
}

#[test]
fn an_uncued_caption_ends_at_its_next_block_read_within_the_wait() {
    let file = captioned(800, false);
    let want = each_until_the_next(800);
    for pull in [false, true] {
        let (got, _) = run_timed(&file, pull, &[1, 2, 3], None);
        assert_eq!(got[0].len(), 250, "every picture, pulled {pull}");
        assert_eq!(spans(&got[1]), want, "bitmap, pulled {pull}");
        assert_eq!(spans(&got[2]), want, "text, pulled {pull}");
    }
}

#[test]
fn an_uncued_caption_whose_next_block_lies_past_the_wait_goes_without_a_duration() {
    let file = captioned(1_600, false);
    let (got, _) = run_timed(&file, true, &[1, 2, 3], None);
    let starts: Vec<u64> = (0..10_000).step_by(1_600).collect();
    let none: Vec<(u64, Option<u64>)> = starts.iter().map(|&t| (t, None)).collect();
    assert_eq!(spans(&got[1]), none, "the pictures ran a second past each");
    let (alone, _) = run_timed(&file, true, &[2, 3], None);
    assert_eq!(spans(&alone[0]), each_until_the_next(1_600), "nothing else read, it waits");
}

/// A second of video each Cluster and a caption of a `codec` track in it, its settings and
/// identifier in a BlockAdditional, with Cues that place the caption.
fn with_additions(codec: &str) -> (Vec<u8>, Cues) {
    let text = TrackConfig::audio(2, codec, Vec::new(), 0.0, 0, 0);
    let mut writer = MatroskaWriter::new(vec![TrackConfig::vp8(1, 320, 240), text]);
    writer.set_duration_ns(4_000 * MS);
    let mut out = Vec::new();
    writer.write_header(&mut out).unwrap();
    let mut cues = Vec::new();
    for sec in 0..4u64 {
        let mut cluster = Vec::new();
        ebml::write_uint(&mut cluster, id::TIMESTAMP, sec * 1_000);
        let picture = [&[0x81, 0, 0, 0x80][..], &[7; 2_000]].concat();
        ebml::write_binary(&mut cluster, id::SIMPLE_BLOCK, &picture);
        let cue = |track, relative| Cue {
            time_ns: sec * 1_000 * MS,
            track,
            byte: out.len() as u64,
            duration_ns: None,
            relative,
        };
        cues.extend([cue(1, None), cue(2, Some(cluster.len() as u64))]);
        let mut more = Vec::new();
        let addition = format!("line:{sec}0%\ncue-{sec}\n");
        ebml::write_binary(&mut more, id::BLOCK_ADDITIONAL, addition.as_bytes());
        let mut additions = Vec::new();
        ebml::write_binary(&mut additions, id::BLOCK_MORE, &more);
        let mut group = Vec::new();
        let block = [&[0x82, 0, 0, 0][..], format!("caption {sec}").as_bytes()].concat();
        ebml::write_binary(&mut group, id::BLOCK, &block);
        ebml::write_uint(&mut group, id::BLOCK_DURATION, 500);
        // one without, as mkvmerge leaves a cue of no settings
        if sec != 3 {
            ebml::write_binary(&mut group, id::BLOCK_ADDITIONS, &additions);
        }
        ebml::write_binary(&mut cluster, id::BLOCK_GROUP, &group);
        ebml::write_binary(&mut out, id::CLUSTER, &cluster);
    }
    (out, Cues::of(&cues))
}

/// The Matroska WebVTT mapping keeps a cue's settings and identifier beside its Block.
#[test]
fn a_caption_read_at_its_cue_keeps_its_block_additions() {
    let vtt = |sec: u64| match sec {
        3 => "\n\ncaption 3".to_string(),
        _ => format!("cue-{sec}\nline:{sec}0%\ncaption {sec}"),
    };
    let plain = |sec: u64| format!("caption {sec}");
    let cases: [(&str, &dyn Fn(u64) -> String); 2] =
        [("S_TEXT/WEBVTT", &vtt), ("S_TEXT/UTF8", &plain)];
    for (codec, text) in cases {
        let (file, cues) = with_additions(codec);
        let want: Vec<String> = (0..4).map(text).collect();
        for (pull, tracks) in [(false, &[1, 2][..]), (true, &[1, 2]), (false, &[2]), (true, &[2])] {
            let demux = MkvDemux::new(header(&file)).with_cues(cues.clone(), Some(0));
            let (got, served) = run_demux(demux, &file, pull, tracks, None);
            let texts: Vec<String> = got[got.len() - 1]
                .iter()
                .map(|(_, _, bytes)| String::from_utf8_lossy(bytes).into_owned())
                .collect();
            assert_eq!(texts, want, "{codec}, pulled {pull}, tracks {tracks:?}, {served} read");
        }
    }
}

fn at_cues(file: &[u8]) -> usize {
    let info = parse_seek_head(&header(file)).expect("a SeekHead");
    (info.segment_data_start + info.cues_pos.expect("Cues")) as usize
}

/// `file` with the caption cues of which `lost` tells by their number naming a track there is not.
fn uncued(file: &[u8], lost: fn(usize) -> bool) -> Vec<u8> {
    let (at, mut out) = (at_cues(file), file.to_vec());
    let named = [id::CUE_TRACK[0], 0x81, 2];
    let found: Vec<usize> = (at..out.len() - 2).filter(|&i| out[i..i + 3] == named).collect();
    assert_eq!(found.len(), 9, "a cue for each caption");
    found.iter().enumerate().filter(|(n, _)| lost(*n)).for_each(|(_, &i)| out[i + 2] = 9);
    out
}

/// `file` with the MuxingApp another of the same length, or none.
fn muxed_by(file: &[u8], app: Option<&str>) -> Vec<u8> {
    let at = file.windows(2).position(|two| two == id::MUXING_APP).expect("a MuxingApp");
    let len = usize::from(file[at + 2] & 0x7F);
    let mut out = file.to_vec();
    match app {
        Some(app) => out[at + 3..at + 3 + len].copy_from_slice(app.as_bytes()),
        // a Void as long
        None => out[at..at + 2].copy_from_slice(&[0xEC, 0x80 | (len as u8 + 1)]),
    }
    out
}

/// Cues for each caption are only recommended (RFC 9559 section 22.1). A track read at its cues
/// alone lost the lines without one, so that is left to a muxer known to cue each.
#[test]
fn captions_a_muxer_may_leave_uncued_are_walked() {
    let file = film();
    let (pushed, _) = run(&file, false, &[2]);
    assert_eq!(pushed[0].len(), 9);
    let half = |n: usize| n % 2 == 1;
    for (name, film, walks) in [
        ("ours", file.clone(), false),
        ("another, all cued", muxed_by(&file, Some("someone-else1")), true),
        ("another, half cued", muxed_by(&uncued(&file, half), Some("someone-else1")), true),
        ("none, half cued", muxed_by(&uncued(&file, half), None), true),
        ("none, all cued", muxed_by(&file, None), true),
        ("ours, none cued", uncued(&file, |_| true), true),
    ] {
        let (got, served) = run(&film, true, &[2]);
        assert_eq!(got[0], pushed[0], "{name}");
        let len = film.len() as u64;
        assert_eq!(served > len / 2, walks, "{name}, {served} of {len} octets read");
        assert!(walks || served < len / 100, "{name}, {served} of {len} octets read");
    }
}

/// A sound of a codec not known goes out as it is, no muxer cues each of its blocks.
#[test]
fn a_sound_of_an_unknown_codec_is_walked() {
    let sound = TrackConfig::audio(2, "A_UNHEARD_OF", Vec::new(), 48_000.0, 2, 0);
    let mut w = MatroskaWriter::new(vec![TrackConfig::vp8(1, 320, 240), sound]);
    w.enable_cues();
    let mut file = Vec::new();
    w.write_header(&mut file).unwrap();
    for t in (0..4_000u64).step_by(40) {
        w.write_frame(&mut file, 1, t * MS, &[7; 400], t % 1_000 == 0).unwrap();
        w.write_frame(&mut file, 2, t * MS, &t.to_be_bytes(), true).unwrap();
    }
    w.finalize(&mut file);
    // the keyframes' cues named for the sound, with a place in their Clusters that is its block's
    let info = parse_seek_head(&header(&file)).unwrap();
    let mut cues = Vec::new();
    for cluster in file.windows(4).enumerate().filter(|(_, four)| *four == id::CLUSTER) {
        let start = ebml::read_element_header(&file, cluster.0).unwrap().data_start;
        let end = file.len().min(start + 2_000);
        let block = [id::SIMPLE_BLOCK[0], 0x8C, 0x82];
        let Some(place) = file[start..end].windows(3).position(|three| three == block) else {
            continue;
        };
        let (time_ns, byte) = (cues.len() as u64 * 1_000 * MS, cluster.0 as u64);
        cues.push(Cue { time_ns, track: 2, byte, duration_ns: None, relative: Some(place as u64) });
    }
    assert!(cues.len() > 2 && info.cues_pos.is_some());
    let demux = MkvDemux::new(header(&file)).with_cues(Cues::of(&cues), None);
    let (got, _) = run_demux(demux, &file, true, &[2], None);
    assert_eq!(got[0].len(), 100, "every packet, cued or not");
}

/// mkvmerge 103 cues each line of both tracks, three of them at one time, and is taken at its word.
#[test]
fn a_file_of_mkvmerge_is_read_by_its_cues() {
    let file = include_bytes!("fixtures/mkv/mkvmerge.mks");
    assert!(profluens_containers::mkv::Parsed::of(&header(file)).unwrap().cues_captions);
    let info = parse_seek_head(&header(file)).unwrap();
    let cues = parse_cue_tracks(&file[at_cues(file)..], info.segment_data_start, MS);
    let (pushed, _) = run(file, false, &[1, 2]);
    for (track, got) in (1..).zip(&pushed) {
        let own = cues.iter().filter(|cue| cue.track == track && cue.relative.is_some());
        assert_eq!((got.len(), own.count()), (30, 30), "track {track}");
        assert_eq!(&run(file, true, &[track]).0[0], got, "track {track}");
    }
}

/// The releases of ffmpeg taken at their word in `cues_every_caption`, by the one installed.
#[test]
fn the_ffmpeg_here_cues_every_caption_when_it_is_one_taken_at_its_word() {
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("mkv_cued");
    std::fs::create_dir_all(&dir).unwrap();
    let mut lines = String::new();
    for n in 0..200u64 {
        // some up together, some alike in time, some right after another
        let (from, to) = (n / 3 * 700, n / 3 * 700 + 300 + n % 5 * 400);
        let stamp =
            |ms: u64| format!("00:{:02}:{:02},{:03}", ms / 60_000, ms / 1_000 % 60, ms % 1_000);
        lines += &format!("{}\n{} --> {}\nline {n}\n\n", n + 1, stamp(from), stamp(to));
    }
    let (srt, made) = (dir.join("lines.srt"), dir.join(format!("{}.mkv", std::process::id())));
    std::fs::write(&srt, lines).unwrap();
    let ok = std::process::Command::new("ffmpeg")
        .env_remove("LD_LIBRARY_PATH")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=d=50:s=64x48:r=5", "-i"])
        .arg(&srt)
        .args(["-map", "0", "-map", "1", "-map", "1", "-map", "1"])
        .args(["-c:s:0", "srt", "-c:s:1", "ass", "-c:s:2", "webvtt"])
        .arg(&made)
        .status()
        .is_ok_and(|status| status.success());
    if !ok {
        eprintln!("skipped: no ffmpeg");
        return;
    }
    let file = std::fs::read(&made).unwrap();
    let _ = std::fs::remove_file(&made);
    if !profluens_containers::mkv::Parsed::of(&header(&file)).unwrap().cues_captions {
        eprintln!("skipped: a release not taken at its word");
        return;
    }
    let info = parse_seek_head(&header(&file)).unwrap();
    let cues = parse_cue_tracks(&file[at_cues(&file)..], info.segment_data_start, MS);
    let (pushed, _) = run(&file, false, &[2, 3, 4]);
    for (track, got) in (2..).zip(&pushed) {
        let own = cues.iter().filter(|cue| cue.track == track && cue.relative.is_some());
        assert_eq!((got.len(), own.count()), (200, 200), "track {track}");
        assert_eq!(&run(&file, true, &[track]).0[0], got, "track {track}");
    }
}

/// The Cues of the first of two joined files name nothing of the second. Behind a single file one
/// small read tells that nothing follows, whatever is appended to it.
#[test]
fn captions_alone_play_on_into_a_file_joined_behind() {
    let file = film();
    let first = run(&file, false, &[2]).0;
    let segment = ebml::read_element_header(&file, 0).unwrap().data_end().unwrap().unwrap();
    // the second with its EBML head and without
    for from in [0, segment] {
        let joined = [&file[..], &file[from..]].concat();
        let (pushed, _) = run(&joined, false, &[2]);
        assert_eq!(pushed[0].len(), 18);
        let (pulled, _) = run(&joined, true, &[2]);
        assert_eq!(pulled[0], pushed[0], "from {from}");
    }
    for junk in [0, b'A'] {
        let padded = [&file[..], &vec![junk; 1 << 20]].concat();
        let (pulled, served) = run(&padded, true, &[2]);
        assert_eq!(pulled[0], first[0]);
        // the read of the Cues takes in 64 KiB of it
        assert!(served < 128 << 10, "{served} octets read");
    }
}

/// The blocks of `film` up to 80 ms stamped 200 ms earlier, below zero, and the caption among
/// them left out of the Cues. FFmpeg writes that with `-avoid_negative_ts disabled`.
fn below_zero(film: &[u8]) -> Vec<u8> {
    let mut out = uncued(film, |nth| nth == 0);
    let mut at = header(film).len();
    let cluster = ebml::read_element_header(film, at).expect("a Cluster");
    at = cluster.data_start;
    let mut moved = 0;
    while moved < 4 {
        let child = ebml::read_element_header(film, at).expect("a child");
        if child.id == id::SIMPLE_BLOCK {
            let rel = child.data_start + 1;
            let ticks = i16::from_be_bytes([out[rel], out[rel + 1]]) - 200;
            out[rel..rel + 2].copy_from_slice(&ticks.to_be_bytes());
            moved += 1;
        }
        at = child.data_start + child.size.expect("a size") as usize;
    }
    out
}

/// A CueTime is unsigned (RFC 9559 section 5.1.5.1.1), so no Cues names a caption below zero. The
/// first Cluster is walked for them while its blocks lie there, pictures alone a second on.
#[test]
fn captions_below_zero_no_cue_names_are_read_alone() {
    let film = below_zero(&film());
    let (pushed, _) = run_timed(&film, false, &[2], None);
    assert_eq!((pushed[0].len(), pushed[0][0].0), (9, 0));
    let (pulled, served) = run_timed(&film, true, &[2], None);
    let got: Vec<_> = pulled[0].iter().map(|(pts, _, data)| (pts, data)).collect();
    let want: Vec<_> = pushed[0].iter().map(|(pts, _, data)| (pts, data)).collect();
    assert_eq!(got, want);
    assert!(served < film.len() as u64 / 7, "{served} of {} octets read", film.len());
}

/// Two caption tracks of `codec` beside pictures, a caption of `parts` each every 40 ms on both,
/// with their number of ms and track behind the first part's.
fn two_captioned(codec: &str, parts: &dyn Fn(u64, u64) -> Vec<Vec<u8>>) -> Vec<u8> {
    let text = |track| TrackConfig::audio(track, codec, Vec::new(), 0.0, 0, 0);
    let mut w = MatroskaWriter::new(vec![TrackConfig::vp8(1, 320, 240), text(2), text(3)]);
    w.enable_cues();
    w.set_duration_ns(24_000 * MS);
    let mut out = Vec::new();
    w.write_header(&mut out).unwrap();
    for t in (0..24_000u64).step_by(40) {
        w.write_frame(&mut out, 1, t * MS, &[7; 500], t % 1_000 == 0).unwrap();
        for track in [2, 3] {
            for part in parts(t, track) {
                w.write_frame(&mut out, track, t * MS, &part, true).unwrap();
            }
        }
    }
    w.finalize(&mut out);
    out
}

/// What the first caption track of `file`, read alone with the second, puts out where that one
/// leaves behind `count` captions, or joins there when it `joins`, and what the second does.
fn beside_a_change(file: &[u8], count: usize, joins: bool) -> [Timed; 2] {
    use profluens_core::clock::{Clock, MockClock};
    use profluens_core::time::Timestamp;
    let clock = MockClock::starting_at(Timestamp::from_secs(1));
    let shared = Arc::new(clock.clone());
    let debug = profluens_core::log::DebugSpec::default();
    let mut p = profluens_core::pipeline::Pipeline::with(debug, false, shared.clone());
    p.set_select_all(false);
    let served = Arc::default();
    let src = p.add(MemSrc { data: file.to_vec(), pull: true, pos: 0, served });
    let demux = p.add(MkvDemux::new(header(file)));
    p.link(src.src(SrcPad(0)), demux.sink(MkvDemux::IN)).expect("src ! demux");
    p.preroll().expect("preroll");
    let got = <[Got; 2]>::default();
    let link = |p: &mut profluens_core::pipeline::Pipeline, of: usize| {
        let pad = p.select(demux, of as u32 + 1).expect("select");
        let rec = p.add(Rec(Arc::clone(&got[of])));
        p.link(demux.src(pad), rec.sink(SinkPad(0))).expect("demux ! rec");
        rec
    };
    link(&mut p, 0);
    let second = (!joins).then(|| link(&mut p, 1));
    let mut run = p.step(shared).expect("step");
    let mut changed = false;
    loop {
        if !changed && got[0].lock().unwrap().len() >= count {
            match second {
                Some(rec) => p.remove(rec, profluens_core::topology::Leave::Cut).expect("remove"),
                None => _ = link(&mut p, 1),
            }
            p.commit().expect("commit");
            changed = true;
        }
        run.service();
        let ready: Vec<usize> = (0..run.groups()).filter(|group| run.ready(*group)).collect();
        ready.iter().for_each(|group| _ = run.pass(*group).expect("pass"));
        if ready.is_empty() {
            let Some(to) = run.next_deadline() else { break };
            clock.advance(Timestamp(to.0.saturating_sub(clock.now().0).max(1)));
        }
    }
    run.finish().expect("finish");
    assert!(changed, "the link changed");
    got.map(|got| got.lock().unwrap().clone())
}

/// A caption track read by its cues goes on where it was when another one leaves or joins, and
/// the one that joins gets those up there.
#[test]
fn a_caption_track_goes_on_when_another_leaves_or_joins() {
    for codec in ["S_HDMV/PGS", "S_DVBSUB", "S_TEXT/UTF8"] {
        let file = two_captioned(codec, &|t, track| vec![format!("{track} at {t}").into_bytes()]);
        let alone = run_timed(&file, true, &[2], None).0.remove(0);
        assert_eq!(alone.len(), 600);
        for (count, joins) in [(1, false), (20, false), (150, false), (20, true), (150, true)] {
            let how = format!("{codec}, joins {joins} behind {count}");
            let [first, second] = beside_a_change(&file, count, joins);
            assert_eq!(first, alone, "{how}");
            if joins {
                assert!(second.is_sorted_by_key(|text| text.0), "{how}");
                assert_eq!(second.last().map(|text| text.0), Some(23_960 * MS), "{how}");
            } else {
                assert!(second.len() < alone.len(), "it left ahead of the end, {how}");
            }
        }
    }
}

/// A display set that waits, whole or not, is not joined with its own blocks at a link change.
#[test]
fn a_set_of_several_blocks_goes_out_once_when_another_caption_track_leaves() {
    let segment = |kind: u8, len: u8| [&[kind, 0, len][..], &vec![kind; len as usize]].concat();
    let set = [segment(0x16, 19), segment(0x17, 10), segment(0x15, 90), segment(0x80, 0)];
    let file = two_captioned("S_HDMV/PGS", &|_, _| set.to_vec());
    let alone = run_timed(&file, true, &[2], None).0.remove(0);
    assert_eq!(alone.len(), 600);
    for count in [1, 5, 20, 50, 150] {
        for joins in [false, true] {
            let [first, _] = beside_a_change(&file, count, joins);
            assert_eq!(first, alone, "joins {joins} behind {count}");
        }
    }
}
