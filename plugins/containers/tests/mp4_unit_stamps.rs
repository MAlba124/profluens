//! What an MP4 unit carries besides its presentation time, its decode time and, for audio, the
//! duration its frame decodes to, pushed and pulled, plain and fragmented.

#![cfg(all(feature = "mp4_demux", feature = "mp4_mux"))]
// Tests own their fixtures and their recordings.
#![allow(clippy::disallowed_methods)]

use std::sync::{Arc, Mutex};

use profluens_containers::mp4::cmaf::{self, Rows, Scratch};
use profluens_containers::mp4::edit::EditRefusal;
use profluens_containers::mp4::reader::Limits;
use profluens_containers::mp4::writer::{self, Edit, Entry, Sample, Table, TrackMoov};
use profluens_containers::mp4::{Mp4Demux, Mp4Reader};
use profluens_core::batch::Inputs;
use profluens_core::buffer::BufferFlags;
use profluens_core::bus::BusMessage;
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::format::OfferDesc;
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::pipeline::Pipeline;
use profluens_core::pull::Ask;

#[path = "../examples/common/damage.rs"]
mod damage;

const MS: i64 = 1_000_000;
/// 1024 samples at 48 kHz, floored to the ns as every stamp is.
const AAC_FRAME_NS: u64 = 21_333_333;

fn fixture(name: &str) -> Vec<u8> {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mp4").join(name);
    std::fs::read(path).expect("the fixture")
}

static SRC_OFFERS: [OfferDesc; 1] = [OfferDesc::any("bytes")];
static SRC_PADS: [PadDesc; 1] = [PadDesc { name: "src", offers: &SRC_OFFERS }];
static SRC_DESC: ElementDesc = ElementDesc {
    name: "bytesrc",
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

struct ByteSrc(Vec<u8>, usize);

impl Element for ByteSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC_DESC
    }
    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        if self.1 >= self.0.len() {
            return Ok(Flow::Eos);
        }
        let Some(mut buf) = ctx.try_alloc() else {
            return Ok(Flow::Ok);
        };
        let n = buf.memory.capacity().min(self.0.len() - self.1).min(4096);
        buf.memory.as_mut_full()[..n].copy_from_slice(&self.0[self.1..self.1 + n]);
        buf.memory.set_len(n);
        ctx.out(SrcPad(0)).push(buf);
        self.1 += n;
        Ok(Flow::Ok)
    }
}

/// Serves the demuxer's asks, a pulled run, and pushes where it asks for none, as it does of a
/// fragmented file without captions.
struct RangeSrc(ByteSrc);

impl Element for RangeSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC_DESC
    }
    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        ctx.offer_ranges(SrcPad(0));
        Ok(())
    }
    fn process(&mut self, ctx: &mut Ctx, inputs: Inputs<'_>) -> Result<Flow, Error> {
        if !ctx.pulled(SrcPad(0)) {
            return self.0.process(ctx, inputs);
        }
        let file = &self.0.0;
        while let Some(Ask { offset, len, tag, mut buf }) = ctx.next_ask(SrcPad(0)) {
            let from = (offset as usize).min(file.len());
            let to = (from + len as usize).min(file.len());
            buf.memory.as_mut_full()[..to - from].copy_from_slice(&file[from..to]);
            buf.memory.set_len(to - from);
            ctx.serve(SrcPad(0), tag, buf);
        }
        Ok(if ctx.asks_over(SrcPad(0)) { Flow::Eos } else { Flow::Ok })
    }
}

static ANY: [OfferDesc; 1] = [OfferDesc::wildcard()];
static SINK_PADS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &ANY }];
static RECORD_DESC: ElementDesc = ElementDesc {
    name: "record",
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

/// A media buffer's pts, dts and duration, the header buffers left out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Unit {
    pts: Option<u64>,
    dts: Option<u64>,
    dur: Option<u64>,
}

/// What a pad put out, its media buffers, the bytes of its header buffers and those of the media.
#[derive(Default)]
struct Out {
    units: Vec<Unit>,
    heads: Vec<Vec<u8>>,
    media: Vec<u8>,
}

struct Record(Arc<Mutex<Out>>);

impl Element for Record {
    fn desc(&self) -> &'static ElementDesc {
        &RECORD_DESC
    }
    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let mut rec = self.0.lock().unwrap();
        while let Some(buf) = inputs.pop() {
            if buf.flags.0 & BufferFlags::HEADER.0 != 0 {
                rec.heads.push(buf.memory.data().to_vec());
                continue;
            }
            rec.media.extend_from_slice(buf.memory.data());
            rec.units.push(Unit {
                pts: buf.pts.nanos(),
                dts: buf.dts.nanos(),
                dur: buf.duration.nanos(),
            });
        }
        Ok(Flow::Ok)
    }
}

/// Every pad's units in track order, the file pushed or pulled.
fn every_pad(file: &[u8], pull: bool) -> Vec<Vec<Unit>> {
    every_out(file, pull).into_iter().map(|out| out.units).collect()
}

fn every_out(file: &[u8], pull: bool) -> Vec<Out> {
    played(file, None, pull).0
}

/// Every pad's output and what the demuxer warns of `file`, which is known to be `len` octets long.
fn played(file: &[u8], file_len: Option<u64>, pull: bool) -> (Vec<Out>, Vec<String>) {
    let mut p = Pipeline::new();
    let src = match pull {
        true => p.add(RangeSrc(ByteSrc(file.to_vec(), 0))),
        false => p.add(ByteSrc(file.to_vec(), 0)),
    };
    let limits = Limits { file_len, ..Limits::default() };
    let demux = p.add(Mp4Demux::new(file.to_vec()).limits(limits));
    p.link(src.src(SrcPad(0)), demux.sink(Mp4Demux::IN)).expect("link");
    let added = p.preroll().expect("preroll").srcs;
    let recs: Vec<_> = added
        .iter()
        .map(|pad| {
            let rec = Arc::new(Mutex::new(Out::default()));
            let sink = p.add(Record(Arc::clone(&rec)));
            p.link(pad.element.src(pad.pad), sink.sink(SinkPad(0))).expect("link");
            rec
        })
        .collect();
    p.run().expect("run");
    let mut warnings = Vec::new();
    while let Some(message) = p.bus().try_recv() {
        if let BusMessage::Warning { error, .. } = message {
            warnings.extend(Some(error.to_string()).filter(|said| said.contains("mp4demux")));
        }
    }
    let out = recs.iter().map(|rec| std::mem::take(&mut *rec.lock().unwrap())).collect();
    (out, warnings)
}

