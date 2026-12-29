#![cfg(feature = "mp4_demux")]
// Test fixtures and a test rig, not an element.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::cell::Cell;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use profluens_containers::mp4::reader::MAX_CAPTIONS;
use profluens_containers::mp4::{Mp4Demux, Mp4Reader};
use profluens_core::batch::Inputs;
use profluens_core::buffer::BufferFlags;
use profluens_core::bus::BusMessage;
use profluens_core::clock::{Clock, MockClock};
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::format::OfferDesc;
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::log::{DebugSpec, Level, LogRecord, LogWriter};
use profluens_core::pipeline::{Index, Pipeline, SeekMode};
use profluens_core::pull::Ask;
use profluens_core::sched::Stepped;
use profluens_core::time::Timestamp;

const MS: u64 = 1_000_000;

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
const OUT: SrcPad = SrcPad(0);

type Asked = Arc<Mutex<Vec<(u64, u32)>>>;

/// Serves every range asked from memory and keeps what was asked, or pushes the file, from byte
/// `at` on, where it offers no ranges or none are wanted.
struct MemSrc {
    file: Arc<[u8]>,
    asked: Asked,
    offer: bool,
    at: usize,
}

impl Element for MemSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        if self.offer {
            ctx.offer_ranges(OUT);
        }
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        if !ctx.pulled(OUT) {
            if self.at >= self.file.len() {
                return Ok(Flow::Eos);
            }
            let Some(mut buf) = ctx.try_alloc() else { return Ok(Flow::Ok) };
            let n = buf.memory.capacity().min(self.file.len() - self.at);
            buf.memory.as_mut_full()[..n].copy_from_slice(&self.file[self.at..self.at + n]);
            buf.memory.set_len(n);
            ctx.out(OUT).push(buf);
            self.at += n;
            return Ok(Flow::Ok);
        }
        while let Some(Ask { offset, len, tag, mut buf }) = ctx.next_ask(OUT) {
            self.asked.lock().unwrap().push((offset, len));
            let from = (offset as usize).min(self.file.len());
            let to = (from + len as usize).min(self.file.len());
            buf.memory.as_mut_full()[..to - from].copy_from_slice(&self.file[from..to]);
            buf.memory.set_len(to - from);
            ctx.serve(OUT, tag, buf);
        }
        Ok(if ctx.asks_over(OUT) { Flow::Eos } else { Flow::Ok })
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if let (Event::FlushStart, Some(target)) = (event, ctx.seek_target()) {
            self.at = target.to_byte as usize;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Seen {
    /// Its stamp and how long it lasts.
    Frame(u64, Option<u64>),
    Flush,
}

type Log = Arc<Mutex<Vec<(usize, Seen)>>>;

struct RecSink {
    pad: usize,
    out: Log,
}

impl Element for RecSink {
    fn desc(&self) -> &'static ElementDesc {
        &SINK
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(buf) = inputs.pop() {
            if let (false, Some(pts)) = (buf.flags.contains(BufferFlags::HEADER), buf.pts.nanos()) {
                self.out.lock().unwrap().push((self.pad, Seen::Frame(pts, buf.duration.nanos())));
            }
        }
        Ok(Flow::Ok)
    }

    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if matches!(event, Event::FlushStart) {
            self.out.lock().unwrap().push((self.pad, Seen::Flush));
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
    boxed(kind, &[&[0u8; 4][..], body].concat())
}

fn be32(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_be_bytes()).collect()
}

fn tx3g(text: &str) -> Vec<u8> {
    let mut b = (text.len() as u16).to_be_bytes().to_vec();
    b.extend_from_slice(text.as_bytes());
    b
}

const PICTURES: u32 = 60;
const PICTURE: usize = 4096;
/// The captions in seconds, start and length. The track's samples between them are empty.
const CAPTIONS: [(u32, u32); 3] = [(2, 3), (30, 15), (50, 4)];

/// One `vp09` keyframe a second beside a `tx3g` track, a sample a chunk. A text sample is
/// stored behind the picture of the second it starts at.
fn film(ahead: bool) -> Vec<u8> {
    film_of(&CAPTIONS, ahead)
}

/// [`film`] with these captions.
fn film_of(captions: &[(u32, u32)], ahead: bool) -> Vec<u8> {
    film_apart(captions, ahead, 0)
}

/// [`film_of`] with `hole` bytes of nothing ahead of the first picture.
fn film_apart(captions: &[(u32, u32)], ahead: bool, hole: usize) -> Vec<u8> {
    film_edited(captions, ahead, hole, &[])
}

