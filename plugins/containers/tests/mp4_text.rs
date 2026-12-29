#![cfg(feature = "mp4_demux")]
// Tests own their fixtures and their recordings.
#![allow(clippy::disallowed_methods)]

use std::sync::{Arc, Mutex};

use profluens_containers::mp4::reader::length_ns;
use profluens_containers::mp4::{Mp4Demux, Mp4Reader};
use profluens_core::batch::Inputs;
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::format::OfferDesc;
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::pipeline::Pipeline;
use profluens_core::pull::Ask;

fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = ((8 + body.len()) as u32).to_be_bytes().to_vec();
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    out
}

fn full(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    boxed(kind, &[&[0u8; 4][..], body].concat())
}

fn be32(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_be_bytes()).collect()
}

fn movie(entry: &[u8], samples: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let build = |offset: u32| {
        let mut stts = be32(&[samples.len() as u32]);
        samples.iter().for_each(|(d, _)| stts.extend(be32(&[1, *d])));
        let mut stsz = be32(&[0, samples.len() as u32]);
        samples.iter().for_each(|(_, b)| stsz.extend(be32(&[b.len() as u32])));
        let stbl = [
            full(b"stsd", &[&be32(&[1])[..], entry].concat()),
            full(b"stts", &stts),
            full(b"stsz", &stsz),
            full(b"stsc", &be32(&[1, 1, samples.len() as u32, 1])),
            full(b"stco", &be32(&[1, offset])),
        ]
        .concat();
        let total: u32 = samples.iter().map(|s| s.0).sum();
        let mut mdhd = vec![0u8; 8];
        mdhd.extend(be32(&[1000, total, 0x55c4_0000]));
        let mut hdlr = vec![0u8; 4];
        hdlr.extend_from_slice(b"text");
        hdlr.extend([0u8; 13]);
        let mut tkhd = vec![0u8; 8];
        tkhd.extend(be32(&[1, 0, total]));
        tkhd.extend([0u8; 60]);
        let mdia =
            [full(b"mdhd", &mdhd), full(b"hdlr", &hdlr), boxed(b"minf", &boxed(b"stbl", &stbl))]
                .concat();
        let trak = boxed(b"trak", &[full(b"tkhd", &tkhd), boxed(b"mdia", &mdia)].concat());
        let mut mvhd = vec![0u8; 8];
        mvhd.extend(be32(&[1000, total]));
        mvhd.extend([0u8; 80]);
        [
            boxed(b"ftyp", b"isom\0\0\0\0isom"),
            boxed(b"moov", &[full(b"mvhd", &mvhd), trak].concat()),
        ]
        .concat()
    };
    let head = build(0);
    let head = build(head.len() as u32 + 8);
    let data: Vec<u8> = samples.iter().flat_map(|(_, b)| b.clone()).collect();
    [head, boxed(b"mdat", &data)].concat()
}

fn tx3g(text: &str) -> Vec<u8> {
    let mut b = (text.len() as u16).to_be_bytes().to_vec();
    b.extend_from_slice(text.as_bytes());
    b
}

fn vttc(text: &str) -> Vec<u8> {
    boxed(b"vttc", &[boxed(b"sttg", b"line:90%"), boxed(b"payl", text.as_bytes())].concat())
}

fn tx3g_entry() -> Vec<u8> {
    let mut body = vec![0, 0, 0, 0, 0, 0, 0, 1];
    body.extend([0u8; 30]);
    body.extend(boxed(b"ftab", &[0, 1, 0, 1, 5, b'A', b'r', b'i', b'a', b'l']));
    boxed(b"tx3g", &body)
}

fn wvtt_entry() -> Vec<u8> {
    boxed(b"wvtt", &[&[0u8, 0, 0, 0, 0, 0, 0, 1][..], &boxed(b"vttC", b"WEBVTT")].concat())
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
        let n = buf.memory.capacity().min(self.0.len() - self.1).min(7);
        buf.memory.as_mut_full()[..n].copy_from_slice(&self.0[self.1..self.1 + n]);
        buf.memory.set_len(n);
        ctx.out(SrcPad(0)).push(buf);
        self.1 += n;
        Ok(Flow::Ok)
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

type Cue = (u64, Option<u64>, String);

struct Record(Arc<Mutex<(Vec<Cue>, Option<String>)>>);

impl Element for Record {
    fn desc(&self) -> &'static ElementDesc {
        &RECORD_DESC
    }
    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let family = ctx
            .negotiated_sink(SinkPad(0))
            .and_then(|f| ctx.family_name(f.family))
            .map(str::to_string);
        let mut rec = self.0.lock().unwrap();
        rec.1 = family.or(rec.1.take());
        while let Some(buf) = inputs.pop() {
            let text = String::from_utf8_lossy(buf.memory.data()).into_owned();
            rec.0.push((buf.pts.nanos().expect("a stamped cue"), buf.duration.nanos(), text));
        }
        Ok(Flow::Ok)
    }
}