/// The remux and bench examples end in an error where a fragment is left out, the run ends well.
#[test]
fn the_examples_take_damage_for_a_failure() {
    let whole = audio_movie(Entry::Mp3, 4, 1152, 1152, 6);
    let moof = whole.windows(4).position(|w| w == b"moof").unwrap();
    let mut broken = whole.clone();
    broken[moof..moof + 4].copy_from_slice(&[0; 4]);
    let outcome = |file: &[u8]| {
        let mut p = Pipeline::new();
        let src = p.add(ByteSrc(file.to_vec(), 0));
        let demux = p.add(Mp4Demux::new(file.to_vec()));
        p.link(src.src(SrcPad(0)), demux.sink(Mp4Demux::IN)).expect("link");
        let pad = p.preroll().expect("preroll").srcs[0].pad;
        let sink = p.add(Record(Arc::default()));
        p.link(demux.src(pad), sink.sink(SinkPad(0))).expect("link");
        let ran = p.run();
        assert!(ran.is_ok(), "{ran:?}");
        damage::outcome(ran, p.bus())
    };
    assert!(outcome(&whole).is_ok());
    let said = outcome(&broken);
    assert!(matches!(said, Err(damage::RunError::Damaged { count: 1 })), "{said:?}");
}

/// A file that ends ahead of what its tables or its fragments state says so once and plays what
/// is there. One written on since it was opened says nothing of it, one of no known length only
/// where it ends ahead of samples its last fragment states.
#[test]
fn a_file_cut_short_says_so_once() {
    let plain = audio_movie(Entry::Mp3, 20, 1152, 1152, 0);
    let mixed = audio_movie(Entry::Mp3, 10, 1152, 1152, 10);
    let moof = mixed.windows(4).position(|w| w == b"moof").unwrap() - 4;
    let mdat = moof + mixed[moof..].windows(4).position(|w| w == b"mdat").unwrap() - 4;
    // a moof and an mdat that state more than the file has
    let (mut long_moof, mut long_mdat) = (mixed.clone(), mixed.clone());
    long_moof[moof + 1] = 1;
    long_mdat[mdat + 1] = 1;
    let cases: [(&str, &[u8], usize, bool); 9] = [
        ("in the last sample", &plain[..plain.len() - 3], 19, false),
        ("behind the tenth sample", &plain[..plain.len() - 80], 10, false),
        ("in a fragment's last sample", &mixed[..mixed.len() - 3], 19, true),
        ("in the head of a fragment's mdat box", &mixed[..mdat + 8], 10, true),
        ("in a moof", &mixed[..mdat - 5], 10, true),
        ("in the tables' last sample", &mixed[..moof - 3], 9, false),
        ("a moof that states more", &long_moof, 10, true),
        ("an mdat that states more", &long_mdat, 20, false),
        ("behind the head of a moof", &mixed[..moof + 8], 10, true),
    ];
    for pull in [false, true] {
        for (what, file, units, inside) in cases {
            let (out, said) = played(file, Some(file.len() as u64), pull);
            assert_eq!(out[0].units.len(), units, "{what}, pulled {pull}");
            let end = format!("it ends at octet {}", file.len());
            let once = said.len() == 1 && said[0].contains(&end);
            assert!(once, "{what}, pulled {pull}: {said:?}");
            let none = played(file, None, pull).1;
            let cut = none.iter().filter(|said| said.contains("cut short")).count();
            assert_eq!(cut, usize::from(inside), "{what}, {none:?}");
        }
        for whole in [&plain, &mixed] {
            let known = |len: usize| played(whole, Some(len as u64), pull).1;
            assert_eq!(known(whole.len()), [""; 0], "whole, pulled {pull}");
            assert_eq!(known(whole.len() - 3), [""; 0], "written on, pulled {pull}");
        }
        assert_eq!(played(&mixed[..moof], Some(moof as u64), pull).1, [""; 0], "between boxes");
    }
}

/// A last `mdat` of size 0 goes on to the end of the file (14496-12 4.2), which cuts nothing of it.
#[test]
fn a_box_to_the_end_of_the_file_is_not_cut_short() {
    let mut file = audio_movie(aac(), 0, 1024, 1024, 10);
    let mdat = file.windows(4).rposition(|kind| kind == b"mdat").unwrap();
    file[mdat - 4..mdat].fill(0);
    for pull in [false, true] {
        for len in [None, Some(file.len() as u64)] {
            let (out, said) = played(&file, len, pull);
            assert_eq!((out[0].units.len(), said), (10, Vec::new()), "pulled {pull}, {len:?}");
        }
    }
}

/// A picture whose size runs past the end of the file costs itself, not the pictures and the sound
/// it lies over, and is said once. A push waited for its octets and put out no more.
#[test]
fn a_size_past_the_end_of_the_file_does_not_end_the_other_track() {
    let whole = fixture("tiny_av.mp4");
    let mut file = whole.clone();
    let video_sizes = file.windows(4).position(|kind| kind == b"stsz").expect("an stsz");
    let sixth = video_sizes + 16 + 4 * 5;
    file[sixth..sixth + 4].copy_from_slice(&(1u32 << 20).to_be_bytes());
    // the same with fragments announced, in an mdat that states more than the file has too
    let mut hybrid = file.clone();
    let udta = file.windows(4).position(|kind| kind == b"udta").expect("an udta") - 4;
    let len = u32::from_be_bytes(file[udta..udta + 4].try_into().unwrap()) as usize;
    let trex =
        |track: u8| [&[0, 0, 0, 32][..], b"trex", &[0; 7], &[track, 0, 0, 0, 1], &[0; 12]].concat();
    let mvex = [&[0, 0, 0, 72][..], b"mvex", &trex(1), &trex(2)].concat();
    hybrid[udta..udta + 72].copy_from_slice(&mvex);
    hybrid[udta + 72..udta + 76].copy_from_slice(&(len as u32 - 72).to_be_bytes());
    hybrid[udta + 76..udta + 80].copy_from_slice(b"free");
    let mdat = file.windows(4).position(|kind| kind == b"mdat").expect("an mdat");
    hybrid[mdat - 3] = 0x20;
    for (file, pull) in [(&file, false), (&file, true), (&hybrid, false), (&hybrid, true)] {
        let (whole, cut) = (every_out(&whole, pull), every_out(file, pull));
        let others = [&whole[0].units[..5], &whole[0].units[6..]].concat();
        assert_eq!(cut[0].units, others, "pulled {pull}");
        assert_eq!(cut[1].units, whole[1].units, "pulled {pull}");
        assert!(cut[1].media == whole[1].media, "pulled {pull}");
        let known = played(file, Some(file.len() as u64), pull).0;
        assert_eq!(known[1].units, whole[1].units, "of a known length, pulled {pull}");
        assert_eq!(known[0].units.len(), whole[0].units.len() - 1, "pulled {pull}");
    }
}

