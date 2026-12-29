//! Edit lists (ISO/IEC 14496-12 8.6.6) on the presentation timeline, end to end.

#![cfg(feature = "mp4_demux")]
// Tests own their fixtures and their recordings.
#![allow(clippy::disallowed_methods)]

use std::sync::{Arc, Mutex};

use profluens_containers::mp4::{Mp4Demux, Mp4Reader};
use profluens_core::batch::Inputs;
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::format::{ConstraintDesc, FieldDesc, OfferDesc, ValueDesc};
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::pipeline::Pipeline;
use profluens_libav::LibavH264Dec as H264Dec;

const SCALE: i64 = 15_360;
const PICTURE: i64 = 1024;

fn fixture(name: &str) -> Vec<u8> {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mp4").join(name);
    std::fs::read(path).expect("the fixture")
}

fn boxes(data: &[u8]) -> Vec<([u8; 4], usize, usize)> {
    let (mut out, mut at) = (Vec::new(), 0usize);
    while at + 8 <= data.len() {
        let size = u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as usize;
        let kind: [u8; 4] = data[at + 4..at + 8].try_into().unwrap();
        let end = if size == 0 { data.len() } else { at + size };
        out.push((kind, at, end));
        at = end;
    }
    out
}

fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = ((8 + body.len()) as u32).to_be_bytes().to_vec();
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    out
}

fn elst(entries: &[(u32, i32)]) -> Vec<u8> {
    rated(&entries.iter().map(|&(segment, media)| (segment, media, 0x1_0000)).collect::<Vec<_>>())
}

fn rated(entries: &[(u32, i32, u32)]) -> Vec<u8> {
    let mut body = vec![0u8; 4];
    body.extend((entries.len() as u32).to_be_bytes());
    for &(segment, media, rate) in entries {
        body.extend(segment.to_be_bytes());
        body.extend(media.to_be_bytes());
        body.extend(rate.to_be_bytes());
    }
    boxed(b"edts", &boxed(b"elst", &body))
}

fn rebuild(kind: &[u8; 4], body: &[u8], edts: &[u8], shift: i64) -> Vec<u8> {
    match kind {
        b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" => {
            let mut out = Vec::new();
            for (child, start, end) in boxes(body) {
                let inner = &body[start + 8..end];
                match &child {
                    b"edts" if kind == b"trak" => {}
                    b"tkhd" => {
                        out.extend_from_slice(&body[start..end]);
                        out.extend_from_slice(edts);
                    }
                    _ => out.extend(rebuild(&child, inner, edts, shift)),
                }
            }
            boxed(kind, &out)
        }
        b"stco" => {
            let mut out = body[..8].to_vec();
            for row in body[8..].chunks(4) {
                let at = u32::from_be_bytes(row.try_into().unwrap()) as i64 + shift;
                out.extend((at as u32).to_be_bytes());
            }
            boxed(kind, &out)
        }
        _ => boxed(kind, body),
    }
}

fn with_edits(entries: &[(u32, i32)]) -> Vec<u8> {
    edited("tiny_h264.mp4", entries)
}

fn edited(name: &str, entries: &[(u32, i32)]) -> Vec<u8> {
    let file = fixture(name);
    let tops = boxes(&file);
    let &(_, start, end) = tops.iter().find(|b| &b.0 == b"moov").expect("a moov");
    let body = &file[start + 8..end];
    let edts = elst(entries);
    let grown = rebuild(b"moov", body, &edts, 0).len() as i64 - (end - start) as i64;
    let moov = rebuild(b"moov", body, &edts, grown);
    [&file[..start], &moov, &file[end..]].concat()
}

fn samples(file: &[u8]) -> Vec<(f64, bool)> {
    let reader = Mp4Reader::new(file).expect("the movie resolves");
    reader.samples().map(|s| (s.pts() as f64 / PICTURE as f64, s.hidden())).collect()
}

fn shown(from: f64, n: usize) -> Vec<(f64, bool)> {
    (0..n).map(|k| (from + k as f64, false)).collect()
}