fn cues(file: Vec<u8>) -> (Vec<Cue>, Option<String>) {
    let mut p = Pipeline::new();
    let head = file.clone();
    let src = p.add(ByteSrc(file, 0));
    let demux = p.add(Mp4Demux::new(head));
    p.link(src.src(SrcPad(0)), demux.sink(Mp4Demux::IN)).expect("link");
    let added = p.preroll().expect("preroll").srcs;
    let rec = Arc::new(Mutex::new((Vec::new(), None)));
    let sink = p.add(Record(Arc::clone(&rec)));
    p.link(added[0].element.src(added[0].pad), sink.sink(SinkPad(0))).expect("link");
    p.run().expect("run");

    std::mem::take(&mut *rec.lock().unwrap())
}

const MS: u64 = 1_000_000;

/// Serves the demuxer's asks, a pulled run.
struct RangeSrc(Vec<u8>);

impl Element for RangeSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC_DESC
    }
    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        ctx.offer_ranges(SrcPad(0));
        Ok(())
    }
    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(Ask { offset, len, tag, mut buf }) = ctx.next_ask(SrcPad(0)) {
            let from = (offset as usize).min(self.0.len());
            let to = (from + len as usize).min(self.0.len());
            buf.memory.as_mut_full()[..to - from].copy_from_slice(&self.0[from..to]);
            buf.memory.set_len(to - from);
            ctx.serve(SrcPad(0), tag, buf);
        }
        Ok(if ctx.asks_over(SrcPad(0)) { Flow::Eos } else { Flow::Ok })
    }
}

/// Every pad's cues, the file pushed or pulled.
fn every_pad(file: Vec<u8>, pull: bool) -> Vec<Vec<Cue>> {
    let mut p = Pipeline::new();
    let head = file.clone();
    let src = if pull { p.add(RangeSrc(file)) } else { p.add(ByteSrc(file, 0)) };
    let demux = p.add(Mp4Demux::new(head));
    p.link(src.src(SrcPad(0)), demux.sink(Mp4Demux::IN)).expect("link");
    let added = p.preroll().expect("preroll").srcs;
    let recs: Vec<_> = added
        .iter()
        .map(|pad| {
            let rec = Arc::new(Mutex::new((Vec::new(), None)));
            let sink = p.add(Record(Arc::clone(&rec)));
            p.link(pad.element.src(pad.pad), sink.sink(SinkPad(0))).expect("link");
            rec
        })
        .collect();
    p.run().expect("run");
    recs.iter().map(|rec| std::mem::take(&mut rec.lock().unwrap().0)).collect()
}

/// A cue beside video, pushed or read by asks, lasts its sample's stts duration, an empty sample
/// a gap, the last one to the track's end.
#[test]
fn a_cue_beside_video_lasts_its_samples_duration_pushed_or_pulled() {
    let text = [(500, tx3g("")), (1_500, tx3g("one")), (700, tx3g("")), (2_300, tx3g("two"))];
    let file = movie_beside_video(&text, 6);
    for pull in [false, true] {
        let pads = every_pad(file.clone(), pull);
        let cue = |at: u64, dur: u64, text: &str| (at * MS, Some(dur * MS), text.to_string());
        assert_eq!(pads[1], [cue(500, 1_500, "one"), cue(2_700, 2_300, "two")], "pulled {pull}");
    }
}