/// The last picture has only sound behind it, which its size runs over. One of no known length
/// passes it, a push says so where sound came behind it.
#[test]
fn a_last_picture_past_the_end_of_the_file_is_said_pushed_too() {
    let whole = fixture("tiny_av.mp4");
    let mut file = whole.clone();
    let sizes = file.windows(4).position(|kind| kind == b"stsz").expect("an stsz") + 16;
    let last = sizes + 4 * (every_out(&whole, false)[0].units.len() - 1);
    file[last..last + 4].copy_from_slice(&(1u32 << 20).to_be_bytes());
    for (len, pull) in
        [None, Some(file.len() as u64)].into_iter().flat_map(|len| [(len, false), (len, true)])
    {
        let (cut, said) = played(&file, len, pull);
        let what = format!("of length {len:?}, pulled {pull}");
        assert_eq!(cut[1].units, every_out(&whole, pull)[1].units, "{what}");
        assert_eq!(cut[0].units.len(), every_out(&whole, pull)[0].units.len() - 1, "{what}");
        let cuts = said.iter().filter(|said| said.contains("cut short")).count();
        assert_eq!((cuts, said.len()), (usize::from(len.is_some() || !pull), cuts), "{what}");
    }
}

/// Stated decode times never go back.
fn rising(units: &[Unit]) -> bool {
    let stated: Vec<u64> = units.iter().filter_map(|u| u.dts).collect();
    stated.windows(2).all(|w| w[0] <= w[1])
}

fn ns(ticks: i64, timescale: u32) -> i128 {
    i128::from(ticks) * 1_000_000_000 / i128::from(timescale)
}

/// A CMAF video track of one segment, decode order I P B B presented 0 120 40 80 ms.
fn ipbb() -> Vec<u8> {
    let mut rows = Rows::default();
    for (i, &pts) in [0, 120 * MS, 40 * MS, 80 * MS].iter().enumerate() {
        rows.push(pts, 40 * MS, i == 0, |data| data.extend_from_slice(&[i as u8 + 1; 10]));
    }
    let vpcc = vec![0, 10, 0x80, 2, 2, 2, 0, 0];
    let (mut init, mut seg) = (Vec::new(), Vec::new());
    cmaf::init(&mut init, &cmaf::video_head(Entry::Vp9(vpcc), 64, 48));
    cmaf::segment(&mut seg, 1, 90_000, &rows, None, &mut Scratch::default()).expect("segment");
    [init, seg].concat()
}

// A fragmented movie is read as it is pushed, the element asks no ranges of it.
#[test]
fn a_b_picture_presented_before_it_decodes_carries_its_signed_offset() {
    let units = &every_pad(&ipbb(), false)[0];
    let ms = |stamp: Option<u64>| stamp.map(|ns| ns as i64 / MS);
    let pts: Vec<_> = units.iter().map(|u| ms(u.pts)).collect();
    let dts: Vec<_> = units.iter().map(|u| ms(u.dts)).collect();
    assert_eq!(pts, [Some(0), Some(120), Some(40), Some(80)]);
    assert_eq!(dts, [Some(0), Some(40), Some(80), Some(120)]);
    let offsets: Vec<i64> =
        units.iter().map(|u| u.pts.unwrap() as i64 - u.dts.unwrap() as i64).collect();
    assert_eq!(offsets, [0, 80 * MS, -40 * MS, -40 * MS]);
    assert!(rising(units));
}

/// bframes_h264.mp4 decodes two pictures ahead of its edit, `elst` media_time 2048 of 15360, so
/// its first two decode times fall below 0.
#[test]
fn a_decode_time_the_edit_puts_below_0_is_none_and_the_rest_are_stated() {
    let file = fixture("bframes_h264.mp4");
    let reader = Mp4Reader::new(&file).expect("resolves");
    let scale = reader.tracks()[0].timescale;
    let table: Vec<(i64, i64)> = reader.samples().map(|s| (s.pts(), s.dts())).collect();
    assert_eq!(table.iter().filter(|s| s.1 < 0).count(), 2, "{table:?}");
    for pull in [false, true] {
        let units = &every_pad(&file, pull)[0];
        assert_eq!(units.len(), table.len(), "pulled {pull}");
        for (unit, &(pts, dts)) in units.iter().zip(&table) {
            assert_eq!(unit.pts.map(i128::from), Some(ns(pts, scale)), "pulled {pull}");
            match dts < 0 {
                true => assert_eq!(unit.dts, None, "pulled {pull} {unit:?}"),
                false => {
                    let stated = unit.dts.map(i128::from);
                    assert_eq!(stated, Some(ns(dts, scale)), "pulled {pull} {unit:?}");
                    // each stamp floored to the ns, the offset is the table's within one
                    let offset = i128::from(unit.pts.unwrap()) - stated.unwrap();
                    let exact = i128::from(pts - dts) * 1_000_000_000;
                    assert!((offset * i128::from(scale) - exact).abs() < i128::from(scale));
                }
            }
        }
        assert!(rising(units), "pulled {pull}");
    }
}

/// An audio track whose frame `n` is stored at `n * frame` ticks, `last` ticks the last
/// frame's `stts` delta, with `fragment` more frames in a `moof` behind the tables, the last of
/// them `last` long in place of the tables' last.
fn audio_movie(entry: Entry, frames: u32, frame: u32, last: u32, fragment: u32) -> Vec<u8> {
    let edit = Edit { empty: 0, media_time: 2112, duration: 0 };
    edited_movie(entry, 48_000, edit, (frames, fragment), (frame, last))
}