fn stamp(n: i64) -> u64 {
    (n * PICTURE * 1_000_000_000 / SCALE) as u64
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

struct ByteSrc {
    data: Vec<u8>,
    pos: usize,
}

impl Element for ByteSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC_DESC
    }
    fn start(&mut self, _ctx: &mut Ctx) -> Result<(), Error> {
        self.pos = 0;
        Ok(())
    }
    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        if self.pos >= self.data.len() {
            return Ok(Flow::Eos);
        }
        let Some(mut buf) = ctx.try_alloc() else {
            return Ok(Flow::Ok);
        };
        let n = buf.memory.capacity().min(self.data.len() - self.pos);
        buf.memory.as_mut_full()[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        buf.memory.set_len(n);
        ctx.out(SrcPad(0)).push(buf);
        self.pos += n;
        Ok(Flow::Ok)
    }
}

static PIXFMTS: [ValueDesc; 1] = [ValueDesc::Id("i420")];
static RAW_FIELDS: [FieldDesc; 3] = [
    FieldDesc { field: "width", allowed: ConstraintDesc::Any, preferred: None },
    FieldDesc { field: "height", allowed: ConstraintDesc::Any, preferred: None },
    FieldDesc { field: "pixfmt", allowed: ConstraintDesc::Set(&PIXFMTS), preferred: None },
];
static RAW_OFFERS: [OfferDesc; 1] = [OfferDesc { family: "video/raw", fields: &RAW_FIELDS }];
static SINK_PADS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &RAW_OFFERS }];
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

struct Record(Arc<Mutex<Vec<u64>>>);

impl Element for Record {
    fn desc(&self) -> &'static ElementDesc {
        &RECORD_DESC
    }
    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(buf) = inputs.pop() {
            self.0.lock().unwrap().push(buf.pts.nanos().expect("a stamped picture"));
        }
        Ok(Flow::Ok)
    }
}

fn decoded(file: Vec<u8>) -> Vec<u64> {
    let mut p = Pipeline::new();
    let head = file.clone();
    let src = p.add(ByteSrc { data: file, pos: 0 });
    let demux = p.add(Mp4Demux::new(head));
    p.link(src.src(SrcPad(0)), demux.sink(Mp4Demux::IN)).expect("link");
    let added = p.preroll().expect("preroll").srcs;
    let dec = p.add(H264Dec::new());
    let shown = Arc::new(Mutex::new(Vec::new()));
    let sink = p.add(Record(Arc::clone(&shown)));
    p.link(added[0].element.src(added[0].pad), dec.sink(H264Dec::IN)).expect("link");
    p.link(dec.src(H264Dec::OUT), sink.sink(SinkPad(0))).expect("link");
    p.run().expect("run");

    shown.lock().unwrap().clone()
}

#[test]
fn a_cut_out_of_the_middle_shows_both_edits_back_to_back() {
    let file = with_edits(&[(200, 0), (400, 9 * PICTURE as i32)]);
    let want: Vec<(f64, bool)> = [shown(0.0, 3), vec![(3.0, true); 6], shown(3.0, 6)].concat();
    assert_eq!(samples(&file), want);
    assert_eq!(decoded(file), (0..9).map(stamp).collect::<Vec<_>>());
}

/// Four pictures last 266.67 ms, stated as 267 ms the first edit runs 6 ticks into the second.
#[test]
fn edits_a_rounded_movie_tick_apart_are_all_shown() {
    let file = with_edits(&[(267, 0), (733, 4 * PICTURE as i32)]);
    let reader = Mp4Reader::new(&file).expect("the movie resolves");
    assert_eq!(reader.tracks()[0].edit_refused, None);
    let times: Vec<(i64, bool)> = reader.samples().map(|s| (s.pts(), s.hidden())).collect();
    let late = |n: i64| if n < 4 { 0 } else { 6 };
    let want: Vec<(i64, bool)> = (0..15).map(|n| (n * PICTURE + late(n), false)).collect();
    assert_eq!(times, want);
    assert_eq!(decoded(file).len(), 15);
}