/// `movie` beside a `vp09` track of `pictures` one second keyframes, the text chunk stored ahead
/// of the video chunk.
fn movie_beside_video(text: &[(u32, Vec<u8>)], pictures: u32) -> Vec<u8> {
    let mut vp09 = vec![0u8; 78];
    vp09[7] = 1;
    vp09[24..28].copy_from_slice(&[0, 64, 0, 48]);
    let pics: Vec<(u32, Vec<u8>)> = (0..pictures)
        .map(|n| {
            let mut b = vec![b'V'];
            b.extend(n.to_be_bytes());
            b.resize(8, 0);
            (1000, b)
        })
        .collect();
    let stbl = |entry: &[u8], samples: &[(u32, Vec<u8>)], offset: u32, sync: bool| {
        let mut stts = be32(&[samples.len() as u32]);
        samples.iter().for_each(|(d, _)| stts.extend(be32(&[1, *d])));
        let mut stsz = be32(&[0, samples.len() as u32]);
        samples.iter().for_each(|(_, b)| stsz.extend(be32(&[b.len() as u32])));
        let mut stbl = [
            full(b"stsd", &[&be32(&[1])[..], entry].concat()),
            full(b"stts", &stts),
            full(b"stsz", &stsz),
            full(b"stsc", &be32(&[1, 1, samples.len() as u32, 1])),
            full(b"stco", &be32(&[1, offset])),
        ]
        .concat();
        if sync {
            let all: Vec<u32> = (1..=samples.len() as u32).collect();
            let mut stss = be32(&[all.len() as u32]);
            stss.extend(be32(&all));
            stbl.extend(full(b"stss", &stss));
        }
        stbl
    };
    let trak = |id: u32, handler: Option<&[u8; 4]>, total: u32, dims: [u32; 2], stbl: Vec<u8>| {
        let mut mdhd = vec![0u8; 8];
        mdhd.extend(be32(&[1000, total, 0x55c4_0000]));
        let mut mdia = full(b"mdhd", &mdhd);
        if let Some(h) = handler {
            let mut hdlr = vec![0u8; 4];
            hdlr.extend_from_slice(h);
            hdlr.extend([0u8; 13]);
            mdia.extend(full(b"hdlr", &hdlr));
        }
        mdia.extend(boxed(b"minf", &boxed(b"stbl", &stbl)));
        let mut tkhd = vec![0u8; 8];
        tkhd.extend(be32(&[id, 0, total]));
        tkhd.extend([0u8; 52]);
        tkhd.extend(be32(&[dims[0] << 16, dims[1] << 16]));
        boxed(b"trak", &[full(b"tkhd", &tkhd), boxed(b"mdia", &mdia)].concat())
    };
    let text_total: u32 = text.iter().map(|s| s.0).sum();
    let build = |text_at: u32, video_at: u32| {
        let mut mvhd = vec![0u8; 8];
        mvhd.extend(be32(&[1000, text_total.max(pictures * 1000)]));
        mvhd.extend([0u8; 80]);
        let video = stbl(&boxed(b"vp09", &vp09), &pics, video_at, true);
        let text = stbl(&tx3g_entry(), text, text_at, false);
        let moov = [
            full(b"mvhd", &mvhd),
            trak(1, None, pictures * 1000, [64, 48], video),
            trak(2, Some(b"text"), text_total, [0, 0], text),
        ]
        .concat();
        [boxed(b"ftyp", b"isom\0\0\0\0isom"), boxed(b"moov", &moov)].concat()
    };
    let text_at = build(0, 0).len() as u32 + 8;
    let text_bytes: Vec<u8> = text.iter().flat_map(|(_, b)| b.clone()).collect();
    let head = build(text_at, text_at + text_bytes.len() as u32);
    let data = [text_bytes, pics.into_iter().flat_map(|(_, b)| b).collect()].concat();
    [head, boxed(b"mdat", &data)].concat()
}