fn edited_movie(
    entry: Entry,
    rate: u32,
    edit: Edit,
    (frames, fragment): (u32, u32),
    (frame, last): (u32, u32),
) -> Vec<u8> {
    let text = entry == Entry::Tx3g;
    let mut head = writer::audio_head(1, entry, rate, 2);
    if text {
        head.handler = writer::Handler::Text;
    }
    let tail = |n: u32, count: u32| if n + 1 == count { last } else { frame };
    let hint = |n: u32| if fragment == 0 { tail(n, frames) } else { frame };
    let build = |offset: u64| {
        let mut table = Table::new(1).expect("table");
        let mut dts = Vec::new();
        for n in 0..frames {
            let sample = Sample { size: 8, pts: i64::from(n * frame), hint: hint(n), sync: true };
            table.push(1, sample, (n == 0).then_some(offset)).expect("push");
            dts.push(i64::from(n * frame));
        }
        let media_duration: u64 = (0..frames).map(|n| u64::from(hint(n))).sum();
        let track = TrackMoov { head: &head, edit, table: Some(&table), dts: &dts, media_duration };
        let mut out = Vec::new();
        writer::ftyp(&mut out, fragment != 0);
        writer::moov(&mut out, &[track], fragment != 0);
        out
    };
    let head_len = build(0).len() as u64;
    let mut file = build(head_len + 8);
    if frames != 0 {
        file.extend_from_slice(&(8 + frames * 8).to_be_bytes());
        file.extend_from_slice(b"mdat");
    }
    for n in 0..frames {
        file.extend_from_slice(&[n as u8; 8]);
    }
    if fragment != 0 {
        let sizes = vec![8; fragment as usize];
        let durations: Vec<u32> = (0..fragment).map(|n| tail(n, fragment)).collect();
        let (cts, sync) = (vec![0; fragment as usize], vec![true; fragment as usize]);
        let base_dts = u64::from(frames * frame);
        let (sizes, durations) = (&sizes[..], &durations[..]);
        let run = writer::Run { track: 1, base_dts, sizes, durations, cts: &cts, sync: &sync };
        writer::moof(&mut file, 1, &[run]);
        for n in 0..fragment {
            file.extend_from_slice(&[n as u8; 8]);
        }
    }
    file
}

fn aac() -> Entry {
    Entry::Aac(vec![0x11, 0x90])
}

/// An [`audio_movie`] of MPEG audio at `rate`, its entry made `kind`.
fn as_entry(kind: &[u8; 4], rate: u32, split: (u32, u32), (frame, last): (u32, u32)) -> Vec<u8> {
    let edit = Edit { empty: 0, media_time: 0, duration: 0 };
    let mut file = edited_movie(Entry::Mp3, rate, edit, split, (frame, last));
    let entry = file.windows(4).position(|w| w == b"mp4a").unwrap();
    file[entry..entry + 4].copy_from_slice(kind);
    file
}

fn durations(units: &[Unit]) -> Vec<Option<u64>> {
    units.iter().map(|u| u.dur).collect()
}

#[test]
fn every_aac_frame_of_a_plain_file_lasts_its_whole_frame_the_last_included() {
    // the last delta as stated, then shortened to the real end as ffmpeg writes it
    for last in [1024, 448] {
        let file = audio_movie(aac(), 12, 1024, last, 0);
        for pull in [false, true] {
            let units = &every_pad(&file, pull)[0];
            assert_eq!(units.len(), 12, "last {last} pulled {pull}");
            assert_eq!(durations(units), [Some(AAC_FRAME_NS); 12], "last {last} pulled {pull}");
            assert!(units.iter().all(|u| u.dts == u.pts), "last {last} pulled {pull}");
        }
    }
}

/// tiny_av.mp4, AAC at 48 kHz, `stts` 47 frames of 1024 and a last of 896.
#[test]
fn ffmpegs_shortened_last_aac_frame_still_lasts_its_whole_frame() {
    let file = fixture("tiny_av.mp4");
    for pull in [false, true] {
        let audio = &every_pad(&file, pull)[1];
        assert_eq!(audio.len(), 48, "pulled {pull}");
        assert_eq!(audio[24].dur, Some(AAC_FRAME_NS), "a middle frame, pulled {pull}");
        assert_eq!(audio[47].dur, Some(AAC_FRAME_NS), "the last frame, pulled {pull}");
        assert!(durations(audio).iter().all(|d| *d == Some(AAC_FRAME_NS)), "pulled {pull}");
    }
}

/// frag_av.mp4, ffmpeg's fragments, the AAC rows of the first `trun` stated with a first of
/// 6400, the second's left to the `tfhd` default of 1024, the third's ending on 640.
#[test]
fn every_aac_frame_of_a_fragmented_file_lasts_its_whole_frame() {
    let pads = every_pad(&fixture("frag/frag_av.mp4"), false);
    let audio = &pads[1];
    assert_eq!(audio.len(), 142);
    assert_eq!(audio[42 + 20].dur, Some(AAC_FRAME_NS), "a defaulted frame");
    assert_eq!(audio[141].dur, Some(AAC_FRAME_NS), "the last frame");
    assert!(durations(audio).iter().all(|d| *d == Some(AAC_FRAME_NS)));
    assert!(rising(&pads[0]) && pads[0].iter().all(|u| u.dts.is_some()));
    assert!(pads[0].iter().all(|u| u.dur.is_none()), "video keeps no duration");
}

/// A CMAF AAC track in two segments, the frames timed by their rows.
#[test]
fn a_cmaf_aac_frame_lasts_its_frame_in_the_middle_and_at_the_end() {
    let frame = 1024 * 1_000_000_000 / 48_000;
    let mut file = Vec::new();
    cmaf::init(&mut file, &cmaf::audio_head(Entry::Aac(vec![0x11, 0x90]), 48_000, 2));
    let (mut seg, mut scratch) = (Vec::new(), Scratch::default());
    for (seq, first) in [(1u32, 0i64), (2, 10)] {
        let mut rows = Rows::default();
        for n in first..first + 10 {
            rows.push(n * frame, frame, true, |data| data.extend_from_slice(&[n as u8; 6]));
        }
        let end = (seq == 1).then_some(10 * frame);
        cmaf::segment(&mut seg, seq, 48_000, &rows, end, &mut scratch).expect("segment");
        file.extend_from_slice(&seg);
    }
    let audio = &every_pad(&file, false)[0];
    assert_eq!(durations(audio), [Some(AAC_FRAME_NS); 20]);
}

/// The samples of the first track, stored in the tables and in a fragment, as the element gives
/// them, when each is shown in ticks and whether it is hidden.
fn shown(file: &[u8]) -> Vec<(i64, bool)> {
    let mut reader = Mp4Reader::new(file).expect("resolves");
    reader.push_bytes(file);
    std::iter::from_fn(|| reader.next_sample()).map(|s| (s.pts, s.hidden)).collect()
}