/// [`film_apart`], both tracks with the `edits`, a length and a media time in seconds each.
fn film_edited(captions: &[(u32, u32)], ahead: bool, hole: usize, edits: &[(u32, u32)]) -> Vec<u8> {
    let edts = {
        let mut elst = be32(&[edits.len() as u32]);
        for (len, media) in edits {
            elst.extend(be32(&[len * 1000, media * 1000, 1 << 16]));
        }
        if edits.is_empty() { Vec::new() } else { boxed(b"edts", &full(b"elst", &elst)) }
    };
    let mut vp09 = vec![0u8; 78];
    vp09[7] = 1;
    vp09[24..28].copy_from_slice(&[0, 64, 0, 48]);
    let mut entry = vec![0, 0, 0, 0, 0, 0, 0, 1];
    entry.extend([0u8; 30]);
    entry.extend(boxed(b"ftab", &[0, 1, 0, 1, 5, b'A', b'r', b'i', b'a', b'l']));
    let mut text: Vec<(u32, u32, Vec<u8>)> = Vec::new();
    let mut at = 0;
    for (n, (start, len)) in captions.iter().copied().enumerate() {
        if start > at {
            text.push((at, start - at, tx3g("")));
        }
        text.push((start, len, tx3g(&format!("caption {n}"))));
        at = start + len;
    }
    text.push((at, PICTURES - at, tx3g("")));
    let stbl = |entry: &[u8], samples: &[(u32, u32)], offsets: &[u32], sync: bool| {
        let mut stts = be32(&[samples.len() as u32]);
        samples.iter().for_each(|(d, _)| stts.extend(be32(&[1, *d])));
        let mut stsz = be32(&[0, samples.len() as u32]);
        samples.iter().for_each(|(_, size)| stsz.extend(be32(&[*size])));
        let mut stco = be32(&[offsets.len() as u32]);
        stco.extend(be32(offsets));
        let mut stbl = [
            full(b"stsd", &[&be32(&[1])[..], entry].concat()),
            full(b"stts", &stts),
            full(b"stsz", &stsz),
            full(b"stsc", &be32(&[1, 1, 1, 1])),
            full(b"stco", &stco),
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
    let trak = |id: u32, handler: Option<&[u8; 4]>, dims: [u32; 2], stbl: Vec<u8>| {
        let mut mdhd = vec![0u8; 8];
        mdhd.extend(be32(&[1000, PICTURES * 1000, 0x55c4_0000]));
        let mut mdia = full(b"mdhd", &mdhd);
        if let Some(h) = handler {
            let mut hdlr = vec![0u8; 4];
            hdlr.extend_from_slice(h);
            hdlr.extend([0u8; 13]);
            mdia.extend(full(b"hdlr", &hdlr));
        }
        mdia.extend(boxed(b"minf", &boxed(b"stbl", &stbl)));
        let mut tkhd = vec![0u8; 8];
        tkhd.extend(be32(&[id, 0, PICTURES * 1000]));
        tkhd.extend([0u8; 52]);
        tkhd.extend(be32(&[dims[0] << 16, dims[1] << 16]));
        boxed(b"trak", &[full(b"tkhd", &tkhd), edts.clone(), boxed(b"mdia", &mdia)].concat())
    };
    let build = |base: u32| {
        let (mut video_at, mut text_at, mut data) = (Vec::new(), Vec::new(), Vec::new());
        for (_, _, bytes) in text.iter().filter(|_| ahead) {
            text_at.push(base + data.len() as u32);
            data.extend_from_slice(bytes);
        }
        data.resize(data.len() + hole, 0);
        for n in 0..PICTURES {
            video_at.push(base + data.len() as u32);
            let mut picture = vec![b'V'];
            picture.extend(n.to_be_bytes());
            picture.resize(PICTURE, 0);
            data.extend(picture);
            for (_, _, bytes) in text.iter().filter(|t| !ahead && t.0 == n) {
                text_at.push(base + data.len() as u32);
                data.extend_from_slice(bytes);
            }
        }
        let mut mvhd = vec![0u8; 8];
        mvhd.extend(be32(&[1000, PICTURES * 1000]));
        mvhd.extend([0u8; 80]);
        let pictures = vec![(1000, PICTURE as u32); PICTURES as usize];
        let cues: Vec<(u32, u32)> = text.iter().map(|t| (t.1 * 1000, t.2.len() as u32)).collect();
        let moov = [
            full(b"mvhd", &mvhd),
            trak(1, None, [64, 48], stbl(&boxed(b"vp09", &vp09), &pictures, &video_at, true)),
            trak(2, Some(b"text"), [0, 0], stbl(&boxed(b"tx3g", &entry), &cues, &text_at, false)),
        ]
        .concat();
        ([boxed(b"ftyp", b"isom\0\0\0\0isom"), boxed(b"moov", &moov)].concat(), data)
    };
    let base = build(0).0.len() as u32 + 8;
    let (head, data) = build(base);
    [head, boxed(b"mdat", &data)].concat()
}

struct Ran {
    seen: Vec<(usize, Seen)>,
    /// The ranges asked of the source from the last step on, the switch or the seek.
    asked: Vec<(u64, u32)>,
    /// Where the index restarted the caption stream at the switch.
    restart: Option<(u64, Timestamp)>,
    /// The captions the index named when the run ended.
    captions: usize,
    /// The caption streams the index named uncued when the run ended.
    uncued: Vec<u32>,
    warned: Vec<&'static str>,
    /// The index after each step.
    indexes: Vec<Index>,
}

#[derive(Default)]
struct Warned(Mutex<Vec<&'static str>>);

impl LogWriter for Warned {
    fn record(&self, record: &LogRecord) {
        self.0.lock().unwrap().push(record.event);
    }

    fn line(&self, _level: Level, _message: std::fmt::Arguments<'_>) {}
}

impl Ran {
    /// The stamps pad `n` saw behind its last flush.
    fn after_flush(&self, n: usize) -> Vec<u64> {
        let own: Vec<&Seen> = self.seen.iter().filter(|(p, _)| *p == n).map(|(_, s)| s).collect();
        let from = own.iter().rposition(|s| **s == Seen::Flush).map_or(0, |at| at + 1);
        own[from..].iter().filter_map(|s| s.stamp()).collect()
    }

    fn asked_below(&self, byte: u64) -> Vec<(u64, u32)> {
        self.asked.iter().copied().filter(|a| a.0 < byte).collect()
    }
}

impl Seen {
    fn stamp(&self) -> Option<u64> {
        match self {
            Seen::Frame(pts, _) => Some(*pts),
            Seen::Flush => None,
        }
    }
}

/// Plays `file` pulled with the video on. The caption stream is switched on at `text_ms` with
/// the restart the index names, then an exact seek to `seek_ms`, each where given.
fn play(file: &[u8], text_ms: Option<u64>, seek_ms: Option<u64>) -> Ran {
    run(file, false, text_ms, seek_ms)
}

fn run(file: &[u8], pushed: bool, text_ms: Option<u64>, seek_ms: Option<u64>) -> Ran {
    run_to(
        file,
        Mp4Demux::new(file.to_vec()),
        pushed,
        text_ms,
        seek_ms.map(|ms| (ms, SeekMode::Accurate)),
    )
}

/// What a run does next, once it did the one before.
#[derive(Clone, Copy)]
enum Do {
    /// Plays until a picture of so many ms, or the end, went out.
    Till(Option<u64>),
    /// Plays until so many ranges were asked since the last seek or switch.
    Asked(usize),
    /// Plays until the last switch is spliced in.
    Spliced,
    /// Switches caption stream `n` on at so many ms with the restart the index names.
    On(u32, u64),
    /// Switches it off, by the next switch on.
    Off(u32),
    Seek(u64, SeekMode),
}

fn run_to(
    file: &[u8],
    demux: Mp4Demux,
    pushed: bool,
    text_ms: Option<u64>,
    seek_to: Option<(u64, SeekMode)>,
) -> Ran {
    let mut steps = vec![Do::Till(Some(text_ms.unwrap_or(2_000)))];
    if let Some(ms) = text_ms {
        steps.push(Do::On(1, ms));
        steps.extend(seek_to.map(|_| Do::Till(Some(ms + 2_000))));
    }
    steps.extend(seek_to.map(|(ms, mode)| Do::Seek(ms, mode)));
    steps.push(Do::Till(None));
    script(file, demux, pushed, &steps)
}

fn script(file: &[u8], demux: Mp4Demux, pushed: bool, steps: &[Do]) -> Ran {
    // a few pictures, so the read stays near what plays
    script_in(64 << 10, file, demux, pushed, steps)
}

fn script_in(budget: u64, file: &[u8], demux: Mp4Demux, pushed: bool, steps: &[Do]) -> Ran {
    let clock = MockClock::new();
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let mut p = Pipeline::with(DebugSpec::parse("warn"), false, Arc::clone(&shared));
    let warned = Arc::new(Warned::default());
    p.set_log_writer(Arc::clone(&warned) as Arc<dyn LogWriter>);
    p.set_select_all(false);
    let asked: Asked = Arc::default();
    let src =
        p.add(MemSrc { file: Arc::from(file), asked: Arc::clone(&asked), offer: !pushed, at: 0 });
    let demux = p.add(demux);
    p.set_element_pool_bytes(demux, 16 << 10, 64, budget);
    p.link(src.src(OUT), demux.sink(Mp4Demux::IN)).unwrap();
    p.preroll().unwrap();
    let out: Log = Arc::default();
    let link = |p: &mut Pipeline, n: u32| {
        let pad = p.select(demux, n).unwrap();
        let sink = p.add(RecSink { pad: n as usize, out: Arc::clone(&out) });
        p.link(demux.src(pad), sink.sink(SinkPad(0))).unwrap()
    };
    let mut links = [(0, link(&mut p, 0))].to_vec();
    let mut run: Stepped = p.step(Arc::clone(&shared)).unwrap();
    let go = |run: &mut Stepped, over: &dyn Fn() -> bool| {
        for _ in 0..1_000_000u64 {
            if over() {
                return;
            }
            run.service();
            let Some(g) = (0..run.groups()).find(|g| run.ready(*g)) else {
                let Some(to) = run.next_deadline() else { return };
                if to > clock.now() {
                    clock.advance(Timestamp(to.0 - clock.now().0));
                }
                continue;
            };
            run.pass(g).expect("a pass");
        }
        panic!("the run did not end");
    };
    let past = |ms: u64| {
        let seen = out.lock().unwrap();
        seen.iter().any(|(n, s)| *n == 0 && s.stamp().is_some_and(|t| t >= ms * MS))
    };
    let (mut restart, mut indexes) = (None, Vec::new());
    for step in steps {
        match *step {
            Do::Till(until) => go(&mut run, &|| until.is_some_and(past)),
            Do::Spliced => {
                while p.changing() {
                    let turns = Cell::new(0);
                    go(&mut run, &|| turns.replace(1) == 1);
                }
            }
            Do::Asked(count) => go(&mut run, &|| asked.lock().unwrap().len() >= count),
            Do::On(n, ms) => {
                let at = Timestamp(ms * MS);
                restart = p.index(demux).and_then(|ix| ix.restart_for(n, at));
                asked.lock().unwrap().clear();
                links.push((n, link(&mut p, n)));
                let targets: Vec<_> =
                    restart.into_iter().flat_map(|(b, t)| [(src, b, t), (demux, b, t)]).collect();
                p.commit_at(at, &targets).unwrap();
            }
            Do::Off(n) => {
                let at = links.iter().position(|(on, _)| *on == n).expect("a link");
                p.unlink(links.remove(at).1).unwrap();
            }
            Do::Seek(ms, mode) => {
                asked.lock().unwrap().clear();
                p.control().seek(Timestamp(ms * MS), mode).unwrap();
            }
        }
        indexes.extend(p.index(demux).map(|index| (*index).clone()));
    }
    let captions = p.index(demux).map_or(0, |ix| ix.captions.len());
    let uncued = p.index(demux).map(|ix| ix.uncued.clone()).unwrap_or_default();
    let _ = run.finish();
    while let Some(m) = p.bus().try_recv() {
        if let BusMessage::Error { error, .. } = m {
            panic!("an error on the bus, {error}");
        }
    }
    drop(p);
    let seen = std::mem::take(&mut *out.lock().unwrap());
    let asked = std::mem::take(&mut *asked.lock().unwrap());
    let warned = std::mem::take(&mut *warned.0.lock().unwrap());
    Ran { seen, asked, restart, captions, uncued, warned, indexes }
}

/// Where sample `n` of track `track` lies and its size.
fn sample_at(file: &[u8], track: usize, n: usize) -> (u64, u32) {
    let tables = Mp4Reader::new(file).expect("resolves").tables();
    let s = tables.samples().filter(|s| s.track() == track).nth(n).expect("the sample");
    (s.offset(), s.size())
}

const S: u64 = 1_000 * MS;

/// The caption up at the target was stored nine pictures ahead of the key. A pulled seek asks
/// its sample alone before the key, a pushed source restarts at it and reads those pictures.
#[test]
fn a_pulled_seek_with_a_text_track_on_reads_only_the_caption_up_before_the_key() {
    let file = film(false);
    let (key, caption) = (sample_at(&file, 0, 40).0, sample_at(&file, 1, 3));
    let ran = play(&file, Some(5_000), Some(40_500));
    assert_eq!(ran.asked_below(key), [caption]);
    assert_eq!(ran.after_flush(0).first(), Some(&(40 * S)));
    assert_eq!(ran.after_flush(1), [30 * S, 50 * S], "the caption up and the one behind it");
    let index = Mp4Reader::new(&file).expect("resolves").tables().seek_index(&|_| true);
    let entry = index.entries.iter().find(|e| e.time_ns == 40 * S).expect("an entry");
    assert_eq!((entry.byte, entry.restart), (key, caption.0));
    assert_eq!(key - caption.0, 9 * PICTURE as u64 + 11, "what a pushed restart reads");
}

/// The edits start two seconds into the second caption and one into the first. Each is up from
/// there, also behind a seek, which goes back for it as for one shown from its own start.
#[test]
fn a_seek_behind_an_edit_that_starts_within_a_caption_shows_the_rest_of_it() {
    for ahead in [false, true] {
        let file = film_edited(&CAPTIONS, ahead, 0, &[(10, 32), (10, 3)]);
        for (seek_ms, pushed, want) in [
            (None, false, &[0, 10 * S][..]),
            (None, true, &[0]),
            (Some(5_500), false, &[0, 10 * S]),
            (Some(5_500), true, &[0]),
            (Some(11_500), false, &[10 * S]),
        ] {
            let ran = run(&file, pushed, Some(0), seek_ms);
            assert_eq!(ran.after_flush(1), want, "ahead {ahead} pushed {pushed} to {seek_ms:?}");
        }
    }
}

/// A text track whose samples all lie ahead of the pictures. The seek asks the caption up and
/// the track's samples behind it, no picture before the key.
#[test]
fn a_pulled_seek_reads_a_caption_stored_ahead_of_every_picture_and_no_picture_before_the_key() {
    let file = film(true);
    let (key, caption) = (sample_at(&file, 0, 40).0, sample_at(&file, 1, 3));
    let ran = play(&file, Some(5_000), Some(40_500));
    let below = ran.asked_below(key);
    assert!(below.iter().all(|a| a.0 >= caption.0 && a.0 < sample_at(&file, 0, 0).0), "{below:?}");
    assert_eq!(below.iter().map(|a| a.1).sum::<u32>(), 11 + 2 + 11 + 2, "{below:?}");
    assert_eq!(ran.after_flush(0).first(), Some(&(40 * S)));
    assert_eq!(ran.after_flush(1), [30 * S, 50 * S]);
}

/// No caption is up at the target or its key, the last one ended longer ago than the reach. The
/// next, stored ahead of every picture, is read all the same and no older sample is.
#[test]
fn a_seek_into_a_long_gap_reads_the_next_caption_stored_ahead_of_every_picture() {
    let file = film_of(&[(2, 3), (50, 4)], true);
    let (key, next) = (sample_at(&file, 0, 40).0, sample_at(&file, 1, 3));
    for pushed in [true, false] {
        for mode in [SeekMode::Accurate, SeekMode::Keyframe, SeekMode::Preview] {
            let demux = Mp4Demux::new(file.clone());
            let ran = run_to(&file, demux, pushed, Some(5_000), Some((40_500, mode)));
            assert_eq!(ran.after_flush(0).first(), Some(&(40 * S)), "{mode:?} pushed {pushed}");
            assert_eq!(ran.after_flush(1), [50 * S], "{mode:?} pushed {pushed}");
            let below = ran.asked_below(key);
            assert!(below.iter().all(|asked| asked.0 >= next.0), "{below:?}");
        }
    }
    let tables = Mp4Reader::new(&file).expect("resolves").tables();
    assert_eq!(tables.restart(40 * S, 40 * S, &|_| true).to_byte, next.0);
    let near = film_of(&[(2, 3), (50, 4)], false);
    let index = Mp4Reader::new(&near).expect("resolves").tables().seek_index(&|_| true);
    let entry = index.entries.iter().find(|entry| entry.time_ns == 40 * S).expect("an entry");
    assert_eq!(entry.restart, entry.byte, "a caption stored behind the key moves no restart");
}

/// A caption that is not up yet is gone back for within 16 MB of the key by a pushed source, which
/// reads all that lies between, and said where it is left out. One up is at any distance, and a
/// pulled source reads either alone.
#[test]
fn a_pushed_seek_goes_back_for_the_next_caption_within_a_bound() {
    const NEXT: &[(u32, u32)] = &[(2, 3), (50, 4)];
    for (captions, hole, back) in
        [(NEXT, 15 << 20, true), (NEXT, 17 << 20, false), (&CAPTIONS, 17 << 20, true)]
    {
        let file = film_apart(captions, true, hole);
        let (key, caption) = (sample_at(&file, 0, 40).0, sample_at(&file, 1, 3).0);
        let index = Mp4Reader::new(&file).expect("resolves").tables().seek_index(&|_| true);
        let entry = index.entries.iter().find(|entry| entry.time_ns == 40 * S).expect("an entry");
        let restart = if back { caption } else { key };
        assert_eq!((entry.byte, entry.restart), (key, restart), "{captions:?} {hole}");
        for pushed in [true, false] {
            let demux = Mp4Demux::new(file.clone());
            let to = Some((40_500, SeekMode::Accurate));
            let ran = run_to(&file, demux, pushed, Some(5_000), to);
            let name = format!("{captions:?} {hole} pushed {pushed}");
            assert_eq!(ran.after_flush(0).first(), Some(&(40 * S)), "{name}");
            let skipped = pushed && !back;
            assert_eq!(ran.after_flush(1).last(), (!skipped).then_some(&(50 * S)), "{name}");
            let said = ran.warned.iter().filter(|event| **event == "captions_skipped").count();
            assert_eq!(said, usize::from(skipped), "{name} {:?}", ran.warned);
        }
    }
}

/// A text track switched on while the video plays restarts at the key of the position, its
/// caption up stored nine pictures before. Only that sample is asked before the key, and
/// every picture goes out once.
#[test]
fn a_text_track_switched_on_reads_its_caption_up_and_no_picture_again() {
    let file = film(false);
    let (key, caption) = (sample_at(&file, 0, 40).0, sample_at(&file, 1, 3));
    let ran = play(&file, Some(40_500), None);
    assert_eq!(ran.restart, Some((key, Timestamp(40 * S))));
    assert_eq!(ran.asked_below(key), [caption]);
    assert_eq!(ran.after_flush(1), [30 * S, 50 * S]);
    let pictures: Vec<u64> = (0..u64::from(PICTURES)).map(|n| n * S).collect();
    assert_eq!(ran.after_flush(0), pictures);
}

/// A text track stored ahead of every picture is switched on while the video plays. Its
/// samples lie before any byte the index can name. The restart is the key all the same, the
/// track is asked from its caption up on, and no picture is read again.
#[test]
fn a_text_track_stored_ahead_of_the_restart_is_read_from_its_caption_up_when_switched_on() {
    let file = film(true);
    let (first, key) = (sample_at(&file, 0, 0).0, sample_at(&file, 0, 40).0);
    let caption = sample_at(&file, 1, 3);
    let ran = play(&file, Some(40_500), None);
    assert_eq!(ran.restart, Some((key, Timestamp(40 * S))));
    let below = ran.asked_below(key);
    assert!(below.iter().all(|a| a.0 >= caption.0 && a.0 + u64::from(a.1) <= first), "{below:?}");
    assert_eq!(below.iter().map(|a| a.1).sum::<u32>(), 11 + 2 + 11 + 2, "{below:?}");
    assert_eq!(ran.after_flush(1), [30 * S, 50 * S], "the caption up and the one behind it");
    let pictures: Vec<u64> = (0..u64::from(PICTURES)).map(|n| n * S).collect();
    assert_eq!(ran.after_flush(0), pictures);
}

/// A pushed source reads nothing aside, so its index goes on naming the captions a restart
/// has to go back for. A pulled one names none.
#[test]
fn a_pushed_run_keeps_the_captions_in_its_index_and_a_pulled_one_names_none() {
    let file = film(false);
    assert_eq!(run(&file, true, None, None).captions, CAPTIONS.len() + 4, "every text sample");
    assert_eq!(play(&file, None, None).captions, 0);
}

/// Only a caption track's link moves a restart. The picture's off and on keeps the index, and it
/// is the one a fresh build of the tables gives.
#[test]
fn a_link_of_another_track_keeps_the_index_a_rebuild_would_give() {
    let file = film(false);
    for pushed in [false, true] {
        let steps = [
            Do::Till(Some(3_000)),
            Do::On(1, 5_000),
            Do::Spliced,
            Do::Off(0),
            Do::On(0, 20_000),
            Do::Spliced,
        ];
        let ran = script(&file, Mp4Demux::new(file.to_vec()), pushed, &steps);
        let built = |on: bool| {
            let tables = Mp4Reader::new(&file).expect("resolves").tables();
            tables.seek_index(&|track| on && track == 1)
        };
        let (off, on) = (built(false), built(true));
        assert_ne!(off.entries, on.entries, "a caption track's link moves the restarts");
        let at = |step: usize| &ran.indexes[step];
        assert_eq!(at(0).entries, off.entries);
        for step in [2, 5] {
            assert_eq!(at(step).entries, on.entries, "step {step}, pushed {pushed}");
            assert_eq!(at(step).captions.is_empty(), !pushed);
        }
    }
}

/// The bytes of a picture of [`fragmented`], wider than a head is read.
const WIDE: usize = 40 << 10;
/// What the head of a fragment is read with first.
const HEAD: u32 = 32 << 10;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum Listed {
    /// A `sidx` behind the `moov` names every fragment.
    #[default]
    Sidx,
    /// An `mfra` at the end names each `n`th fragment.
    Mfra(usize),
    /// Nothing names one, only the walk finds them.
    Nowhere,
}

#[derive(Clone, Copy, Default)]
struct Shape<'a> {
    /// The seconds a fragment lasts.
    every: u32,
    /// The cues, start, length and words. None leaves the track out.
    text: Option<&'a [(u32, u32, &'a str)]>,
    listed: Listed,
    /// How many seconds before its start a cue is stored.
    ahead: u32,
    /// The text tracks, with the same cues.
    texts: u32,
    /// Bytes each `moof` is filled up with, and those that part it from its `mdat`, or that lie
    /// ahead of the first sample in the `mdat` of one `behind`.
    pad: usize,
    parted: usize,
    /// The captions of a fragment lie in an `mdat` of their own behind that of its pictures.
    apart: bool,
    /// The fragments state no decode time.
    timeless: bool,
    /// The `moov` holds the samples of the first `every` seconds, no `moof` does.
    hybrid: bool,
    /// It lies behind them, as AVFoundation records.
    behind: bool,
    /// The seconds of the media an edit of each text track cuts at the start.
    edit: u32,
}

/// The octets of the `ftyp`.
const FTYP: usize = 20;

struct Fragmented {
    file: Vec<u8>,
    mfra: Vec<u8>,
    /// Where each fragment starts.
    at: Vec<u64>,
}

/// One `vp09` keyframe a second beside a `tx3g` track in fragments of `every` seconds. A text
/// sample lies behind the pictures of the fragment it starts in.
fn fragmented(every: u32, text: Option<&[(u32, u32, &str)]>, listed: Listed) -> Fragmented {
    shaped(&Shape { every, text, listed, texts: 1, ..Shape::default() })
}

fn shaped(shape: &Shape<'_>) -> Fragmented {
    let &Shape { every, text, listed, ahead, texts, pad, parted, apart, timeless, .. } = shape;
    let &Shape { hybrid, behind, edit, .. } = shape;
    let texts = if text.is_some() { 2..2 + texts } else { 2..2 };
    let mut vp09 = vec![0u8; 78];
    vp09[7] = 1;
    vp09[24..28].copy_from_slice(&[0, 64, 0, 48]);
    let mut entry = vec![0, 0, 0, 0, 0, 0, 0, 1];
    entry.extend([0u8; 30]);
    let stbl = |entry: &[u8], rows: &[(u32, u32)], at: u32| {
        let count = rows.len() as u32;
        let chunks = u32::from(count > 0);
        let times: Vec<u32> = rows.iter().flat_map(|(ticks, _)| [1, *ticks]).collect();
        let sizes: Vec<u32> = rows.iter().map(|(_, size)| *size).collect();
        [
            full(b"stsd", &[&be32(&[1])[..], entry].concat()),
            full(b"stts", &[be32(&[count]), be32(&times)].concat()),
            full(b"stsz", &[be32(&[0, count]), be32(&sizes)].concat()),
            full(b"stsc", &be32(&[chunks, 1, count, 1][..1 + 3 * chunks as usize])),
            full(b"stco", &be32(&[chunks, at][..1 + chunks as usize])),
        ]
        .concat()
    };
    let head = |pictures: &[(u32, u32)], cues: &[(u32, u32)], at: u32| {
        let mut mvhd = vec![0u8; 8];
        mvhd.extend(be32(&[1000, PICTURES * 1000]));
        mvhd.extend([0u8; 80]);
        let mut moov = full(b"mvhd", &mvhd);
        let ms = PICTURES * 1000;
        let video = stbl(&boxed(b"vp09", &vp09), pictures, at);
        moov.extend(trak_of(1, None, [64, 48], ms, &video));
        let mut mvex = full(b"trex", &be32(&[1, 1, 0, 0, 0]));
        for id in texts.clone() {
            let before = pictures.iter().chain(cues.iter().filter(|_| id == 3));
            let behind = at + before.map(|row| row.1).sum::<u32>();
            let tx3g = stbl(&boxed(b"tx3g", &entry), cues, behind);
            let mut trak = trak_of(id, Some(b"text"), [0, 0], ms, &tx3g);
            if edit > 0 {
                let elst = full(b"elst", &be32(&[1, 0, edit * 1000, 1 << 16]));
                trak = boxed(b"trak", &[&trak[8..], &boxed(b"edts", &elst)].concat());
            }
            moov.extend(trak);
            mvex.extend(full(b"trex", &be32(&[id, 1, 0, 0, 0])));
        }
        moov.extend(boxed(b"mvex", &mvex));
        [boxed(b"ftyp", b"isom\0\0\0\0isom"), boxed(b"moov", &moov)].concat()
    };

    let traf = |id: u32, at: u32, data: u32, rows: &[(u32, u32)]| {
        let mut trun = [&[0, 0, 0x03, 0x01][..], &be32(&[rows.len() as u32, data])].concat();
        rows.iter().for_each(|(ticks, size)| trun.extend(be32(&[*ticks, *size])));
        let tfhd = boxed(b"tfhd", &[&[0, 2, 0, 0][..], &be32(&[id])].concat());
        let tfdt = full(b"tfdt", &be32(&[at * 1000]));
        let tfdt = if timeless { Vec::new() } else { tfdt };
        boxed(b"traf", &[tfhd, tfdt, boxed(b"trun", &trun)].concat())
    };
    let mut file = head(&[], &[], 0);
    let fragments: Vec<Vec<u8>> = (0..PICTURES)
        .step_by(every as usize)
        .map(|from| {
            let stored = |at: u32| at.saturating_sub(ahead);
            let own = |cue: &&(u32, u32, &str)| (from..from + every).contains(&stored(cue.0));
            let cues: Vec<_> = text.unwrap_or_default().iter().filter(own).collect();
            let pictures = vec![(1000, WIDE as u32); every as usize];
            let words: Vec<Vec<u8>> = cues.iter().map(|cue| tx3g(cue.2)).collect();
            let rows: Vec<(u32, u32)> =
                cues.iter().zip(&words).map(|(cue, w)| (cue.1 * 1000, w.len() as u32)).collect();
            let data =
                [vec![b'V'; WIDE * every as usize], words.concat().repeat(texts.len())].concat();
            if behind && from == 0 {
                file.truncate(FTYP);
                let head = head(&pictures, &rows, (FTYP + 8 + parted) as u32);
                let data = [vec![0; parted], data].concat();
                return [&boxed(b"mdat", &data), &head[FTYP..]].concat();
            }
            if hybrid && from == 0 {
                let at = head(&pictures, &rows, 0).len() as u32 + 8;
                file = head(&pictures, &rows, at);
                return boxed(b"mdat", &data);
            }
            let moof = |head: u32| {
                let mut body = traf(1, from, head, &pictures);
                let mut at = head + every * WIDE as u32 + if apart { 8 } else { 0 };
                for (id, first) in texts.clone().filter_map(|id| Some((id, cues.first()?))) {
                    body.extend(traf(id, first.0, at, &rows));
                    at += rows.iter().map(|row| row.1).sum::<u32>();
                }
                body.extend(boxed(b"free", &vec![0; pad]));
                boxed(b"moof", &body)
            };
            let part = if parted > 0 { boxed(b"free", &vec![0; parted]) } else { Vec::new() };
            let moof = moof((moof(0).len() + part.len()) as u32 + 8);
            let (seen, read) = data.split_at(if apart { WIDE * every as usize } else { 0 });
            let seen = if apart { boxed(b"mdat", seen) } else { Vec::new() };
            [moof, part, seen, boxed(b"mdat", read)].concat()
        })
        .collect();

    if listed == Listed::Sidx {
        let mut sidx = be32(&[1, 1000, 0, 0, fragments.len() as u32]);
        for fragment in &fragments {
            sidx.extend(be32(&[fragment.len() as u32, every * 1000, 0x9000_0000]));
        }
        file.extend(full(b"sidx", &sidx));
    }
    let mut at = Vec::new();
    for fragment in &fragments {
        at.push(file.len() as u64);
        file.extend(fragment);
    }
    let mut mfra = Vec::new();
    if let Listed::Mfra(nth) = listed {
        let rows: Vec<(u32, u32)> = at
            .iter()
            .zip(0..)
            .skip((hybrid || behind).into())
            .step_by(nth)
            .map(|(at, n)| (n * every * 1000, *at as u32))
            .collect();
        let mut tfra = be32(&[1, 0, rows.len() as u32]);
        for (time, moof) in rows {
            tfra.extend(be32(&[time, moof]));
            tfra.extend([1, 1, 1]);
        }
        let tfra = full(b"tfra", &tfra);
        let mfro = full(b"mfro", &be32(&[tfra.len() as u32 + 24]));
        mfra = boxed(b"mfra", &[tfra, mfro].concat());
        file.extend(&mfra);
    }
    Fragmented { file, mfra, at }
}

impl Fragmented {
    /// Plays it, the text on from 5 s where `text`, then seeks.
    fn seek(&self, text: bool, seek_ms: u64, mode: SeekMode) -> Ran {
        let demux = Mp4Demux::resolved(self.reader());
        run_to(&self.file, demux, false, text.then_some(5_000), Some((seek_ms, mode)))
    }

    fn reader(&self) -> Mp4Reader {
        Mp4Reader::indexed(&self.file, &self.mfra).expect("resolves")
    }

    /// The reads of the heads of the fragments that start at `seconds`, `every` long.
    fn heads(&self, every: u32, seconds: &[u32]) -> Vec<(u64, u32)> {
        seconds.iter().map(|at| (self.at[(at / every) as usize], HEAD)).collect()
    }
}

/// The captions of [`CAPTIONS`] with an empty sample in each gap.
const WORDS: [(u32, u32, &str); 7] = [
    (0, 2, ""),
    (2, 3, "one"),
    (5, 25, ""),
    (30, 15, "two"),
    (45, 5, ""),
    (50, 4, "three"),
    (54, 6, ""),
];

/// The caption up at the target lies five fragments before the one the seek starts at. Their
/// heads are read from the nearest back to its own, then it alone, and no picture.
#[test]
fn a_seek_in_a_fragmented_movie_reads_the_caption_up_from_an_earlier_fragment() {
    for listed in [Listed::Sidx, Listed::Mfra(1)] {
        let film = fragmented(2, Some(&WORDS), listed);
        let ran = film.seek(true, 40_500, SeekMode::Accurate);
        let key = film.at[20];
        let mut want = film.heads(2, &[38, 36, 34, 32, 30]);
        want.push((film.at[16] - 5, 5));
        assert_eq!(ran.asked_below(key), want, "{listed:?}");
        assert_eq!(ran.after_flush(0).first(), Some(&(40 * S)), "{listed:?}");
        let text = ran.after_flush(1);
        assert_eq!(text, [30 * S, 50 * S], "{listed:?}, the one up and the one behind it");
    }
}

/// The edit of the text track starts a second into a caption, or behind one, which is not shown.
#[test]
fn a_fragmented_movie_shows_the_rest_of_the_caption_up_where_its_edit_starts() {
    let (two, three) = ((30 * S, 15 * S), (50 * S, 4 * S));
    for (edit, first) in [(3, Some((0, 2 * S))), (6, None)] {
        let shape = Shape { every: 2, text: Some(&WORDS), texts: 1, edit, ..Shape::default() };
        let film = shaped(&shape);
        let later = [two, three].map(|(at, lasts)| (at - u64::from(edit) * S, lasts));
        let want: Vec<(u64, u64)> = first.into_iter().chain(later).collect();
        for (pushed, seek) in
            [(false, None), (true, None), (false, Some((1_000, SeekMode::Accurate)))]
        {
            let demux = Mp4Demux::resolved(film.reader());
            let ran = run_to(&film.file, demux, pushed, Some(0), seek);
            let own = ran.seen.iter().filter(|(pad, _)| *pad == 1).map(|(_, seen)| seen);
            let from = own.clone().rev().position(|seen| *seen == Seen::Flush);
            let shown: Vec<_> = own.clone().skip(from.map_or(0, |at| own.count() - at)).collect();
            let shown: Vec<(u64, u64)> = shown
                .iter()
                .filter_map(|seen| match seen {
                    Seen::Frame(at, lasts) => Some((*at, lasts.expect("a length"))),
                    Seen::Flush => None,
                })
                .collect();
            assert_eq!(shown, want, "edit at {edit} pushed {pushed} {seek:?}");
        }
    }
}

/// An empty sample is the last before the target, so nothing is on screen and no caption
/// before it is looked for.
#[test]
fn a_seek_into_a_gap_between_captions_reads_one_head_and_shows_none() {
    let film = fragmented(2, Some(&WORDS), Listed::Sidx);
    let ran = film.seek(true, 47_000, SeekMode::Accurate);
    assert_eq!(ran.asked_below(film.at[23]), film.heads(2, &[44]));
    assert_eq!(ran.after_flush(1), [50 * S]);
}

/// Nothing is read before the key for a text track that is off, nor for the still of a Key seek.
#[test]
fn a_seek_with_the_text_off_or_to_a_still_looks_for_no_caption() {
    let film = fragmented(2, Some(&WORDS), Listed::Sidx);
    let off = film.seek(false, 40_500, SeekMode::Accurate);
    assert_eq!(off.after_flush(0).first(), Some(&(40 * S)));
    assert_eq!(off.asked_below(film.at[20]), []);
    let still = film.seek(true, 40_500, SeekMode::Key);
    assert_eq!(still.after_flush(0), [40 * S]);
    assert_eq!(still.asked_below(film.at[20]), []);
}

/// A movie without a text track is pushed as before, no range is asked.
#[test]
fn a_fragmented_movie_without_a_text_track_is_read_as_its_source_pushes_it() {
    let film = fragmented(2, None, Listed::Sidx);
    let ran = run_to(&film.file, Mp4Demux::resolved(film.reader()), false, None, None);
    assert_eq!(ran.after_flush(0).len(), PICTURES as usize);
    assert_eq!(ran.asked, []);
}

/// A text track switched on restarts at the key of the position. The heads before it are read
/// for its caption up, and every picture goes out once.
#[test]
fn a_text_track_of_a_fragmented_movie_switched_on_reads_its_caption_up() {
    let film = fragmented(2, Some(&WORDS), Listed::Sidx);
    let ran = run_to(&film.file, Mp4Demux::resolved(film.reader()), false, Some(40_500), None);
    assert_eq!(ran.restart, Some((film.at[20], Timestamp(40 * S))));
    let mut want = film.heads(2, &[38, 36, 34, 32, 30]);
    want.push((film.at[16] - 5, 5));
    assert_eq!(ran.asked_below(film.at[20]), want);
    assert_eq!(ran.after_flush(1), [30 * S, 50 * S]);
    let pictures: Vec<u64> = (0..u64::from(PICTURES)).map(|n| n * S).collect();
    assert_eq!(ran.after_flush(0), pictures);
}

/// A caption up for longer than the reach is not shown until the next, and the look for it ends
/// at the reach, or at sixteen heads where the fragments are short.
#[test]
fn a_look_for_a_caption_older_than_the_bound_ends_at_the_bound() {
    let long = [(0, 10, ""), (10, 45, "long"), (55, 5, "next")];
    let film = fragmented(2, Some(&long), Listed::Sidx);
    let ran = film.seek(true, 50_500, SeekMode::Accurate);
    let reach = [48, 46, 44, 42, 40, 38, 36, 34, 32, 30];
    assert_eq!(ran.asked_below(film.at[25]), film.heads(2, &reach));
    assert_eq!(ran.after_flush(1), [55 * S]);

    let film = fragmented(1, Some(&long), Listed::Sidx);
    let ran = film.seek(true, 30_500, SeekMode::Accurate);
    let sixteen: Vec<u32> = (14..30).rev().collect();
    assert_eq!(ran.asked_below(film.at[30]), film.heads(1, &sixteen));
    assert_eq!(ran.after_flush(1), [55 * S]);
}

/// The `mfra` names every fifth fragment. Those between are stepped to by the sizes of the
/// boxes, the caption in one of them is found.
#[test]
fn a_caption_in_a_fragment_no_index_names_is_found_from_the_one_named_before_it() {
    let film = fragmented(2, Some(&WORDS), Listed::Mfra(5));
    let ran = film.seek(true, 40_500, SeekMode::Accurate);
    let mut want = film.heads(2, &[30, 32, 34, 36, 38]);
    want.push((film.at[16] - 5, 5));
    assert_eq!(ran.asked_below(film.at[20]), want);
    assert_eq!(ran.after_flush(1), [30 * S, 50 * S]);
}

/// A caption that ended before the target is not shown, with no empty sample behind it either.
#[test]
fn a_caption_that_ended_before_the_target_is_neither_read_nor_shown() {
    let cues = [(10, 25, "before"), (34, 4, "ended"), (50, 4, "next")];
    let film = fragmented(2, Some(&cues), Listed::Sidx);
    let ran = film.seek(true, 40_500, SeekMode::Accurate);
    assert_eq!(ran.asked_below(film.at[20]), film.heads(2, &[38, 36, 34]));
    assert_eq!(ran.after_flush(1), [50 * S]);
}

/// A caption behind the target whose fragment lies before the key would not come in the walk.
#[test]
fn a_caption_stored_ahead_of_the_key_and_shown_behind_the_target_goes_out() {
    let cues = [(30, 11, "up"), (41, 9, "ahead"), (50, 4, "next")];
    let film = shaped(&Shape {
        every: 2,
        text: Some(&cues),
        listed: Listed::Sidx,
        texts: 1,
        ahead: 2,
        ..Shape::default()
    });
    let ran = film.seek(true, 40_500, SeekMode::Accurate);
    assert_eq!(ran.after_flush(1), [30 * S, 41 * S, 50 * S]);
}

/// A head wider than the first read is read once more, whole. One wider than the pool or
/// than 1 MiB ends the look, the seek goes on without the caption.
#[test]
fn a_head_wider_than_the_first_read_is_read_again_whole() {
    let cues = [(38, 10, "up"), (50, 4, "next")];
    let film = |pad| {
        shaped(&Shape {
            every: 2,
            text: Some(&cues),
            listed: Listed::Sidx,
            texts: 1,
            pad,
            ..Shape::default()
        })
    };
    let wide = film(40_000);
    let ran = wide.seek(true, 40_500, SeekMode::Accurate);
    let (key, moof) = (wide.at[20], wide.at[19]);
    let head = u32::from_be_bytes(wide.file[moof as usize..][..4].try_into().unwrap());
    assert_eq!(ran.asked_below(key), [(moof, HEAD), (moof, head + 16), (key - 4, 4)]);
    assert_eq!(ran.after_flush(1), [38 * S, 50 * S]);

    for (budget, pad) in [(64 << 10, 100_000), (4 << 20, 1 << 20)] {
        let wider = film(pad);
        let steps = [
            Do::Till(Some(5_000)),
            Do::On(1, 5_000),
            Do::Till(Some(7_000)),
            Do::Seek(40_500, SeekMode::Accurate),
            Do::Till(None),
        ];
        let demux = Mp4Demux::resolved(wider.reader());
        let ran = script_in(budget, &wider.file, demux, false, &steps);
        assert_eq!(ran.asked_below(wider.at[20]), wider.heads(2, &[38]));
        assert_eq!(ran.after_flush(1), [50 * S]);
    }
}

/// The `moov` holds the samples before the first fragment, the caption up is one of them.
#[test]
fn a_caption_the_moov_holds_is_found_behind_the_first_fragment() {
    let cues = [(0, 1, ""), (1, 11, "moov"), (12, 4, "next")];
    let film = shaped(&Shape {
        every: 4,
        text: Some(&cues),
        listed: Listed::Mfra(1),
        texts: 1,
        hybrid: true,
        ..Shape::default()
    });
    let ran = film.seek(true, 9_500, SeekMode::Accurate);
    let mut want = film.heads(4, &[4]);
    want.push((film.at[1] - 6, 6));
    assert_eq!(ran.asked_below(film.at[2]), want);
    assert_eq!(ran.after_flush(1), [S, 12 * S]);
}

/// The `moov` holds the caption up and the key both, so the walk from there on gives those behind
/// it and nothing is read twice.
#[test]
fn a_seek_into_the_samples_the_moov_holds_puts_no_caption_out_twice() {
    let cues = [(0, 1, ""), (1, 2, "up"), (3, 9, "behind"), (12, 4, "next")];
    let film = shaped(&Shape {
        every: 6,
        text: Some(&cues),
        listed: Listed::Mfra(1),
        texts: 1,
        hybrid: true,
        ..Shape::default()
    });
    let ran = film.seek(true, 2_500, SeekMode::Accurate);
    assert_eq!(ran.after_flush(1), [S, 3 * S, 12 * S]);
    let demux = Mp4Demux::resolved(film.reader());
    let pushed = run_to(&film.file, demux, true, None, None);
    assert_eq!((pushed.captions, ran.captions), (3, 0), "only a pushed run goes back for them");
}

/// The last caption a `moov` holds is up as long as its `stts` states, the fragments behind it
/// name the next one only later.
#[test]
fn the_last_caption_a_moov_holds_lasts_as_it_states() {
    let cues = [(0, 1, ""), (1, 2, "up"), (12, 4, "next")];
    let shape = Shape { every: 6, text: Some(&cues), texts: 1, hybrid: true, ..Shape::default() };
    let film = shaped(&shape);
    let mut reader = film.reader();
    reader.push_bytes(&film.file);
    let samples = std::iter::from_fn(|| reader.next_sample());
    let spans: Vec<_> =
        samples.filter(|sample| sample.track_index == 1).map(|sample| sample.span).collect();
    assert_eq!(spans, [Some(1000), Some(2000), Some(4000)]);
}

/// The head an open hands over leaves the `mdat` ahead of the `moov` out. A seek into the samples
/// the tables hold goes back for them, one past them goes to its fragment. The first sample may
/// lie further into the file than the `moov` is long.
#[test]
fn a_seek_reaches_the_samples_stored_ahead_of_a_moov() {
    for parted in [0, 4096] {
        let listed = Listed::Mfra(1);
        let film = shaped(&Shape { every: 4, listed, behind: true, parted, ..Shape::default() });
        let behind = &film.file[FTYP + 8 + parted + 4 * WIDE..];
        let moov = u32::from_be_bytes(behind[..4].try_into().unwrap()) as usize;
        let head = [&film.file[..FTYP], &behind[..moov]].concat();
        assert_eq!(head.len() < FTYP + 8 + parted, parted > 0);
        for (point, first, from) in [(0, 0, 0), (2_500, 2, 0), (9_500, 9, film.at[2])] {
            let point = point * 1_000_000;
            let mut reader = Mp4Reader::indexed(&head, &film.mfra).expect("resolves");
            let restart = reader.tables().restart(point, point, &|_| true);
            assert_eq!(restart.to_byte, from, "{parted}");
            reader.seek_stream(restart.to_byte, Some(point), point);
            reader.push_bytes(&film.file[from as usize..]);
            let stamps: Vec<i64> = std::iter::from_fn(|| reader.next_sample())
                .map(|sample| sample.pts / 1000)
                .collect();
            let want: Vec<i64> = (first..i64::from(PICTURES)).collect();
            assert_eq!(stamps, want, "{point} {parted}");
        }
    }
}

/// Nothing lists a fragment. Those walked while it played are looked through for a seek back.
#[test]
fn a_seek_back_in_a_movie_without_an_index_looks_through_the_fragments_walked() {
    let long = [(0, 8, ""), (8, 26, "long"), (34, 10, "two"), (44, 10, "next")];
    let film = fragmented(2, Some(&long), Listed::Nowhere);
    let back = |ms| {
        let demux = Mp4Demux::resolved(film.reader());
        run_to(&film.file, demux, false, Some(50_000), Some((ms, SeekMode::Accurate)))
    };
    let ran = back(40_500);
    let mut want = film.heads(2, &[38, 36, 34]);
    want.push((film.at[18] - 5, 5));
    assert_eq!(ran.asked_below(film.at[20]), want);
    assert_eq!(ran.after_flush(1), [34 * S, 44 * S]);
    let ran = back(32_500);
    let reach = [30, 28, 26, 24, 22, 20, 18, 16, 14, 12];
    assert_eq!(ran.asked_below(film.at[16]), film.heads(2, &reach), "older than the reach");
    assert_eq!(ran.after_flush(1), [34 * S, 44 * S]);
}

/// Another box parts a head from its data, past the end of the read that held the head. The look
/// goes on to the data and shows the caption up there.
#[test]
fn a_head_parted_from_its_data_is_followed_to_the_caption_up() {
    let cues = [(4, 4, "stale"), (8, 12, "up"), (20, 6, "next")];
    let shape = Shape { every: 2, text: Some(&cues), texts: 1, ..Shape::default() };
    let parted = shaped(&Shape { parted: 40_000, ..shape });
    let ran = parted.seek(true, 10_500, SeekMode::Accurate);
    assert_eq!(ran.after_flush(0).first(), Some(&(10 * S)));
    assert_eq!(ran.after_flush(1), [8 * S, 20 * S]);
    let asked = ran.asked_below(parted.at[5]);
    assert_eq!(asked[..1], parted.heads(2, &[8]), "no fragment before the caption's");
    assert_eq!(asked.len(), 3, "the head, its data's and the caption, {asked:?}");
}

/// A `moof` whose captions lie in the second `mdat` behind it, with its time and without.
#[test]
fn a_caption_in_an_mdat_of_its_own_is_found() {
    let cues = [(0, 4, "stale"), (4, 16, "up"), (20, 6, "next")];
    for timeless in [false, true] {
        let shape = Shape { every: 2, text: Some(&cues), texts: 1, ..Shape::default() };
        let ran = shaped(&Shape { apart: true, timeless, ..shape }).seek(
            true,
            10_500,
            SeekMode::Accurate,
        );
        assert_eq!(ran.after_flush(0).first(), Some(&(10 * S)), "timeless {timeless}");
        assert_eq!(ran.after_flush(1), [4 * S, 20 * S], "timeless {timeless}");
    }
}

/// Heads that state no time take it from the walk that came by them.
#[test]
fn a_seek_among_heads_without_a_time_shows_the_captions_at_theirs() {
    let cues = [(0, 4, "stale"), (4, 16, "up"), (20, 6, "next")];
    let shape = Shape { every: 2, text: Some(&cues), texts: 1, ..Shape::default() };
    let timeless = shaped(&Shape { timeless: true, ..shape });
    let ran = timeless.seek(true, 10_500, SeekMode::Accurate);
    assert_eq!(ran.after_flush(0).first(), Some(&(10 * S)));
    assert_eq!(ran.after_flush(1), [4 * S, 20 * S]);
}

/// A pushed source cannot look back for the caption up, and no list says where it lies. Without
/// decode times such a movie is read from its start.
#[test]
fn a_pushed_seek_among_heads_without_a_time_keeps_the_caption_up() {
    let cues = [(0, 4, "stale"), (4, 46, "up"), (50, 6, "next")];
    for listed in [Listed::Nowhere, Listed::Sidx] {
        let shape = Shape { every: 2, text: Some(&cues), listed, texts: 1, ..Shape::default() };
        let film = shaped(&Shape { timeless: true, ..shape });
        for seek in [Some((40_500, SeekMode::Accurate)), None] {
            let text_ms = if seek.is_some() { 5_000 } else { 40_500 };
            let demux = Mp4Demux::resolved(film.reader());
            let ran = run_to(&film.file, demux, true, Some(text_ms), seek);
            let shown = ran.after_flush(1);
            assert!(shown.ends_with(&[4 * S, 50 * S]), "{listed:?} {seek:?} {shown:?}");
            if seek.is_some() {
                assert_eq!(ran.after_flush(0).first(), Some(&(40 * S)), "{listed:?}");
            }
        }
    }
}

/// The captions of the whole movie lie in its first fragments, as MP4Box stores them. A second seek
/// restarts at none it walked past them.
#[test]
fn a_second_seek_among_heads_without_a_time_keeps_captions_stored_far_ahead() {
    let cues = [(0, 43, "first"), (43, 5, "ahead"), (48, 4, "last")];
    let film = shaped(&Shape {
        every: 2,
        text: Some(&cues),
        listed: Listed::Nowhere,
        texts: 1,
        ahead: 40,
        timeless: true,
        ..Shape::default()
    });
    let steps = [
        Do::Till(Some(1_000)),
        Do::On(1, 1_000),
        Do::Till(Some(3_000)),
        Do::Seek(16_500, SeekMode::Accurate),
        Do::Till(Some(20_000)),
        Do::Seek(34_500, SeekMode::Accurate),
        Do::Till(None),
    ];
    for pushed in [false, true] {
        let ran = script(&film.file, Mp4Demux::resolved(film.reader()), pushed, &steps);
        let shown = ran.after_flush(1);
        assert!(shown.ends_with(&[43 * S, 48 * S]), "pushed {pushed} {shown:?}");
        assert_eq!(ran.after_flush(0).first(), Some(&(34 * S)), "pushed {pushed}");
    }
}

/// A caption stored in a fragment no index names goes on from the times of the one named before it.
#[test]
fn a_seek_back_among_heads_without_a_time_finds_a_caption_between_two_it_knows() {
    for timeless in [false, true] {
        let shape = Shape {
            every: 2,
            text: Some(&WORDS),
            listed: Listed::Mfra(4),
            texts: 1,
            timeless,
            ..Shape::default()
        };
        let film = shaped(&shape);
        let demux = Mp4Demux::resolved(film.reader());
        let back = Some((40_500, SeekMode::Accurate));
        let ran = run_to(&film.file, demux, false, Some(50_000), back);
        assert_eq!(ran.after_flush(0).first(), Some(&(40 * S)), "timeless {timeless}");
        assert_eq!(ran.after_flush(1), [30 * S, 50 * S], "timeless {timeless}");
    }
}

/// A small box between a head and its data does not part them.
#[test]
fn a_box_between_a_head_and_its_data_is_stepped_over() {
    let shape = Shape { every: 2, text: Some(&WORDS), texts: 1, parted: 100, ..Shape::default() };
    let ran = shaped(&shape).seek(true, 40_500, SeekMode::Accurate);
    assert_eq!(ran.after_flush(1), [30 * S, 50 * S]);
}

/// The caption up is wider than the pool, the seek goes on without it.
#[test]
fn a_caption_wider_than_the_pool_is_left_out() {
    let wide = "x".repeat(65_535);
    let cues = [(38, 10, wide.as_str()), (50, 4, "next")];
    let film = fragmented(2, Some(&cues), Listed::Sidx);
    let ran = film.seek(true, 40_500, SeekMode::Accurate);
    assert_eq!(ran.asked_below(film.at[20]), film.heads(2, &[38]));
    assert_eq!(ran.after_flush(1), [50 * S]);
}

/// A cue lasts past the next one, two fragments in one stretch of the index. The later one is up.
#[test]
fn a_later_sample_takes_the_place_of_one_that_lasts_past_it() {
    let cues = [(32, 20, "long"), (36, 14, ""), (50, 4, "next")];
    let film = fragmented(2, Some(&cues), Listed::Mfra(5));
    let ran = film.seek(true, 40_500, SeekMode::Accurate);
    assert_eq!(ran.after_flush(1), [50 * S]);
}

/// The caption that spans the target starts 27 s before it, in a fragment within the reach.
#[test]
fn a_caption_that_started_before_the_reach_is_not_shown() {
    let cues = [(12, 38, "old"), (50, 4, "next")];
    let film = fragmented(10, Some(&cues), Listed::Sidx);
    let ran = film.seek(true, 39_500, SeekMode::Accurate);
    assert_eq!(ran.asked_below(film.at[3]), film.heads(10, &[20, 10]));
    assert_eq!(ran.after_flush(1), [50 * S]);
}

/// A text track stored far ahead of its pictures, a look puts out the first sixteen.
#[test]
fn a_look_puts_out_the_first_captions_of_a_track_stored_ahead() {
    let cues: Vec<(u32, u32, &str)> = (0..PICTURES).map(|at| (at, 1, "cue")).collect();
    let shape = Shape { every: 2, text: Some(&cues), texts: 1, ahead: 20, ..Shape::default() };
    let ran = shaped(&shape).seek(true, 30_500, SeekMode::Accurate);
    let want: Vec<u64> = (30..46).chain(50..60).map(|at| at * S).collect();
    assert_eq!(ran.after_flush(1), want);
}

/// A seek that comes while a look is out ends it, the second seek gets its own.
#[test]
fn a_seek_on_top_of_a_look_starts_over() {
    let film = fragmented(2, Some(&WORDS), Listed::Sidx);
    let steps = [
        Do::Till(Some(5_000)),
        Do::On(1, 5_000),
        Do::Till(Some(7_000)),
        Do::Seek(40_500, SeekMode::Accurate),
        Do::Asked(2),
        Do::Seek(52_500, SeekMode::Accurate),
        Do::Till(None),
    ];
    let ran = script(&film.file, Mp4Demux::resolved(film.reader()), false, &steps);
    let mut want = film.heads(2, &[50]);
    want.push((film.at[26] - 7, 7));
    assert_eq!(ran.asked_below(film.at[26]), want);
    assert_eq!(ran.after_flush(1), [50 * S]);
}

/// The second text track is switched on while the first shows a caption, which goes out once.
/// Switched to while the look of the first is out, the second gets its own, as does the first
/// switched off and on.
#[test]
fn a_track_switched_on_beside_another_looks_for_its_own_caption_alone() {
    let shape = Shape { every: 2, text: Some(&WORDS), texts: 2, ..Shape::default() };
    let film = shaped(&shape);
    let play = |steps: &[Do]| script(&film.file, Mp4Demux::resolved(film.reader()), false, steps);
    let both = play(&[
        Do::Till(Some(5_000)),
        Do::On(1, 5_000),
        Do::Till(Some(40_500)),
        Do::On(2, 40_500),
        Do::Till(None),
    ]);
    assert_eq!(both.after_flush(1), [2 * S, 30 * S, 50 * S]);
    assert_eq!(both.after_flush(2), [30 * S, 50 * S]);

    let mut want = film.heads(2, &[38, 36, 34, 32, 30]);
    want.push((film.at[16] - 5, 5));
    // at each read of the look, the last is its caption
    for (asked, track) in (1..=6).flat_map(|asked| [(asked, 1), (asked, 2)]) {
        let switched = play(&[
            Do::Till(Some(5_000)),
            Do::On(1, 5_000),
            Do::Till(Some(7_000)),
            Do::Seek(40_500, SeekMode::Accurate),
            Do::Asked(asked),
            Do::Off(1),
            Do::On(track, 40_500),
            Do::Till(None),
        ]);
        let mut want = want.clone();
        want[5].0 -= if track == 1 { 5 } else { 0 };
        assert_eq!(switched.asked_below(film.at[20]), want, "{asked} asked, on {track}");
        assert_eq!(switched.after_flush(track as usize), [30 * S, 50 * S]);
        assert_eq!(switched.after_flush(3 - track as usize), []);
    }
}

/// A `trak` of `stbl`, `handler` stated where given, `ms` long.
fn trak_of(id: u32, handler: Option<&[u8; 4]>, dims: [u32; 2], ms: u32, stbl: &[u8]) -> Vec<u8> {
    let mut mdhd = vec![0u8; 8];
    mdhd.extend(be32(&[1000, ms, 0x55c4_0000]));
    let mut mdia = full(b"mdhd", &mdhd);
    if let Some(h) = handler {
        let mut hdlr = vec![0u8; 4];
        hdlr.extend_from_slice(h);
        hdlr.extend([0u8; 13]);
        mdia.extend(full(b"hdlr", &hdlr));
    }
    mdia.extend(boxed(b"minf", &boxed(b"stbl", stbl)));
    let mut tkhd = vec![0u8; 8];
    tkhd.extend(be32(&[id, 0, ms]));
    tkhd.extend([0u8; 52]);
    tkhd.extend(be32(&[dims[0] << 16, dims[1] << 16]));
    boxed(b"trak", &[full(b"tkhd", &tkhd), boxed(b"mdia", &mdia)].concat())
}

/// Four keyframes a second beside a `tx3g` track of a cue, `empties` empty samples a
/// millisecond each and a last cue, in one chunk. An empty sample costs the file no octet.
fn crowded(empties: u32) -> Vec<u8> {
    let mut vp09 = vec![0u8; 78];
    vp09[7] = 1;
    vp09[24..28].copy_from_slice(&[0, 64, 0, 48]);
    let mut entry = vec![0, 0, 0, 0, 0, 0, 0, 1];
    entry.extend([0u8; 30]);
    entry.extend(boxed(b"ftab", &[0, 1, 0, 1, 5, b'A', b'r', b'i', b'a', b'l']));
    let (cue, last) = (tx3g("first"), tx3g("last"));
    let text_ms = 2_000 + empties;
    let build = |video_at: u32| {
        let text_at = video_at + 4 * 16;
        let video = [
            full(b"stsd", &[&be32(&[1])[..], &boxed(b"vp09", &vp09)].concat()),
            full(b"stts", &be32(&[1, 4, 1000])),
            full(b"stsz", &be32(&[16, 4])),
            full(b"stsc", &be32(&[1, 1, 4, 1])),
            full(b"stco", &be32(&[1, video_at])),
        ]
        .concat();
        let mut stsz = be32(&[0, empties + 2, cue.len() as u32]);
        stsz.resize(stsz.len() + 4 * empties as usize, 0);
        stsz.extend(be32(&[last.len() as u32]));
        let text = [
            full(b"stsd", &[&be32(&[1])[..], &boxed(b"tx3g", &entry)].concat()),
            full(b"stts", &be32(&[3, 1, 1000, empties, 1, 1, 1000])),
            full(b"stsz", &stsz),
            full(b"stsc", &be32(&[1, 1, empties + 2, 1])),
            full(b"stco", &be32(&[1, text_at])),
        ]
        .concat();
        let mut mvhd = vec![0u8; 8];
        mvhd.extend(be32(&[1000, text_ms]));
        mvhd.extend([0u8; 80]);
        let moov = [
            full(b"mvhd", &mvhd),
            trak_of(1, None, [64, 48], 4_000, &video),
            trak_of(2, Some(b"text"), [0, 0], text_ms, &text),
        ]
        .concat();
        [boxed(b"ftyp", b"isom\0\0\0\0isom"), boxed(b"moov", &moov)].concat()
    };
    let video_at = build(0).len() as u32 + 8;
    let data = [vec![b'V'; 4 * 16], cue.clone(), last.clone()].concat();
    [build(video_at), boxed(b"mdat", &data)].concat()
}

/// Empty text samples cost the file nothing, so the captions an index names are held to
/// `MAX_CAPTIONS`. A track up to it keeps every caption, one past it goes uncued and restarts
/// the reach back.
#[test]
fn captions_of_empty_text_samples_are_held_to_a_count() {
    // at most 8 MiB of captions unbounded, a few more for the tables
    let full_track = crowded(MAX_CAPTIONS as u32 - 2);
    let index = Mp4Reader::new(&full_track).expect("resolves").tables().seek_index(&|_| true);
    assert_eq!(index.captions.len(), MAX_CAPTIONS, "every text sample");
    assert!(index.uncued.is_empty());
    let (first, last) = (index.captions[0], index.captions[MAX_CAPTIONS - 1]);
    assert_eq!((first.stream, first.time_ns, first.end_ns), (1, 0, 1_000 * MS));
    let last_ns = (1_000 + MAX_CAPTIONS as u64 - 2) * MS;
    assert_eq!((last.time_ns, last.end_ns), (last_ns, last_ns + 20_000 * MS));
    assert!(index.captions.windows(2).all(|w| w[0].end_ns == w[1].time_ns));
    let over = crowded(MAX_CAPTIONS as u32 - 1);
    let index = Mp4Reader::new(&over).expect("resolves").tables().seek_index(&|_| true);
    assert_eq!(index.captions.len(), 0, "a track past the count names none");
    assert_eq!(index.uncued, [1]);
    let pushed = run(&over, true, None, None);
    assert_eq!((pushed.captions, pushed.uncued), (0, vec![1]), "the text stream goes uncued");
    let pulled = play(&over, None, None);
    assert_eq!((pulled.captions, pulled.uncued), (0, vec![]), "a pulled run reads it aside");
}

fn seek_with_text_on() -> [Do; 5] {
    [
        Do::Till(Some(5_000)),
        Do::On(1, 5_000),
        Do::Till(Some(7_000)),
        Do::Seek(40_500, SeekMode::Accurate),
        Do::Till(None),
    ]
}

/// The caption up fits the pool's bytes and no buffer class of it. The seek goes on without it.
#[test]
fn a_caption_no_pooled_buffer_serves_does_not_hang_the_seek() {
    for (budget, len) in [(64 << 20, 15 << 20), (64 << 20, 17 << 20)] {
        let wide = "x".repeat(len);
        let film = fragmented(2, Some(&[(38, 10, &wide), (50, 4, "next")]), Listed::Sidx);
        let demux = Mp4Demux::resolved(film.reader());
        let ran = script_in(budget, &film.file, demux, false, &seek_with_text_on());
        let (pictures, text) = (ran.after_flush(0).len(), ran.after_flush(1));
        assert_eq!(
            (pictures, text.last()),
            (20, Some(&(50 * S))),
            "budget {budget}, caption {len}"
        );
    }
}

/// A head of two runs of the text track costs the look about the same whichever is stored first.
#[test]
fn a_hostile_head_is_looked_through_in_a_time_that_grows_with_its_samples() {
    let count = 60_000u32;
    let [ordered, hostile] = [[30_000, 41_000], [41_000, 30_000]].map(|[first, second]| {
        let film = fragmented(2, Some(&WORDS), Listed::Nowhere);
        let traf = |at: u32, data: u32| {
            let tfhd = boxed(b"tfhd", &[&[0, 2, 0, 0x18][..], &be32(&[2, 0, 3])].concat());
            let trun = boxed(b"trun", &[&[0, 0, 0, 1][..], &be32(&[count, data])].concat());
            boxed(b"traf", &[tfhd, full(b"tfdt", &be32(&[at])), trun].concat())
        };
        let moof = |head: u32| {
            boxed(b"moof", &[traf(first, head), traf(second, head + 3 * count)].concat())
        };
        let moof = moof(moof(0).len() as u32 + 8);
        let hostile = [moof, boxed(b"mdat", &vec![0; 6 * count as usize])].concat();
        let key = film.at[20] as usize;
        let file = [&film.file[..key], &hostile, &film.file[key..]].concat();
        let mut rows = be32(&[1, 0, film.at.len() as u32]);
        for (n, at) in film.at.iter().enumerate() {
            let past = if n >= 20 { hostile.len() as u32 } else { 0 };
            rows.extend(be32(&[n as u32 * 2_000, *at as u32 + past]));
            rows.extend([1, 1, 1]);
        }
        let tfra = full(b"tfra", &rows);
        let mfro = full(b"mfro", &be32(&[tfra.len() as u32 + 24]));
        let mfra = boxed(b"mfra", &[tfra, mfro].concat());
        let reader = Mp4Reader::indexed(&file, &mfra).expect("resolves");
        let from = std::time::Instant::now();
        let ran = script(&file, Mp4Demux::resolved(reader), false, &seek_with_text_on());
        assert_eq!(ran.after_flush(0).len(), 20);
        from.elapsed()
    });
    // The square of the samples takes ten seconds and more.
    let most = 10 * ordered + Duration::from_secs(1);
    assert!(hostile < most, "{hostile:?} against {ordered:?}");
}

/// A text track stored ahead of every picture, switched on while a pushed video plays, still
/// shows the caption up and the one behind it, as a seek there does.
#[test]
fn a_pushed_text_track_stored_ahead_of_every_picture_shows_its_captions_when_switched_on() {
    let file = film(true);
    let ran = run(&file, true, Some(40_500), None);
    let shown = ran.after_flush(1);
    assert!(shown.ends_with(&[30 * S, 50 * S]), "{shown:?}, restart {:?}", ran.restart);
}

static TWO: [PadDesc; 2] =
    [PadDesc { name: "video", offers: &ANY }, PadDesc { name: "text", offers: &ANY }];
static JOINED: ElementDesc = desc("joined", &TWO, &[]);

/// Holds each caption until a picture at or past it came, as a muxer or an overlay does.
struct Joined {
    cues: Vec<profluens_core::buffer::Buffer>,
    out: Log,
}

impl Element for Joined {
    fn desc(&self) -> &'static ElementDesc {
        &JOINED
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(cue) = ctx.pop_input_on(SinkPad(1)) {
            if cue.pts.is_some() {
                self.cues.push(cue);
            }
        }
        while let Some(picture) = ctx.pop_input_on(SinkPad(0)) {
            let Some(pts) = picture.pts.nanos() else { continue };
            let mut out = self.out.lock().unwrap();
            for cue in self.cues.extract_if(.., |cue| cue.pts.nanos().unwrap() <= pts) {
                out.push((1, Seen::Frame(cue.pts.nanos().unwrap(), None)));
            }
            out.push((0, Seen::Frame(pts, None)));
        }
        Ok(Flow::Ok)
    }

    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if matches!(event, Event::FlushStart) {
            self.cues.clear();
            self.out.lock().unwrap().extend([(0, Seen::Flush), (1, Seen::Flush)]);
        }
        Ok(())
    }
}

