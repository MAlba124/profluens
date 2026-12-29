//! Edit lists (ISO/IEC 14496-12 8.6.6) on the presentation timeline, end to end.

#![cfg(feature = "mp4_demux")]
// Tests own their fixtures and their recordings.
#![allow(clippy::disallowed_methods)]

use std::sync::{Arc, Mutex};

use profluens_containers::mp4::edit::EditRefusal;
use profluens_containers::mp4::reader::{Limits, Tables, Track};
use profluens_containers::mp4::{Mp4Demux, Mp4Reader};
use profluens_core::batch::Inputs;
use profluens_core::bus::BusMessage;
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::feedback::Feedback;
use profluens_core::format::{ConstraintDesc, FieldDesc, OfferDesc, ValueDesc};
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::pipeline::Pipeline;
use profluens_core::pull::Ask;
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
                        let from = out.len();
                        out.extend_from_slice(&body[start..end]);
                        // the track lasts as long as its edits (8.3.2)
                        let rows = edts.get(24..).unwrap_or_default().chunks(12);
                        let lasts =
                            rows.map(|row| u32::from_be_bytes(row[..4].try_into().unwrap()));
                        out[from + 28..from + 32]
                            .copy_from_slice(&lasts.sum::<u32>().to_be_bytes());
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
    pull: bool,
    /// The bit rates told of the file.
    told: Arc<Mutex<Vec<u64>>>,
}

impl Element for ByteSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC_DESC
    }
    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        self.pos = 0;
        if self.pull {
            ctx.offer_ranges(SrcPad(0));
        }
        Ok(())
    }
    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        if ctx.pulled(SrcPad(0)) {
            while let Some(Ask { offset, len, tag, mut buf }) = ctx.next_ask(SrcPad(0)) {
                let from = (offset as usize).min(self.data.len());
                let part = &self.data[from..(from + len as usize).min(self.data.len())];
                buf.memory.as_mut_full()[..part.len()].copy_from_slice(part);
                buf.memory.set_len(part.len());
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
        ctx.out(SrcPad(0)).push(buf);
        self.pos += n;
        Ok(Flow::Ok)
    }
    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if let Event::Feedback { feedback: Feedback::Bitrate(rate), .. } = event {
            self.told.lock().unwrap().push(rate.bits_per_second);
        }
        Ok(())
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
    played(file, false).0
}

/// The stamps of the pictures shown and how often it was said that an edit is not followed.
fn played(file: Vec<u8>, pull: bool) -> (Vec<u64>, usize) {
    let (shown, said, _) = told(file, pull);
    (shown, said.iter().filter(|said| said.contains("goes back")).count())
}

/// The stamps of the pictures shown, what the demuxer warns of and the bit rates it tells.
fn told(file: Vec<u8>, pull: bool) -> (Vec<u64>, Vec<String>, Vec<u64>) {
    let mut p = Pipeline::new();
    let head = file.clone();
    let rates = Arc::new(Mutex::new(Vec::new()));
    let src = p.add(ByteSrc { data: file, pos: 0, pull, told: Arc::clone(&rates) });
    let demux = p.add(Mp4Demux::new(head));
    p.link(src.src(SrcPad(0)), demux.sink(Mp4Demux::IN)).expect("link");
    let added = p.preroll().expect("preroll").srcs;
    let dec = p.add(H264Dec::new());
    let shown = Arc::new(Mutex::new(Vec::new()));
    let sink = p.add(Record(Arc::clone(&shown)));
    p.link(added[0].element.src(added[0].pad), dec.sink(H264Dec::IN)).expect("link");
    p.link(dec.src(H264Dec::OUT), sink.sink(SinkPad(0))).expect("link");
    p.run().expect("run");

    let mut said = Vec::new();
    while let Some(message) = p.bus().try_recv() {
        if let BusMessage::Warning { error, .. } = message {
            said.push(error.to_string());
        }
    }
    let (shown, rates) = (shown.lock().unwrap().clone(), rates.lock().unwrap().clone());
    (shown, said, rates)
}