/// AAC 500 ms late whose edit cuts priming off. The delay is a time from 0 the decoder cuts up
/// to, so behind an empty edit it cuts nothing. The frames that end by the edit are hidden, the
/// one it splits is shown whole.
#[test]
fn audio_priming_behind_an_empty_edit_is_hidden_up_to_the_frame_the_edit_splits() {
    let late = |media_time| Edit { empty: 500, media_time, duration: 0 };
    for split in [(4, 0), (3, 1), (0, 4)] {
        let of = |edit| shown(&edited_movie(aac(), 48_000, edit, split, (1024, 1024)));
        assert_eq!(
            of(late(1024)),
            [(22_976, true), (24_000, false), (25_024, false), (26_048, false)],
            "{split:?}"
        );
        assert_eq!(
            of(late(1536)),
            [(22_464, true), (23_488, false), (24_512, false), (25_536, false)],
            "{split:?}"
        );
        assert_eq!(
            of(late(500)),
            [(23_500, false), (24_524, false), (25_548, false), (26_572, false)],
            "{split:?}"
        );
        let prompt = Edit { empty: 0, media_time: 1024, duration: 0 };
        assert_eq!(
            of(prompt),
            [(-1024, false), (0, false), (1024, false), (2048, false)],
            "{split:?}, the decoder cuts it"
        );
    }
}

/// The last cue of a fragment lasts to the fragment's end of its track, behind the empty edit
/// as the cue is.
#[test]
fn the_last_cue_of_a_fragment_behind_an_empty_edit_lasts_what_its_row_states() {
    let late = Edit { empty: 500, media_time: 0, duration: 0 };
    let file = edited_movie(Entry::Tx3g, 1000, late, (0, 3), (200, 100));
    let mut reader = Mp4Reader::new(&file).expect("resolves");
    reader.push_bytes(&file);
    let cues: Vec<_> =
        std::iter::from_fn(|| reader.next_sample()).map(|s| (s.pts, s.span)).collect();
    assert_eq!(cues, [(500, Some(200)), (700, Some(200)), (900, Some(100))]);
}

/// Six frames in the tables of a fragmented `moov`, six more in a `moof`, the last 448 ticks.
#[test]
fn a_fragmented_moovs_aac_frames_and_its_fragments_last_their_whole_frame() {
    let file = audio_movie(aac(), 6, 1024, 448, 6);
    let audio = &every_pad(&file, false)[0];
    assert_eq!(durations(audio), [Some(AAC_FRAME_NS); 12]);
    assert!(audio.iter().all(|u| u.dts == u.pts));
}

/// The last frame's delta shortened to the real end as ffmpeg writes it. The entry names no
/// layer and no block count, the delta most frames take tells an MPEG-2 Layer II frame of 1152
/// samples from a Layer III one and an E-AC-3 frame of fewer than 6 blocks.
#[test]
fn a_shortened_last_frame_of_a_fixed_length_lasts_its_whole_frame() {
    for (name, kind, rate, frame, frame_ns) in [
        ("AC-3", b"ac-3", 48_000, 1536, 32_000_000),
        ("E-AC-3", b"ec-3", 48_000, 1536, 32_000_000),
        ("E-AC-3 of 1 block", b"ec-3", 48_000, 256, 5_333_333),
        ("E-AC-3 of 2 blocks", b"ec-3", 48_000, 512, 10_666_666),
        ("E-AC-3 of 3 blocks", b"ec-3", 48_000, 768, 16_000_000),
        ("MP3", b"mp4a", 48_000, 1152, 24_000_000),
        ("MP3 at 32 kHz", b"mp4a", 32_000, 1152, 36_000_000),
        ("MP3 at 24 kHz", b"mp4a", 24_000, 576, 24_000_000),
        ("Layer II at 24 kHz", b"mp4a", 24_000, 1152, 48_000_000),
        ("Layer I", b"mp4a", 48_000, 384, 8_000_000),
    ] {
        for (frames, fragment) in [(6, 0), (3, 3), (0, 6)] {
            let file = as_entry(kind, rate, (frames, fragment), (frame, 100));
            let units = &every_pad(&file, false)[0];
            assert_eq!(durations(units), [Some(frame_ns); 6], "{name} {frames}+{fragment}");
        }
    }
    // an init segment alone tells no length, each frame lasts what its row states
    let whole = as_entry(b"ec-3", 48_000, (0, 6), (256, 100));
    let init = whole.windows(4).position(|w| w == b"moof").unwrap() - 4;
    let mut reader = Mp4Reader::new(&whole[..init]).expect("resolves");
    reader.push_bytes(&whole);
    let spans: Vec<_> = std::iter::from_fn(|| reader.next_sample()).map(|s| s.span).collect();
    assert_eq!(spans, [Some(256), Some(256), Some(256), Some(256), Some(256), Some(100)]);
    // a lone shortened frame tells no length, the format's usual one is taken
    let lone = as_entry(b"ec-3", 48_000, (1, 0), (1536, 100));
    assert_eq!(durations(&every_pad(&lone, false)[0]), [Some(32_000_000)]);
    let lone = as_entry(b"mp4a", 32_000, (1, 0), (1152, 100));
    assert_eq!(durations(&every_pad(&lone, false)[0]), [Some(36_000_000)]);
    let lone = as_entry(b"mp4a", 24_000, (1, 0), (576, 100));
    assert_eq!(durations(&every_pad(&lone, false)[0]), [Some(24_000_000)]);
}

#[test]
fn a_sample_of_several_audio_frames_lasts_what_the_tables_give_it() {
    for (name, kind, rate, frames, sample_ns) in [
        ("two E-AC-3 frames", b"ec-3", 48_000, 3072, 64_000_000),
        ("two MP3 frames", b"mp4a", 48_000, 2304, 48_000_000),
        ("three MP3 frames at 24 kHz", b"mp4a", 24_000, 1728, 72_000_000),
    ] {
        for split in [(3, 0), (0, 3)] {
            let file = as_entry(kind, rate, split, (frames, frames));
            assert_eq!(durations(&every_pad(&file, false)[0]), [Some(sample_ns); 3], "{name}");
        }
    }
}