#[test]
fn a_leading_empty_edit_starts_the_track_later() {
    let file = with_edits(&[(500, -1), (1000, 0)]);
    assert_eq!(samples(&file), shown(7.5, 15));
    let late = (0..15)
        .map(|n| ((SCALE / 2 + n * PICTURE) * 1_000_000_000 / SCALE) as u64)
        .collect::<Vec<_>>();
    assert_eq!(decoded(file), late);
}

#[test]
fn a_leading_media_time_hides_what_comes_before_it() {
    let file = with_edits(&[(600, 6 * PICTURE as i32)]);
    assert_eq!(samples(&file), [vec![(0.0, true); 6], shown(0.0, 9)].concat());
    assert_eq!(decoded(file), (0..9).map(stamp).collect::<Vec<_>>());
}

#[test]
fn a_seek_into_a_later_edit_restarts_at_its_sync_sample() {
    let reader = Mp4Reader::new(&with_edits(&[(200, 0), (400, 9 * PICTURE as i32)])).unwrap();
    let tables = reader.tables();
    let first = reader.samples().next().expect("a sample").offset();
    let r = tables.restart(stamp(5), stamp(5), &|_| true);
    assert_eq!((r.to_byte, r.at_ns), (first, 0));
    let index = tables.seek_index(&|_| true);
    assert_eq!(index.entries.iter().map(|e| (e.time_ns, e.byte)).collect::<Vec<_>>(), [(0, first)]);
    assert_eq!(index.duration.nanos(), Some(600_000_000));
}

#[test]
fn with_b_frames_the_decoder_shows_what_the_edits_present() {
    let lead = 2 * PICTURE as i32;
    for entries in [
        vec![(200, lead), (400, lead + 9 * PICTURE as i32)],
        vec![(300, lead + 4 * PICTURE as i32)],
        vec![(250, -1), (500, lead)],
    ] {
        let file = edited("bframes_h264.mp4", &entries);
        let reader = Mp4Reader::new(&file).expect("the movie resolves");
        assert!(reader.samples().any(|s| s.hidden()) || entries[0].1 == -1, "{entries:?}");
        let mut want: Vec<u64> = reader
            .samples()
            .filter(|s| !s.hidden())
            .map(|s| reader.ticks_to_ns(0, s.pts()))
            .collect();
        want.sort_unstable();
        assert_eq!(decoded(file), want, "{entries:?}");
    }
}

#[test]
fn the_edits_set_the_duration_and_what_is_not_followed_is_said() {
    let reader = Mp4Reader::new(&with_edits(&[(200, 0), (400, 9 * PICTURE as i32)])).unwrap();
    assert_eq!(reader.tracks()[0].duration_ns, 600_000_000);
    assert_eq!(reader.tracks()[0].edit_refused, None);
    let back = Mp4Reader::new(&with_edits(&[(200, 9 * PICTURE as i32), (200, 0)])).unwrap();
    assert_eq!(
        back.tracks()[0].edit_refused,
        Some(profluens_containers::mp4::edit::EditRefusal::Backwards)
    );
    assert_eq!(back.samples().filter(|s| !s.hidden()).count(), 3, "the first edit plays");
    let past = Mp4Reader::new(&with_edits(&[(200, 100 * PICTURE as i32)])).unwrap();
    assert_eq!(
        past.tracks()[0].edit_refused,
        Some(profluens_containers::mp4::edit::EditRefusal::NothingPresented)
    );
    assert_eq!(past.samples().len(), 15, "nothing is dropped");
}

/// `file` with `change` made to the body of its first box `kind`.
fn patched(mut file: Vec<u8>, kind: &[u8; 4], change: impl Fn(&mut [u8])) -> Vec<u8> {
    let at = file.windows(4).position(|name| name == kind).expect("the box");
    let size = u32::from_be_bytes(file[at - 4..at].try_into().unwrap()) as usize;
    change(&mut file[at + 4..at - 4 + size]);
    file
}