/// Seeks to `seek_ms` behind the first picture, both tracks into a [`Joined`] beside a demuxer
/// pool of `slots`. The pictures and captions behind the seek.
fn joined(film: &Fragmented, slots: u32, pushed: bool, seek_ms: u64) -> (usize, usize) {
    let clock = MockClock::new();
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let mut p = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
    let asked: Asked = Arc::default();
    let src = p.add(MemSrc { file: Arc::from(&film.file[..]), asked, offer: !pushed, at: 0 });
    let demux = p.add(Mp4Demux::resolved(film.reader()));
    p.set_element_pool_bytes(demux, 64 << 10, slots, 32 << 20);
    p.link(src.src(OUT), demux.sink(Mp4Demux::IN)).unwrap();
    let pads = p.preroll().unwrap().srcs;
    let out: Log = Arc::default();
    let sink = p.add(Joined { cues: Vec::new(), out: Arc::clone(&out) });
    for (at, pad) in pads.iter().enumerate() {
        p.link(pad.element.src(pad.pad), sink.sink(SinkPad(at as u32))).unwrap();
    }
    let control = p.control();
    let mut run: Stepped = p.step(Arc::clone(&shared)).unwrap();
    let mut seek = Some(seek_ms);
    for _ in 0..1_000_000u64 {
        if !out.lock().unwrap().is_empty()
            && let Some(ms) = seek.take()
        {
            control.seek(Timestamp(ms * MS), SeekMode::Accurate).unwrap();
        }
        run.service();
        let Some(g) = (0..run.groups()).find(|g| run.ready(*g)) else {
            let Some(to) = run.next_deadline() else { break };
            clock.advance(Timestamp(to.0.saturating_sub(clock.now().0).max(1)));
            continue;
        };
        run.pass(g).expect("a pass");
    }
    let seen = out.lock().unwrap();
    let from = seen.iter().rposition(|(_, s)| *s == Seen::Flush).map_or(0, |at| at + 1);
    let of = |pad: usize| seen[from..].iter().filter(|(at, _)| *at == pad).count();
    (of(0), of(1))
}

/// The looks put out the captions stored ahead, the consumer holds them until their pictures. On
/// 12 slots a pushed run plays to the end.
#[test]
fn a_look_that_finds_no_slot_does_not_hang_the_seek() {
    let cues: Vec<(u32, u32, &str)> = (0..PICTURES).map(|at| (at, 1, "cue")).collect();
    let shape = Shape { every: 2, text: Some(&cues), texts: 1, ahead: 20, ..Shape::default() };
    let film = shaped(&shape);
    assert_eq!(joined(&film, 12, true, 30_500).0, 30, "pushed");
    assert_eq!(joined(&film, 12, false, 30_500).0, 30, "pulled");
}

/// The heads are some 200 bytes, the pool serves no buffer of 32 KiB.
#[test]
fn a_look_on_a_pool_smaller_than_its_first_read_finds_the_caption() {
    let film = fragmented(2, Some(&WORDS), Listed::Sidx);
    let demux = Mp4Demux::resolved(film.reader());
    let ran = script_in(24 << 10, &film.file, demux, false, &seek_with_text_on());
    assert_eq!(ran.after_flush(1), [30 * S, 50 * S]);
}