/// An E-AC-3 track at 48 kHz of `samples`, each 1536 ticks, in the tables or in a `moof`.
fn eac3_movie(samples: &[Vec<u8>], fragment: bool) -> Vec<u8> {
    let head = writer::audio_head(1, Entry::Mp3, 48_000, 6);
    let edit = Edit { empty: 0, media_time: 0, duration: 0 };
    let sizes: Vec<u32> = samples.iter().map(|data| data.len() as u32).collect();
    let count = samples.len();
    let build = |offset: u64| {
        let (mut table, mut dts) = (Table::new(1).expect("table"), Vec::new());
        for (n, &size) in sizes.iter().enumerate().filter(|_| !fragment) {
            let pts = n as i64 * 1536;
            let sample = Sample { size, pts, hint: 1536, sync: true };
            table.push(1, sample, (n == 0).then_some(offset)).expect("push");
            dts.push(pts);
        }
        let media_duration = dts.len() as u64 * 1536;
        let track = TrackMoov { head: &head, edit, table: Some(&table), dts: &dts, media_duration };
        let mut out = Vec::new();
        writer::ftyp(&mut out, fragment);
        writer::moov(&mut out, &[track], fragment);
        out
    };
    let mut file = build(build(0).len() as u64 + 8);
    let data = samples.concat();
    if fragment {
        let (durations, cts, sync) = (vec![1536; count], vec![0; count], vec![true; count]);
        let (durations, sizes) = (&durations[..], &sizes[..]);
        let run = writer::Run { track: 1, base_dts: 0, sizes, durations, cts: &cts, sync: &sync };
        writer::moof(&mut file, 1, &[run]);
    } else {
        file.extend_from_slice(&(8 + data.len() as u32).to_be_bytes());
        file.extend_from_slice(b"mdat");
    }
    file.extend_from_slice(&data);
    let entry = file.windows(4).position(|w| w == b"mp4a").unwrap();
    file[entry..entry + 4].copy_from_slice(b"ec-3");
    file
}

/// A sample holds six blocks of every substream (ETSI TS 102 366 F.2), several frames of each where
/// they have fewer, and a unit one.
#[test]
fn an_eac3_sample_goes_out_a_frame_of_its_first_substream_at_a_time() {
    use profluens_containers::bare::fixture::eac3_frame;
    // `code` blocks, 0 to 3 for 1, 2, 3 and 6
    let frame = |len: usize, stream: u8, code: u8| {
        let mut frame = eac3_frame(len, stream, 0);
        frame[4] = frame[4] & 0xCF | code << 4;
        frame
    };
    for small in [64, 4_000] {
        let half = [frame(small, 0, 2), frame(32, 1, 2)].concat();
        let samples = [
            half.repeat(2),
            [frame(small, 0, 3), frame(32, 1, 3)].concat(),
            frame(small, 0, 0).repeat(6),
            [half.clone(), vec![0; 40]].concat(),
            half.repeat(2),
        ];
        let at = |sample: u64, blocks: u64| (sample * 1536 + blocks * 256) * 1_000_000_000 / 48_000;
        let mut want = vec![(at(0, 0), at(0, 3)), (at(0, 3), at(0, 3)), (at(1, 0), at(0, 6))];
        want.extend((0..6).map(|n| (at(2, n), at(0, 1))));
        want.push((at(3, 0), at(0, 6)));
        want.extend([(at(4, 0), at(0, 3)), (at(4, 3), at(0, 3))]);
        for (fragment, pull) in [(false, false), (false, true), (true, false)] {
            let out = &every_out(&eac3_movie(&samples, fragment), pull)[0];
            let how = format!("{small} octets, fragment {fragment}, pulled {pull}");
            let got: Vec<_> = out.units.iter().map(|u| (u.pts.unwrap(), u.dur.unwrap())).collect();
            assert_eq!(got, want, "{how}");
            assert!(out.units.iter().all(|u| u.dts == u.pts), "{how}");
            assert!(out.media == samples.concat(), "{how}");
        }
    }
}

/// A damaged sample of far more frames than six blocks have goes out in a bounded count of units,
/// the last with all that is left.
#[test]
fn an_eac3_sample_of_too_many_frames_goes_out_in_a_bounded_count() {
    let mut frame = profluens_containers::bare::fixture::eac3_frame(64, 0, 0);
    frame[4] &= 0xCF;
    let samples = [frame.repeat(400), frame.repeat(6)];
    for (fragment, pull) in [(false, false), (false, true), (true, false)] {
        let out = &every_out(&eac3_movie(&samples, fragment), pull)[0];
        let how = format!("fragment {fragment}, pulled {pull}");
        assert_eq!(out.units.len(), 16 + 6, "{how}");
        let at = |blocks: u64| blocks * 256 * 1_000_000_000 / 48_000;
        assert_eq!(out.units[15].pts, Some(at(15)), "{how}");
        assert_eq!(out.units[16].pts, Some(at(6)), "the next sample keeps its time, {how}");
        assert!(out.media == samples.concat(), "nothing is lost, {how}");
    }
}

/// Opus frames vary, the timing tables give each its ticks, the last's as stated.
#[test]
fn an_opus_frame_lasts_what_the_tables_give_it_the_last_included() {
    let opus = || Entry::Opus(writer::dops(2, 312, 48_000));
    let (frame_ns, last_ns) = (Some(20_000_000), Some(10_000_000));
    for pull in [false, true] {
        let units = &every_pad(&audio_movie(opus(), 10, 960, 480, 0), pull)[0];
        let mut want = vec![frame_ns; 10];
        want[9] = last_ns;
        assert_eq!(durations(units), want, "pulled {pull}");
    }
    let units = &every_pad(&audio_movie(opus(), 4, 960, 480, 4), false)[0];
    assert_eq!(
        durations(units),
        [frame_ns, frame_ns, frame_ns, frame_ns, frame_ns, frame_ns, frame_ns, last_ns]
    );
}

/// A clock of 1 ms rounds the 2.5 ms of a frame to 2 or 3. The decoder cuts a packet to what is
/// stated, so half a millisecond of each was lost. A last one that is cut stays cut.
#[test]
fn an_opus_frame_a_coarse_clock_rounds_is_not_cut() {
    let edit = Edit { empty: 0, media_time: 0, duration: 0 };
    let opus = Entry::Opus(writer::dops(2, 0, 48_000));
    let mut file = edited_movie(opus, 1000, edit, (5, 0), (2, 1));
    let media = file.windows(4).position(|w| w == b"mdat").unwrap() + 4;
    // a CELT frame of 120 samples
    file[media..].fill(0x80);
    for pull in [false, true] {
        let units = &every_pad(&file, pull)[0];
        let whole = Some(2_500_000);
        assert_eq!(durations(units), [whole, whole, whole, whole, Some(1_000_000)], "{pull}");
    }
}