/// B-frames shown from their first picture two pictures in, 15 in all, without an edit list and
/// with `moved` pictures added to the offset of each `ctts` row, version 1.
fn unedited(moved: impl Fn(usize) -> i32) -> Vec<u8> {
    patched(edited("bframes_h264.mp4", &[]), b"ctts", |body| {
        body[0] = 1;
        for (row, bytes) in body[8..].chunks_mut(8).enumerate() {
            let offset = i32::from_be_bytes(bytes[4..].try_into().unwrap());
            let offset = offset + moved(row) * PICTURE as i32;
            bytes[4..].copy_from_slice(&offset.to_be_bytes());
        }
    })
}

/// The length the video of `file` states and where its last shown picture ends.
fn lengths(file: &[u8]) -> (u64, u64) {
    let reader = Mp4Reader::new(file).expect("the movie resolves");
    let last = reader.samples().filter(|s| !s.hidden()).map(|s| s.pts()).max().unwrap();
    (reader.tracks()[0].duration_ns, reader.ticks_to_ns(0, last + PICTURE))
}

#[test]
fn a_video_without_an_edits_end_lasts_to_the_end_of_its_last_picture() {
    let lead = 2 * PICTURE as i32;
    for (name, file, end) in [
        ("no edit list", unedited(|_| 0), 17),
        ("the first picture alone at 0", unedited(|row| if row == 0 { -2 } else { 0 }), 17),
        ("the last picture held back", unedited(|row| if row == 10 { 2 } else { 0 }), 18),
        ("an edit open from 0", edited("bframes_h264.mp4", &[(0, 0)]), 17),
        ("an open edit shown late", edited("bframes_h264.mp4", &[(1000, -1), (0, lead)]), 30),
        (
            "an open edit behind another and a pause",
            edited("bframes_h264.mp4", &[(400, lead), (1000, -1), (0, lead + 6 * PICTURE as i32)]),
            30,
        ),
    ] {
        assert_eq!(lengths(&file), (stamp(end), stamp(end)), "{name}");
    }
}

#[test]
fn a_video_whose_pictures_end_before_its_stated_length_keeps_it() {
    let lead = 2 * PICTURE as i32;
    let edit = |entries: &[(u32, i32)]| edited("bframes_h264.mp4", entries);
    let at_rate_2 = |file| patched(file, b"elst", |body| body[17..19].copy_from_slice(&[2, 0]));
    let unstated = patched(unedited(|_| 0), b"mdhd", |body| body[16..20].fill(0));
    let more = patched(unedited(|_| 0), b"stts", |body| body[11] = 16);
    for (name, file, stated, end) in [
        ("offsets below 0", unedited(|_| -2), stamp(16), stamp(15)),
        ("an edit open from the first picture", edit(&[(0, lead)]), stamp(16), stamp(15)),
        ("one at another rate", at_rate_2(edit(&[(1000, lead)])), stamp(16), stamp(15)),
        ("an edit from the first picture", edit(&[(1000, lead)]), stamp(15), stamp(15)),
        ("an edit from 0", edit(&[(1000, 0)]), stamp(15), stamp(15)),
        ("an edit shown late", edit(&[(200, -1), (1000, lead)]), stamp(18), stamp(18)),
        ("no length stated", unstated, 0, stamp(17)),
        ("more times than samples", more, stamp(16), stamp(17)),
    ] {
        assert_eq!(lengths(&file), (stated, end), "{name}");
    }
}

#[test]
fn a_sound_keeps_the_length_it_states() {
    let file = edited("tiny_av.mp4", &[]);
    let sound = file.windows(4).rposition(|name| name == b"mdhd").unwrap();
    let file = [
        &file[..sound],
        &patched(file[sound - 4..].to_vec(), b"mdhd", |body| {
            body[16..20].copy_from_slice(&24_000u32.to_be_bytes());
        })[4..],
    ]
    .concat();
    let reader = Mp4Reader::new(&file).expect("the movie resolves");
    let lengths: Vec<_> = reader.tracks().iter().map(|track| track.duration_ns).collect();
    assert_eq!(lengths, [stamp(15), 500_000_000]);
}