/// A cue sample stored ahead of the keyframe a seek lands on is gone back for while its track is
/// on, not past the reach. With none up the next cue stored ahead is, and a track that is off
/// moves nothing.
#[test]
fn a_seek_goes_back_for_the_cue_up_on_a_track_that_is_on() {
    const S: u64 = 1_000_000_000;
    let text = [(2_000, tx3g("")), (3_000, tx3g("Up")), (35_000, tx3g("")), (1_000, tx3g("Last"))];
    let file = movie_beside_video(&text, 41);
    let mut reader = Mp4Reader::new(&file).expect("resolves");
    let tables = reader.tables();
    let offset = |track: usize, n: usize| {
        let mut of = tables.samples().filter(|s| usize::from(s.track_index()) == track);
        of.nth(n).expect("the sample").offset()
    };
    let on = tables.seek_index(&|_| true);
    let entry = |index: &profluens_core::pipeline::Index, sec: u64| {
        index.entries.iter().find(|e| e.time_ns == sec * S).copied().expect("an entry")
    };
    // 3 s is inside "Up", 1 s inside the gap before it, 30 s past the reach of the gap from 5 s,
    // so "Last" is the first the track needs
    assert_eq!((entry(&on, 3).restart, entry(&on, 3).restart_ns), (offset(1, 1), 2 * S));
    assert_eq!(entry(&on, 1).restart, offset(1, 0));
    assert_eq!(entry(&on, 30).restart, offset(1, 3), "{:?}", entry(&on, 30));
    assert_eq!(entry(&on, 40).restart, offset(1, 3));
    let off = tables.seek_index(&|_| false);
    assert!(off.entries.iter().all(|e| e.restart == e.byte), "{:?}", off.entries);
    // the stream restarted at the entry's byte gates the text track at the cue
    let r = reader.seek_stream(entry(&on, 3).restart, Some(3 * S), 3 * S);
    assert_eq!((r.to_byte, r.at_ns), (offset(1, 1), 2 * S));
    reader.select(1, false);
    let r = reader.seek_stream(offset(0, 3), Some(3 * S), 3 * S);
    assert_eq!(r.to_byte, offset(0, 3));
}

#[test]
fn tx3g_cues_come_out_as_subrip_with_their_durations() {
    let samples = [
        (200, tx3g("")),
        (700, tx3g("first cue")),
        (100, tx3g("")),
        (500, [tx3g("second\nline two"), boxed(b"styl", &[0, 0])].concat()),
        (0, tx3g("")),
    ];
    let file = movie(&tx3g_entry(), &samples);
    let reader = Mp4Reader::new(&file).expect("resolves");
    assert_eq!(reader.tracks()[0].family(), "subtitle/srt");
    let (got, family) = cues(file);
    assert_eq!(family.as_deref(), Some("subtitle/srt"));
    let want = [
        (200 * MS, Some(700 * MS), "first cue".to_string()),
        (MS * 1000, Some(500 * MS), "second\nline two".into()),
    ];
    assert_eq!(got, want);
}

/// QuickTime text, a `tx3g` sample of Mac OS Roman where it is no UTF-8.
#[test]
fn quicktime_text_comes_out_as_subrip() {
    let mut entry = tx3g_entry();
    entry[4..8].copy_from_slice(b"text");
    let samples = [
        (200, tx3g("")),
        (700, [tx3g("caf\u{e9}"), boxed(b"encd", &[0, 0, 1, 0])].concat()),
        (500, b"\x00\x04caf\x8E".to_vec()),
    ];
    let (got, family) = cues(movie(&entry, &samples));
    assert_eq!(family.as_deref(), Some("subtitle/srt"));
    let cue = |at: u64, dur: u64| (at * MS, Some(dur * MS), "caf\u{e9}".to_string());
    assert_eq!(got, [cue(200, 700), cue(900, 500)]);
}

/// Puts `more` at the end of `trak` number `index`, a chunk a track.
fn put_in_trak(file: &mut Vec<u8>, index: usize, more: &[u8]) {
    let grow = |file: &mut [u8], at: usize| {
        let size = u32::from_be_bytes(file[at..].first_chunk().copied().expect("a size"));
        file[at..at + 4].copy_from_slice(&(size + more.len() as u32).to_be_bytes());
        size
    };
    for table in 0..file.len() - 4 {
        if &file[table..table + 4] == b"stco" {
            grow(file, table + 12);
        }
    }
    let of = |file: &[u8], kind: &[u8; 4], n: usize| {
        let mut places = (4..file.len() - 4).filter(|at| &file[*at..at + 4] == kind);
        places.nth(n).expect("a box") - 4
    };
    let (moov, trak) = (of(file, b"moov", 0), of(file, b"trak", index));
    grow(file, moov);
    let end = trak + grow(file, trak) as usize;
    file.splice(end..end, more.iter().copied());
}