/// The decoder takes the channel mapping and the output gain from an OpusHead. Its pre-skip is
/// what the edit list cuts, none without one and no more than a seek decodes ahead.
#[test]
fn an_opus_pad_leads_with_its_head() {
    // 5.1 at a gain of -6 dB, 4 streams with 2 coupled (RFC 7845 5.1.1.2)
    let mut dops = vec![0, 6, 1, 56, 0, 0, 0xBB, 0x80, 0xFA, 0x00, 1, 4, 2];
    dops.extend_from_slice(&[0, 4, 1, 2, 3, 5]);
    let want = |pre_skip: u16| {
        let mut head = b"OpusHead\x01\x06".to_vec();
        head.extend_from_slice(&pre_skip.to_le_bytes());
        head.extend_from_slice(&[0x80, 0xBB, 0, 0, 0x00, 0xFA, 1, 4, 2, 0, 4, 1, 2, 3, 5]);
        head
    };
    for (media_time, pre_skip) in [(312, 312), (0, 0), (100, 100), (9000, 3840)] {
        let edit = Edit { empty: 0, media_time, duration: 0 };
        let file = edited_movie(Entry::Opus(dops.clone()), 48_000, edit, (20, 0), (960, 960));
        for pull in [false, true] {
            let out = &every_out(&file, pull)[0];
            assert_eq!(out.heads, [want(pre_skip)], "an edit at {media_time}, pulled {pull}");
        }
    }
}

/// No decoder comes behind PCM, so what the edit cuts of the sample it splits is cut here and the
/// sound starts at its first frame (14496-12 8.6.6), behind an empty edit as well. Behind an edit
/// that presents nothing all of it plays.
#[test]
fn pcm_starts_at_the_frame_its_edit_starts_at() {
    // 8 octets a sample are two frames of 16 bit stereo
    for (frames, fragment) in [(10, 0), (4, 6), (0, 10)] {
        for (empty, media_time, from) in
            [(0, 0, 0), (0, 2, 2), (0, 3, 3), (0, 5, 5), (0, 100, 0), (500, 0, 0), (500, 2, 2)]
                .into_iter()
                .chain([(500, 3, 3), (500, 5, 5), (500, 100, 0)])
        {
            if media_time == 100 && fragment != 0 {
                continue;
            }
            let edit = Edit { empty, media_time, duration: 0 };
            let mut file = edited_movie(Entry::Mp3, 48_000, edit, (frames, fragment), (2, 2));
            let entry = file.windows(4).position(|w| w == b"mp4a" || w == b".mp3").unwrap();
            file[entry..entry + 4].copy_from_slice(b"sowt");
            let mut want = Vec::new();
            let mut at = 0;
            while let Some(found) = file[at..].windows(4).position(|w| w == b"mdat") {
                let start = at + found + 4;
                let count = if want.is_empty() && frames != 0 { frames } else { fragment };
                at = start + count as usize * 8;
                file[start..at].iter_mut().zip(want.len() as u8..).for_each(|(to, n)| *to = n);
                want.extend_from_slice(&file[start..at]);
            }
            assert_eq!(want.len(), 80);
            for pull in [false, true] {
                let what = format!(
                    "{frames} and {fragment}, {empty} ms and edit at {media_time}, pulled {pull}"
                );
                let out = &every_out(&file, pull)[0];
                assert_eq!(out.media, want[from * 4..], "{what}");
                if media_time == 100 {
                    continue;
                }
                let start = empty * 48;
                // the first unit is what the edit leaves of its sample, the second a whole one
                let left = 2 - from as u64 % 2;
                let at = |ticks: u64| Some((u128::from(ticks) * 1_000_000_000 / 48_000) as u64);
                let first = Unit { pts: at(start), dts: at(start), dur: at(left) };
                let second = Unit { pts: at(start + left), dts: at(start + left), dur: at(2) };
                assert_eq!(out.units[..2], [first, second], "{what}");
            }
        }
    }
}

/// `file` of one track with the edits `list`, their lengths and media times in ms and ticks.
fn listed(file: &[u8], list: &[(u32, u32)]) -> Vec<u8> {
    let find = |kind: &[u8; 4]| file.windows(4).position(|name| name == kind).unwrap() - 4;
    let word = |at: usize| u32::from_be_bytes(file[at..at + 4].try_into().unwrap());
    let rows = list.iter().flat_map(|&(lasts, media)| [lasts, media, 0x1_0000]);
    let rows: Vec<u8> =
        [0, list.len() as u32].into_iter().chain(rows).flat_map(u32::to_be_bytes).collect();
    let size = rows.len() as u32 + 16;
    let edts =
        [&size.to_be_bytes()[..], b"edts", &(size - 8).to_be_bytes(), b"elst", &rows].concat();
    let (moov, trak, tkhd) = (find(b"moov"), find(b"trak"), find(b"tkhd"));
    let mut moved = file[moov..moov + word(moov) as usize].to_vec();
    for at in [0, trak - moov] {
        let grown = u32::from_be_bytes(moved[at..at + 4].try_into().unwrap()) + size;
        moved[at..at + 4].copy_from_slice(&grown.to_be_bytes());
    }
    let lasts: u32 = list.iter().map(|edit| edit.0).sum();
    let behind = tkhd - moov + word(tkhd) as usize;
    moved[tkhd - moov + 28..tkhd - moov + 32].copy_from_slice(&lasts.to_be_bytes());
    moved.splice(behind..behind, edts);
    // the tables stay ahead of the fragments
    let mut out = [&file[..moov], &file[moov + word(moov) as usize..]].concat();
    let fragment = out.windows(4).position(|name| name == b"moof").map_or(out.len(), |at| at - 4);
    let gap = word(moov) as usize;
    out.splice(fragment..fragment, moved);
    let hole = [&(gap as u32).to_be_bytes()[..], b"free", &vec![0; gap - 8]].concat();
    out.splice(moov..moov, hole);
    out
}

/// The sound each edit behind a step back splits is heard from where the edit starts, a packet
/// from ahead of it for the decoder to cut and PCM from its frame, up to that of the next edit.
#[test]
fn sound_an_edit_behind_a_step_back_splits_is_kept() {
    let plain = Edit { empty: 0, media_time: 0, duration: 0 };
    // packets of 24 ms, the second edit starts 12 ms into one, the last in one shown already
    let file = edited_movie(Entry::Mp3, 48_000, plain, (10, 0), (1152, 1152));
    let file = listed(&file, &[(48, 5 * 1152), (48, 1728), (24, 1200), (24, 7 * 1152 - 48)]);
    let mut reader = Mp4Reader::new(&file).expect("resolves");
    reader.pace(true);
    let stamps: Vec<i64> =
        std::iter::from_fn(|| reader.next_wanted()).map(|(_, one)| one.pts()).collect();
    let first = [0, 1152];
    let second = [2304 - 576, 2304 + 576, 2304 + 1728];
    let third = [4608 - 48, 4608 + 1104];
    let fourth = [5760 - 1104, 5760 + 48];
    assert_eq!(stamps[stamps.len() - 9..], [&first[..], &second, &third, &fourth].concat());

    // two frames of 16 bit stereo a sample, a frame a ms
    let mut file = edited_movie(Entry::Mp3, 1000, plain, (10, 0), (2, 2));
    let entry = file.windows(4).position(|name| name == b"mp4a" || name == b".mp3").unwrap();
    file[entry..entry + 4].copy_from_slice(b"sowt");
    let data = file.windows(4).position(|name| name == b"mdat").unwrap() + 4;
    (0..80).for_each(|at| file[data + at] = at as u8);
    let out = &every_out(&listed(&file, &[(6, 8), (6, 3), (4, 7)]), true)[0];
    let frames = [8..14u8, 3..9, 7..12].into_iter().flatten();
    assert_eq!(out.media, frames.flat_map(|frame| frame * 4..frame * 4 + 4).collect::<Vec<_>>());
    let starts: Vec<u64> = out.units.iter().map(|unit| unit.pts.unwrap() / MS as u64).collect();
    assert_eq!(starts, [0, 2, 4, 6, 7, 9, 11, 12, 13, 15]);
}