/// `with_edits` as a source that reads ranges in any order asks for it, the pictures by their
/// places in the file and when they show.
fn asked(file: &[u8]) -> Vec<(usize, f64, bool)> {
    let mut reader = Mp4Reader::new(file).expect("the movie resolves");
    let places = places_of(file);
    reader.pace(true);
    let next = std::iter::from_fn(|| reader.next_wanted());
    next.map(|(_, one)| {
        let place = places.binary_search(&one.offset()).expect("a picture");
        (place, one.pts() as f64 / PICTURE as f64, one.hidden())
    })
    .collect()
}

/// Where the pictures of `file` lie, whatever its edits show.
fn places_of(file: &[u8]) -> Vec<u64> {
    let at = file.windows(4).position(|name| name == b"edts").expect("an edit list");
    let file = [&file[..at], b"free", &file[at + 4..]].concat();
    Mp4Reader::new(&file).expect("resolves").samples().map(|one| one.offset()).collect()
}

/// Three edits, the second from within the group and back, the third all of it again.
#[test]
fn a_source_that_goes_back_plays_each_edit_in_turn() {
    let file = with_edits(&[(200, 9 * PICTURE as i32), (200, 4 * PICTURE as i32), (1000, 0)]);
    let run = |edit: (usize, usize), from: f64| {
        let ahead = (0..edit.0).map(move |place| (place, from, true));
        ahead.chain((edit.0..edit.1).map(move |at| (at, from + (at - edit.0) as f64, false)))
    };
    let want: Vec<_> = run((9, 12), 0.0).chain(run((4, 7), 3.0)).chain(run((0, 15), 6.0)).collect();
    assert_eq!(asked(&file), want);
    let reader = Mp4Reader::new(&file).unwrap();
    assert_eq!(reader.tracks()[0].duration_ns, 1_400_000_000);
    let times: Vec<u64> = (0..21).map(stamp).collect();
    assert_eq!(played(file.clone(), true), (times.clone(), 0));
    assert_eq!(played(file, false), (times[..3].to_vec(), 1), "pushed it cannot go back");
}

/// `file` whose first track states a length of `ticks` of the movie.
fn lasting(file: Vec<u8>, ticks: u32) -> Vec<u8> {
    patched(file, b"tkhd", |body| body[20..24].copy_from_slice(&ticks.to_be_bytes()))
}

/// Edits that go back end with the track as its `tkhd` has it, a tick more is rounding. Files
/// state the whole media once per edit in a track of one length. One that states none bounds
/// nothing.
#[test]
fn edits_that_go_back_end_with_the_length_the_track_states() {
    let twice = with_edits(&[(1000, 0), (1000, 0)]);
    let long = 2_000_000_000;
    for (ticks, pictures, lasts) in [
        (1000, 15, 1_000_000_000),
        (1500, 23, 1_500_000_000),
        (1998, 30, 1_998_000_000),
        (1999, 30, long),
        (2000, 30, long),
        (2001, 30, long),
        (0, 30, long),
        (u32::MAX, 30, long),
    ] {
        let file = lasting(twice.clone(), ticks);
        assert_eq!(asked(&file).len(), pictures, "{ticks}");
        assert_eq!(Mp4Reader::new(&file).unwrap().tracks()[0].duration_ns, lasts, "{ticks}");
        let (shown, said, _) = told(file, true);
        assert_eq!(shown.len(), pictures, "{ticks}");
        let past = said.iter().filter(|said| said.contains("past the length")).count();
        assert_eq!((past, said.len()), (usize::from(lasts != long), usize::from(lasts != long)));
    }
    // open to the end of the media, which the track may have room for
    let open = with_edits(&[(1000, 0), (0, 0)]);
    for (ticks, pictures, past) in
        [(1500, 23, 1), (1998, 30, 1), (1999, 30, 0), (2000, 30, 0), (3000, 30, 0)]
    {
        let (shown, said, _) = told(lasting(open.clone(), ticks), true);
        assert_eq!((shown.len(), said.len()), (pictures, past), "open, {ticks}");
    }
    // composition offsets show the last picture past the length of the media, a length rounded
    // down to that of the media cuts none of it
    let late = edited("bframes_h264.mp4", &[(1000, 2 * PICTURE as i32), (0, 2 * PICTURE as i32)]);
    let (shown, said, _) = told(lasting(late, 1933), true);
    assert_eq!((shown.len(), said.len()), (30, 0));
    // what goes forward is shown, whatever the track says
    let forward = with_edits(&[(200, 0), (400, 9 * PICTURE as i32)]);
    assert_eq!(asked(&lasting(forward.clone(), 100)), asked(&forward));
}