/// An edit that starts within a cue shows the rest of it from there, one that is up already
/// goes out no second time.
#[test]
fn a_cue_up_where_an_edit_starts_is_shown_for_the_rest_of_it() {
    let text = [(4_000, tx3g("one")), (1_000, tx3g("")), (3_000, tx3g("two"))];
    type Case<'a> = (&'a [(u32, i32)], usize, &'a [(u64, u64, &'a str)]);
    let cases: [Case<'_>; 5] = [
        (&[(2_000, 1_500), (3_000, 4_500)], 2, &[(0, 2_000, "one"), (2_500, 2_500, "two")]),
        (&[(1_000, 500), (1_000, 2_000)], 1, &[(0, 2_000, "one")]),
        (&[(500, -1), (5_000, 3_000)], 2, &[(500, 1_000, "one"), (2_500, 3_000, "two")]),
        // the second and the third go back, a pushed source plays the first alone
        (
            &[(1_000, 7_000), (1_000, 3_500), (1_000, 1_000)],
            1,
            &[(0, 1_000, "two"), (1_000, 500, "one"), (2_000, 1_000, "one")],
        ),
        // a cue ends where the edit starts
        (&[(4_000, 4_000)], 1, &[(1_000, 3_000, "two")]),
    ];
    for (edits, pushed, want) in cases {
        let rows: Vec<u8> = edits
            .iter()
            .flat_map(|(len, media)| [&be32(&[*len, *media as u32])[..], &[0, 1, 0, 0]].concat())
            .collect();
        let elst = full(b"elst", &[be32(&[edits.len() as u32]), rows].concat());
        let mut file = movie_beside_video(&text, 8);
        put_in_trak(&mut file, 1, &boxed(b"edts", &elst));
        for pull in [false, true] {
            let got: Vec<_> = std::mem::take(&mut every_pad(file.clone(), pull)[1]);
            let got: Vec<_> = got.iter().map(|cue| (cue.0 / MS, &cue.2[..])).collect();
            let count = if pull { want.len() } else { pushed };
            let stamps: Vec<_> = want[..count].iter().map(|cue| (cue.0, cue.2)).collect();
            assert_eq!(got, stamps, "{edits:?} pulled {pull}");
        }
        let lasts =
            every_pad(file, true)[1].iter().map(|cue| cue.1.unwrap() / MS).collect::<Vec<_>>();
        assert_eq!(lasts, want.iter().map(|cue| cue.1).collect::<Vec<_>>(), "{edits:?}");
    }
}

/// Titles a `chap` reference names are no captions, whatever they outlast.
#[test]
fn quicktime_text_of_chapters_is_no_caption() {
    let mut file = movie_beside_video(&[(9_000, tx3g("Intro"))], 6);
    let entry = file.windows(4).position(|kind| kind == b"tx3g").expect("an entry");
    file[entry..entry + 4].copy_from_slice(b"text");
    let family = |file: &[u8]| {
        let reader = Mp4Reader::new(file).expect("resolves");
        (reader.tracks()[1].family(), length_ns(reader.tracks()) / MS)
    };
    assert_eq!(family(&file), ("subtitle/srt", 9_000));
    put_in_trak(&mut file, 0, &boxed(b"tref", &boxed(b"chap", &be32(&[2]))));
    assert_eq!(family(&file), ("bytes", 6_000));
    let titles = &every_pad(file, true)[1];
    assert!(titles[0].2.ends_with("\u{5}Intro"), "as it is stored, {titles:?}");
}

#[test]
fn wvtt_cues_come_out_as_webvtt_text_with_their_settings_and_ids() {
    let named = boxed(
        b"vttc",
        &[boxed(b"iden", b"c7"), boxed(b"sttg", b"align:start"), boxed(b"payl", b"last")].concat(),
    );
    let samples = [
        (400, vttc("hello")),
        (300, boxed(b"vtte", &[])),
        (600, [vttc("<i>one</i>"), boxed(b"vtta", b"NOTE"), vttc("two")].concat()),
        (500, named),
    ];
    let (got, family) = cues(movie(&wvtt_entry(), &samples));
    assert_eq!(family.as_deref(), Some("subtitle/vtt"));
    let cue = |at: u64, dur: u64, text: &str| (at * MS, Some(dur * MS), text.to_string());
    assert_eq!(
        got,
        [
            cue(0, 400, "\nline:90%\nhello"),
            cue(700, 600, "\nline:90%\n<i>one</i>"),
            cue(700, 600, "\nline:90%\ntwo"),
            cue(1300, 500, "c7\nalign:start\nlast")
        ]
    );
}