/// A fragmented movie plays its samples in turn, so no edit says where its sound ends once one
/// goes back.
#[test]
fn a_fragmented_movie_whose_edits_go_back_states_no_end_of_its_sound() {
    let plain = Edit { empty: 0, media_time: 0, duration: 0 };
    let file = edited_movie(Entry::Mp3, 48_000, plain, (0, 10), (1152, 1152));
    let track = |list: &[(u32, u32)]| {
        let reader = Mp4Reader::new(&listed(&file, list)).expect("resolves");
        (reader.tracks()[0].edit_refused, reader.tracks()[0].audio_end_ns)
    };
    assert_eq!(track(&[(48, 0), (48, 2304)]), (None, 96_000_000));
    assert_eq!(track(&[(48, 2304), (48, 0)]), (Some(EditRefusal::Backwards), 0));
}

/// PCM of two entries, the edit splits a sample of the second. The frame it is cut to is that of
/// its own entry, two octets where the first has four.
#[test]
fn pcm_is_cut_to_a_frame_of_the_entry_its_sample_names() {
    let boxed = |kind: &[u8; 4], body: &[u8]| {
        [&(8 + body.len() as u32).to_be_bytes()[..], kind, body].concat()
    };
    let be32 = |values: &[u32]| values.iter().flat_map(|v| v.to_be_bytes()).collect::<Vec<u8>>();
    let full = |kind: &[u8; 4], values: &[u32]| boxed(kind, &be32(&[&[0], values].concat()));
    let sowt = |channels: u8| {
        let mut body = vec![0u8; 28];
        (body[7], body[17], body[19]) = (1, channels, 16);
        body[24..26].copy_from_slice(&8_000u16.to_be_bytes());
        boxed(b"sowt", &body)
    };
    // two samples of two frames each in stereo, then eight of four in mono
    let head = |at: u32, edits: &[u32]| {
        let stsd = [be32(&[0, 2]), sowt(2), sowt(1)].concat();
        let stbl = [
            boxed(b"stsd", &stsd),
            full(b"stts", &[2, 2, 2, 8, 4]),
            full(b"stsz", &[8, 10]),
            full(b"stsc", &[2, 1, 2, 1, 2, 8, 2]),
            full(b"stco", &[2, at, at + 16]),
        ];
        let hdlr = [&[0u8; 8][..], b"soun", &[0; 13]].concat();
        let minf = boxed(b"minf", &boxed(b"stbl", &stbl.concat()));
        let mdhd = full(b"mdhd", &[0, 0, 8_000, 36, 0]);
        let mdia = boxed(b"mdia", &[mdhd, boxed(b"hdlr", &hdlr), minf].concat());
        let tkhd = full(b"tkhd", &[&[0, 0, 1][..], &[0; 17]].concat());
        let edts = boxed(b"edts", &full(b"elst", edits));
        let mvhd = full(b"mvhd", &[&[0, 0, 1_000][..], &[0; 21]].concat());
        let moov = [mvhd, boxed(b"trak", &[tkhd, edts, mdia].concat())].concat();
        [boxed(b"ftyp", b"isom\0\0\0\0isom"), boxed(b"moov", &moov)].concat()
    };
    let media: Vec<u8> = (0..80).collect();
    let made = |edits: &[u32]| {
        [head(head(0, edits).len() as u32 + 8, edits), boxed(b"mdat", &media)].concat()
    };
    // from one frame into the fourth sample on
    let file = made(&[1, 0, 9, 1 << 16]);
    for pull in [false, true] {
        let out = &every_out(&file, pull)[0];
        assert_eq!(out.media, media[24 + 2..], "pulled {pull}");
        assert_eq!((out.units[0].pts, out.units[0].dur), (Some(0), Some(375_000)));
    }
    // two samples in mono, then back to one frame into the first in stereo
    let out = &every_out(&made(&[2, 1, 20, 1 << 16, 1, 1, 1 << 16]), true)[0];
    assert_eq!(out.media, [&media[48..64], &media[4..32]].concat());
}

#[test]
fn an_empty_row_does_not_extend_the_preceding_opus_frame() {
    let opus = Entry::Opus(writer::dops(2, 312, 48_000));
    let mut file = audio_movie(opus, 4, 960, 480, 4);
    let trun = file.windows(4).position(|w| w == b"trun").unwrap();
    // The second row has duration but no payload.
    file[trun + 32..trun + 36].fill(0);
    let pads = every_pad(&file, false);
    assert_eq!(pads[0].len(), 7);
    assert_eq!(pads[0][4].dur, Some(20_000_000));
}

/// tiny_av.mp4's AAC, 48000 real samples behind 1024 of priming, its edit 1 s. On the stamps less
/// the delay the real audio ends 1 s in, 128 samples before its last frame does.
#[test]
fn the_audio_end_falls_inside_the_last_frame_on_the_stamps_less_the_delay() {
    let file = fixture("tiny_av.mp4");
    let reader = Mp4Reader::new(&file).expect("resolves");
    let track = &reader.tracks()[1];
    let delay_ns = (track.delay_ticks() * 1_000_000_000 / i64::from(track.timescale)) as u64;
    assert_eq!((delay_ns, track.audio_end_ns), (21_333_333, 1_000_000_000));
    let last = every_pad(&file, false)[1][47];
    let frame_end = last.pts.unwrap() - delay_ns + last.dur.unwrap();
    assert_eq!(frame_end - track.audio_end_ns, 128 * 1_000_000_000 / 48_000);
    assert_eq!(reader.tracks()[0].audio_end_ns, 0, "video states none");
}