/// Told of without its tables folded a track says the same of its edits as the one played.
#[test]
fn a_track_that_is_only_described_has_the_same_edits() {
    let goes_back = [(200, 9 * PICTURE as i32), (1000, 0)];
    for entries in [&goes_back[..], &[(1000, 0), (1000, 0)], &[(1000, 0)], &[(1000, 0), (0, 0)]] {
        for name in ["tiny_h264.mp4", "tiny_av.mp4"] {
            let mut file = edited(name, entries);
            // each track as long as an open edit makes it, `edited` counts that as nothing
            let lasts = entries.iter().map(|edit| if edit.0 == 0 { 1000 } else { edit.0 });
            let lasts = lasts.sum::<u32>().to_be_bytes();
            let tkhds = file.windows(4).enumerate().filter(|(_, name)| name == b"tkhd");
            for at in tkhds.map(|(at, _)| at + 24).collect::<Vec<_>>() {
                file[at..at + 4].copy_from_slice(&lasts);
            }
            let said = |track: &Track| {
                let ends = (track.audio_end_ns, track.duration_ns, track.ends_early);
                (track.edit_refused, ends, track.delay_ticks())
            };
            let described = Tables::tracks_of(&file).unwrap();
            let played = Mp4Reader::new(&file).unwrap();
            let played: Vec<_> = played.tracks().iter().map(said).collect();
            assert_eq!(
                described.iter().map(said).collect::<Vec<_>>(),
                played,
                "{name} {entries:?}"
            );
            assert!(played.iter().all(|track| track.0.is_none()));
        }
    }
}