/// The stamps in ms of the pictures and the sound shown when the tracks of `tiny_av.mp4` have
/// these edits, media times in ms, and what the two last and refuse.
fn beside(edits: [&[(u32, i32, u32)]; 2]) -> [(Vec<i64>, u64, bool); 2] {
    let file = fixture("tiny_av.mp4");
    let tops = boxes(&file);
    let &(_, start, end) = tops.iter().find(|top| &top.0 == b"moov").expect("a moov");
    let body = &file[start + 8..end];
    let moov = |shift: i64| {
        let mut lists = edits.iter().zip([(15_360, 0), (48_000, 1024)]);
        let children = boxes(body).into_iter().flat_map(|(kind, from, to)| {
            let mut edts = Vec::new();
            if &kind == b"trak" {
                let (list, (scale, priming)) = lists.next().expect("two tracks");
                let media = |ms: i32| if ms < 0 { ms } else { ms * scale / 1000 + priming };
                let list: Vec<_> = list.iter().map(|one| (one.0, media(one.1), one.2)).collect();
                edts = rated(&list);
            }
            rebuild(&kind, &body[from + 8..to], &edts, shift)
        });
        boxed(b"moov", &children.collect::<Vec<u8>>())
    };
    let moov = moov(moov(0).len() as i64 - (end - start) as i64);
    let reader = Mp4Reader::new(&[&file[..start], &moov, &file[end..]].concat()).expect("resolves");
    [0, 1].map(|track| {
        let own = &reader.tracks()[track];
        let shown = reader.samples().filter(|one| one.track() == track && !one.hidden());
        let stamps = shown.map(|one| one.pts() * 1000 / i64::from(own.timescale)).collect();
        (stamps, own.duration_ns / 1_000_000, own.edit_refused.is_some())
    })
}

const NORMAL: u32 = 0x1_0000;

/// The edits ahead of one that goes back play and nothing behind them does. A track that goes back
/// alone ends there and the other plays on, each where its own edits put it.
#[test]
fn tracks_that_go_back_in_the_media_stay_in_step() {
    let back = &[(200, 400, NORMAL), (400, 0, NORMAL)][..];
    let whole = &[(1000, 0, NORMAL)][..];
    for (video, sound) in [(back, back), (back, whole), (whole, back)] {
        let [pictures, frames] = beside([video, sound]);
        for ((stamps, lasts, refused), list, sample) in [(pictures, video, 67), (frames, sound, 22)]
        {
            assert_eq!(refused, list.len() == 2);
            let shown = i64::from(list[0].0);
            // the priming of the sound is ahead of 0
            assert!(
                stamps.iter().find(|at| **at >= 0).is_some_and(|at| *at < sample),
                "{stamps:?}"
            );
            let last = stamps.last().expect("samples");
            assert!((shown - sample..shown).contains(last), "{stamps:?}");
            assert_eq!(lasts, if refused { 600 } else { 1000 });
        }
    }
}

/// An edit at another rate that leads its track plays the media from its start on at the normal
/// one, behind the empty edit ahead of it as the sound is.
#[test]
fn a_first_edit_at_another_rate_starts_where_the_list_puts_it() {
    let sound = &[(300, -1, NORMAL), (700, 200, NORMAL)][..];
    for rate in [NORMAL / 2, NORMAL * 2] {
        let [(pictures, _, refused), (frames, ..)] =
            beside([&[(300, -1, NORMAL), (700, 200, rate), (100, 0, NORMAL)], sound]);
        assert!(refused);
        assert!((300..367).contains(&pictures[0]), "{pictures:?}");
        assert_eq!(pictures.len(), 12, "{pictures:?}");
        assert!((278..=300).contains(&frames[0]), "{frames:?}");
    }
}