/// Where the file does not bound all the edits show again the tracks end at one time. The sound
/// is of more samples and of fewer octets than the pictures.
#[test]
fn tracks_the_file_bounds_end_at_one_time() {
    let whole = vec![(1000, 0, NORMAL); 12];
    let halves: Vec<_> = (0..24).map(|at| (500, 300 * (at % 2), NORMAL)).collect();
    let parts: Vec<_> = (0..18).map(|_| (700, 100, NORMAL)).collect();
    let lists = [&whole, &halves, &parts];
    for (video, sound) in lists.into_iter().flat_map(|one| lists.map(|other| (one, other))) {
        let file = beside_file([video, sound]);
        let limits = Limits { file_len: Some(file.len() as u64), ..Limits::default() };
        let mut reader = Mp4Reader::bounded(&file, &[], limits).unwrap();
        reader.pace(true);
        let wanted: Vec<_> = std::iter::from_fn(|| reader.next_wanted()).map(|one| one.1).collect();
        let (mut ends, mut octets) = ([0.0f64; 2], 0);
        for one in &wanted {
            let scale = f64::from(reader.tracks()[one.track()].timescale);
            let lasts = if one.track() == 0 { PICTURE } else { 1024 };
            if !one.hidden() {
                let end = (one.pts() + lasts) as f64 / scale;
                ends[one.track()] = ends[one.track()].max(end);
            }
            octets += one.size() as usize;
        }
        assert!(octets < 4 * file.len(), "{octets} of {}", file.len());
        let end = reader.tracks()[1].audio_end_ns as f64 / 1e9;
        assert!((2.0..12.0).contains(&end), "{end}");
        // within a picture and a frame
        assert!((ends[0] - end).abs() < 0.067, "{ends:?} {end}");
        assert!((0.0..0.022).contains(&(ends[1] - end)), "{ends:?} {end}");
        for track in reader.tracks() {
            assert_eq!(track.edit_refused, Some(EditRefusal::Backwards));
        }
    }
    // an open edit that is over ahead of where the sound has to end was played whole
    let open = vec![(1000, 0, NORMAL), (0, 0, NORMAL)];
    let file = lasting(beside_file([&open, &whole]), 2000);
    let limits = Limits { file_len: Some(file.len() as u64), ..Limits::default() };
    let reader = Mp4Reader::bounded(&file, &[], limits).unwrap();
    let refused = reader.tracks().iter().map(|track| track.edit_refused).collect::<Vec<_>>();
    assert_eq!(refused, [None, Some(EditRefusal::Backwards)]);
    // sound that shows nothing again plays on
    let once = vec![(300, 0, NORMAL), (700, 300, NORMAL)];
    let file = beside_file([&whole, &once]);
    let mut reader = Mp4Reader::new(&file).unwrap();
    assert_eq!(reader.tracks()[1].edit_refused, None);
    reader.pace(true);
    let sound = std::iter::from_fn(|| reader.next_wanted()).filter(|one| one.1.track() == 1);
    assert_eq!(sound.count(), 48);
}

/// The places of what is shown again are no octets of the file, no rate is read over them.
#[test]
fn no_bit_rate_is_told_over_a_step_back() {
    let file = with_edits(&[(1000, 0), (1000, PICTURE as i32), (1000, 0)]);
    let most = file.len() as u64 * 8;
    let (shown, _, rates) = told(file, true);
    assert_eq!(shown.len(), 44);
    assert!(rates.iter().all(|rate| *rate <= most), "{rates:?}");
}

/// The edits show no more of the file again than its samples pay for, and a long list costs what
/// its octets do.
#[test]
fn edits_that_go_back_show_no_more_than_a_share_of_the_file() {
    let many: Vec<(u32, i32)> = vec![(1000, 0); 1000];
    let file = with_edits(&many);
    let reader = Mp4Reader::new(&file).unwrap();
    let track = &reader.tracks()[0];
    assert_eq!((track.goes_back, track.edit_refused), (true, Some(EditRefusal::Backwards)));
    let shown = asked(&file).len();
    assert!((2 * 15..=5 * 15).contains(&shown), "{shown} of 15000");
    let moov = file.len() - fixture("tiny_h264.mp4").len();
    assert!(reader.tables().bytes() < 8 * moov, "{} octets", reader.tables().bytes());
}

/// A track without a `ctts` whose pictures show out of the order they decode in puts out the
/// times they show at, and the edits that go back put them where they lead.
#[test]
fn pictures_without_composition_offsets_show_in_their_order() {
    let unstated = |entries: &[(u32, i32)]| {
        let mut file = edited("bframes_h264.mp4", entries);
        let at = file.windows(4).position(|name| name == b"ctts").expect("a ctts");
        file[at..at + 4].copy_from_slice(b"free");
        file
    };
    let times = |count| (0..count).map(stamp).collect::<Vec<_>>();
    for (entries, count) in [(&[(1000, 0)][..], 15), (&[(1000, 0), (1000, 0)], 30)] {
        let file = unstated(entries);
        assert!(Mp4Reader::new(&file).unwrap().tracks()[0].decode_timed);
        // a decoder puts pictures out in the order they show, each with the stamp of its own
        assert_eq!(played(file.clone(), true).0, times(count));
        assert_eq!(played(file, false).0, times(15));
    }
    for file in [edited("bframes_h264.mp4", &[(1000, 0)]), with_edits(&[(1000, 0)])] {
        assert!(!Mp4Reader::new(&file).unwrap().tracks()[0].decode_timed);
    }
    // an edit from within hides pictures by the times they decode at, and the config of a second
    // entry is not looked at
    let within = unstated(&[(600, 6 * PICTURE as i32)]);
    let twice = described_twice(&unstated(&[(1000, 0)]));
    for file in [within, twice] {
        assert!(!Mp4Reader::new(&file).unwrap().tracks()[0].decode_timed);
    }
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
    assert_eq!((back.tracks()[0].edit_refused, back.tracks()[0].goes_back), (None, true));
    assert_eq!(back.tracks()[0].duration_ns, 400_000_000);
    assert_eq!(back.samples().filter(|s| !s.hidden()).count(), 3, "in file order the first plays");
    let past = Mp4Reader::new(&with_edits(&[(200, 100 * PICTURE as i32)])).unwrap();
    assert_eq!(past.tracks()[0].edit_refused, Some(EditRefusal::NothingPresented));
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

/// `file` of one track with a second entry, wider than its first, which the last chunk names.
fn described_twice(file: &[u8]) -> Vec<u8> {
    fn grown(kind: &[u8; 4], body: &[u8], shift: u32) -> Vec<u8> {
        let word = |at: usize| u32::from_be_bytes(body[at..at + 4].try_into().unwrap());
        let made = match kind {
            b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" => {
                let inner = boxes(body).into_iter();
                inner.flat_map(|(kind, at, end)| grown(&kind, &body[at + 8..end], shift)).collect()
            }
            b"stsd" => {
                let mut wider = body[8..].to_vec();
                wider[33] += 16;
                [&[0, 0, 0, 0, 0, 0, 0, 2], &body[8..], &wider].concat()
            }
            // a chunk a sample, the last of the second entry
            b"stsc" => [0, 2, 1, 1, 1, 15, 1, 2].map(u32::to_be_bytes).concat(),
            b"stco" => {
                let at = word(8) + shift;
                [&[0, 15][..], &[at; 15]].concat().into_iter().flat_map(u32::to_be_bytes).collect()
            }
            _ => body.to_vec(),
        };
        boxed(kind, &made)
    }
    let &(_, start, end) = boxes(file).iter().find(|top| &top.0 == b"moov").expect("a moov");
    let body = &file[start + 8..end];
    let shift = grown(b"moov", body, 0).len() - (end - start);
    [&file[..start], &grown(b"moov", body, shift as u32), &file[end..]].concat()
}

/// The stamps in ms of the pictures and the sound of `tiny_av.mp4` shown in file order when its
/// tracks have these edits, media times in ms, what the two last and whether an edit is not
/// followed so.
fn beside(edits: [&[(u32, i32, u32)]; 2]) -> [(Vec<i64>, u64, bool); 2] {
    let reader = Mp4Reader::new(&beside_file(edits)).expect("resolves");
    [0, 1].map(|track| {
        let own = &reader.tracks()[track];
        let shown = reader.samples().filter(|one| one.track() == track && !one.hidden());
        let stamps = shown.map(|one| one.pts() * 1000 / i64::from(own.timescale)).collect();
        (stamps, own.duration_ns / 1_000_000, own.edit_refused.is_some() || own.goes_back)
    })
}

/// `tiny_av.mp4` with these edits, media times in ms.
fn beside_file(edits: [&[(u32, i32, u32)]; 2]) -> Vec<u8> {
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
    [&file[..start], &moov, &file[end..]].concat()
}

const NORMAL: u32 = 0x1_0000;

/// In file order the edits ahead of one that goes back play and nothing behind them does. A track
/// that goes back alone ends there and the other plays on, each where its own edits put it.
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
