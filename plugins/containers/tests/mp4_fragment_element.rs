//! Fragments stored in odd ways and sources that come short, through `Mp4Demux`, its file pulled in
//! ranges or pushed (ISO/IEC 14496-12 8.8).

#![cfg(feature = "mp4_demux")]
// Test fixtures and a test rig, not an element.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use profluens_containers::mp4::frag::{self, TailAt};
use profluens_containers::mp4::{Limits, Mp4Demux, Mp4Reader, Tables};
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
use profluens_core::log::DebugSpec;
use profluens_core::pipeline::{Pipeline, SeekMode};
use profluens_core::pull::Ask;
use profluens_core::sched::Outcome;
use profluens_core::time::Timestamp;

const MS: u64 = 1_000_000;
const SYNC: u32 = 0x0200_0000;
const DELTA: u32 = 0x0101_0000;
/// The tracks of [`head`] by their ID, one the `moov` loses where asked to.
const VIDEO: u32 = 1;
const SOUND: u32 = 2;
const TEXT: u32 = 3;
const LOST: u32 = 4;
const PICTURE: usize = 1500;
/// The ms a fragment lasts and those a picture does.
const LASTS: u32 = 400;
const SHOWN: u32 = 100;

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

/// Fifty samples in no chunk where it is `broken`.
fn trak(id: u32, handler: &[u8; 4], entries: &[Vec<u8>], broken: bool) -> Vec<u8> {
    let tkhd = [be32(&[0, 0, id, 0, 0]), vec![0u8; 60]].concat();
    let mdhd = be32(&[0, 0, 1000, 0, 0x55c4_0000]);
    let hdlr = [&[0u8; 4][..], handler, &[0u8; 13]].concat();
    let rows = u32::from(broken);
    let of = |values: &[u32], width: usize| be32(&values[..1 + width * rows as usize]);
    let stbl = [
        full(b"stsd", &[be32(&[entries.len() as u32]), entries.concat()].concat()),
        full(b"stts", &of(&[rows, 50, 100], 2)),
        full(b"stsz", &be32(&[4, 50 * rows])),
        full(b"stsc", &of(&[rows, 1, 50, 1], 3)),
        full(b"stco", &be32(&[0])),
    ];
    let minf = boxed(b"minf", &boxed(b"stbl", &stbl.concat()));
    let mdia = boxed(b"mdia", &[full(b"mdhd", &mdhd), full(b"hdlr", &hdlr), minf].concat());
    boxed(b"trak", &[full(b"tkhd", &tkhd), mdia].concat())
}

fn vp09(width: u8) -> Vec<u8> {
    let mut entry = vec![0u8; 78];
    entry[7] = 1;
    entry[24..28].copy_from_slice(&[0, width, 0, 48]);
    boxed(b"vp09", &entry)
}

fn head(lost: bool) -> Vec<u8> {
    head_of(lost, *b"tx3g")
}

/// Pictures, PCM at 1 kHz and captions of two entries, the second of `other`. `lost` is a track
/// ahead of them whose tables do not hold together.
fn head_of(lost: bool, other: [u8; 4]) -> Vec<u8> {
    let mut sowt = vec![0u8; 28];
    (sowt[7], sowt[17], sowt[19]) = (1, 1, 16);
    sowt[24..26].copy_from_slice(&1000u16.to_be_bytes());
    let text = |kind| boxed(kind, &[&[0, 0, 0, 0, 0, 0, 0, 1][..], &[0u8; 30]].concat());
    let trex = |id: u32, ticks: u32, size: u32| full(b"trex", &be32(&[id, 1, ticks, size, SYNC]));
    let mut mvex =
        [trex(VIDEO, SHOWN, PICTURE as u32), trex(SOUND, 1, 2), trex(TEXT, 100, 0)].concat();
    let mut traks = Vec::new();
    if lost {
        traks.extend(trak(LOST, b"vide", &[vp09(32)], true));
        mvex.extend(trex(LOST, 100, 4));
    }
    traks.extend(trak(VIDEO, b"vide", &[vp09(64)], false));
    traks.extend(trak(SOUND, b"soun", &[boxed(b"sowt", &sowt)], false));
    traks.extend(trak(TEXT, b"text", &[text(b"tx3g"), text(&other)], false));
    let mvhd = full(b"mvhd", &[be32(&[0, 0, 1000, 0]), vec![0u8; 80]].concat());
    let moov = [mvhd, traks, boxed(b"mvex", &mvex)].concat();
    [boxed(b"ftyp", b"isom\0\0\0\0isom"), boxed(b"moov", &moov)].concat()
}

/// A run of samples of a track, of the ticks, the flags and the octets of each.
#[derive(Clone)]
struct Run {
    track: u32,
    /// When the first is decoded, None for none stated.
    time: Option<u32>,
    entry: Option<u32>,
    rows: Vec<(u32, u32, Vec<u8>)>,
    /// Added to where its data is said to lie.
    off: i32,
}

/// Where a fragment stores its data.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Laid {
    Behind,
    /// Ahead of the `moof`, as QuickTime records.
    Ahead,
    /// Each run in an `mdat` of its own.
    Apart,
    /// Those ahead of the `moof`.
    ApartAhead,
}

fn stored(runs: &[Run], laid: Laid) -> Vec<u8> {
    let data: Vec<Vec<u8>> = runs
        .iter()
        .map(|run| run.rows.iter().flat_map(|row| row.2.iter().copied()).collect())
        .collect();
    let gap = if matches!(laid, Laid::Apart | Laid::ApartAhead) { 8 } else { 0 };
    let made = |mut from: i32| {
        let mut body = full(b"mfhd", &be32(&[1]));
        for (run, data) in runs.iter().zip(&data) {
            let mut tfhd = be32(&[0x0002_0000 | run.entry.map_or(0, |_| 2), run.track]);
            run.entry.iter().for_each(|entry| tfhd.extend(be32(&[*entry])));
            let mut traf = boxed(b"tfhd", &tfhd);
            run.time.iter().for_each(|time| traf.extend(full(b"tfdt", &be32(&[*time]))));
            let mut trun = be32(&[0x0701, run.rows.len() as u32, (from + run.off) as u32]);
            for (ticks, flags, octets) in &run.rows {
                trun.extend(be32(&[*ticks, octets.len() as u32, *flags]));
            }
            traf.extend(boxed(b"trun", &trun));
            body.extend(boxed(b"traf", &traf));
            from += data.len() as i32 + gap;
        }
        boxed(b"moof", &body)
    };
    let behind = made(0).len() as i32 + 8;
    match laid {
        Laid::Behind => [made(behind), boxed(b"mdat", &data.concat())].concat(),
        Laid::Ahead => {
            let data = data.concat();
            [boxed(b"mdat", &data), made(-(data.len() as i32))].concat()
        }
        Laid::Apart => {
            let boxes: Vec<u8> = data.iter().flat_map(|data| boxed(b"mdat", data)).collect();
            [made(behind), boxes].concat()
        }
        Laid::ApartAhead => {
            let boxes: Vec<u8> = data.iter().flat_map(|data| boxed(b"mdat", data)).collect();
            [&boxes[..], &made(8 - boxes.len() as i32)].concat()
        }
    }
}

/// Four pictures, their sound, and a caption in every third fragment that lasts into the next.
fn runs(n: u32) -> Vec<Run> {
    let at = n * LASTS;
    let picture = |k: u32| {
        let mut octets = vec![b'V'; PICTURE];
        octets[..4].copy_from_slice(&(n * 4 + k).to_be_bytes());
        (SHOWN, if k == 0 { SYNC } else { DELTA }, octets)
    };
    let sound = |tick: u32| (1, SYNC, ((at + tick) as u16).to_le_bytes().to_vec());
    let run = |track, rows| Run { track, time: Some(at), entry: None, rows, off: 0 };
    let mut runs = vec![
        run(VIDEO, (0..4).map(picture).collect()),
        run(SOUND, (0..LASTS).map(sound).collect()),
    ];
    if n.is_multiple_of(3) {
        let text = format!("caption {n:02}");
        let cue = [&(text.len() as u16).to_be_bytes()[..], text.as_bytes()].concat();
        runs.push(run(TEXT, vec![(LASTS + 200, SYNC, cue)]));
    }
    runs
}

/// The parts of a file, a fragment each with the ms it starts at, or something else.
type Parts = Vec<(Option<u32>, Vec<u8>)>;

const FRAGMENTS: u32 = 24;

fn even(laid: Laid) -> Parts {
    let of = |n: u32| {
        let mut own = runs(n);
        // the caption lies in the first of several, a look back keeps more than the last
        if laid == Laid::ApartAhead {
            own.reverse();
        }
        (Some(n * LASTS), stored(&own, laid))
    };
    (0..FRAGMENTS).map(of).collect()
}

/// `parts` behind `head`, listed in an `mfra` where `listed`.
fn file_of(head: &[u8], parts: &Parts, listed: bool) -> Vec<u8> {
    let mut file = head.to_vec();
    let mut rows = Vec::new();
    for (time, part) in parts {
        let moof = part.windows(4).position(|kind| kind == b"moof").map_or(0, |kind| kind - 4);
        rows.extend(time.map(|time| [time, (file.len() + moof) as u32]));
        file.extend_from_slice(part);
    }
    if listed {
        let tables: Vec<u8> = [VIDEO, SOUND]
            .into_iter()
            .flat_map(|id| {
                let mut tfra = be32(&[id, 0, rows.len() as u32]);
                rows.iter().for_each(|row| tfra.extend([&be32(row)[..], &[1, 1, 1]].concat()));
                full(b"tfra", &tfra)
            })
            .collect();
        let mfro = full(b"mfro", &be32(&[tables.len() as u32 + 24]));
        file.extend(boxed(b"mfra", &[tables, mfro].concat()));
    }
    file
}

/// A buffer that went out behind the last flush.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Row {
    pad: u32,
    pts: u64,
    dts: Option<u64>,
    lasts: Option<u64>,
    flags: BufferFlags,
    data: Vec<u8>,
}

impl Row {
    fn end(&self) -> u64 {
        self.pts + self.lasts.unwrap_or(0)
    }
}

/// What the source does with its file beside reading it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Fault {
    None,
    /// The file is this long from the first read on.
    Cut(usize),
    /// It is this long until the seek, whole from there on.
    Grows(usize),
    /// Every so many ranges one is served last and in reverse.
    Late,
    /// Every range is served with no octet from this byte on.
    Empty(usize),
    /// The read at this byte is served by half.
    Short(u64),
}

struct Source {
    file: Arc<[u8]>,
    offer: bool,
    at: usize,
    fault: Fault,
    held: Vec<Ask>,
    asks: Arc<Mutex<Vec<(u64, u32)>>>,
    came: Arc<AtomicUsize>,
}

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

impl Source {
    fn len(&self) -> usize {
        match self.fault {
            Fault::Cut(len) | Fault::Grows(len) | Fault::Empty(len) => len.min(self.file.len()),
            Fault::None | Fault::Late | Fault::Short(_) => self.file.len(),
        }
    }
}

impl Element for Source {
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
        let len = self.len();
        if !ctx.pulled(OUT) {
            if self.at >= len {
                return Ok(Flow::Eos);
            }
            let len = len.min(self.came.load(Relaxed));
            if self.at >= len {
                ctx.wake_within(Duration::from_millis(1));
                return Ok(Flow::Ok);
            }
            let Some(mut buf) = ctx.try_alloc() else { return Ok(Flow::Ok) };
            let n = buf.memory.capacity().min(len - self.at);
            buf.memory.as_mut_full()[..n].copy_from_slice(&self.file[self.at..self.at + n]);
            buf.memory.set_len(n);
            ctx.out(OUT).push(buf);
            self.at += n;
            return Ok(Flow::Ok);
        }
        while let Some(ask) = ctx.next_ask(OUT) {
            self.asks.lock().unwrap().push((ask.offset, ask.len));
            self.held.push(ask);
        }
        if self.fault == Fault::Late {
            self.held.reverse();
        }
        for Ask { offset, len: want, tag, mut buf } in self.held.drain(..) {
            let from = (offset as usize).min(len);
            let to = match self.fault {
                Fault::Empty(len) if from + want as usize > len => from,
                Fault::Short(at) if at == offset => from + want as usize / 2,
                _ => (from + want as usize).min(len),
            };
            buf.memory.as_mut_full()[..to - from].copy_from_slice(&self.file[from..to]);
            buf.memory.set_len(to - from);
            ctx.serve(OUT, tag, buf);
        }
        Ok(if ctx.asks_over(OUT) { Flow::Eos } else { Flow::Ok })
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if let (Event::FlushStart, Some(target)) = (event, ctx.seek_target()) {
            self.at = target.to_byte as usize;
            self.held.clear();
            if matches!(self.fault, Fault::Grows(_)) {
                self.fault = Fault::None;
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct Seen {
    rows: Vec<Row>,
    flushes: u32,
}

struct Sink {
    pad: u32,
    seen: Arc<Mutex<Seen>>,
}

impl Element for Sink {
    fn desc(&self) -> &'static ElementDesc {
        &SINK
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(buf) = inputs.pop() {
            if !buf.flags.contains(BufferFlags::HEADER) {
                self.seen.lock().unwrap().rows.push(Row {
                    pad: self.pad,
                    pts: buf.pts.nanos().expect("a stamp"),
                    dts: buf.dts.nanos(),
                    lasts: buf.duration.nanos(),
                    flags: buf.flags,
                    data: buf.memory.data().to_vec(),
                });
            }
        }
        Ok(Flow::Ok)
    }

    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if matches!(event, Event::FlushStart) {
            let mut seen = self.seen.lock().unwrap();
            seen.rows.retain(|row| row.pad != self.pad);
            seen.flushes += 1;
        }
        Ok(())
    }
}

/// The tables as an open reads them, off the head and the tail.
fn tables(file: &[u8], head: &[u8]) -> Tables {
    let len = file.len() as u64;
    let mut at = TailAt::new(len, frag::sidx_chain(head));
    let tail = profluens_core::fetch::drive_slice(&mut at, file).unwrap();
    let mut tables = Tables::resolve(head, &tail.mfra, Limits::default()).expect("resolves");
    tables.last_fragment(&tail.moof);
    tables.sidx_chain(&tail, len);
    tables
}

struct Played {
    /// What each pad put out behind the last flush.
    pads: [Vec<Row>; 3],
    /// What the bus said, a failure last.
    said: Vec<String>,
    failed: bool,
    asks: Vec<(u64, u32)>,
    flushes: u32,
}

/// A source of a file, the demuxer and a sink on each of its three pads.
struct Rig {
    pipeline: Pipeline,
    clock: MockClock,
    seen: Arc<Mutex<Seen>>,
    asks: Arc<Mutex<Vec<(u64, u32)>>>,
    /// The source has the file up to here.
    came: Arc<AtomicUsize>,
}

fn rig(file: &[u8], head: &[u8], pulled: bool, fault: Fault) -> Rig {
    let reader = Mp4Reader::shared(Arc::new(tables(file, head)));
    let clock = MockClock::new();
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let mut p = Pipeline::with(DebugSpec::parse("warn"), false, shared);
    p.set_select_all(false);
    let (asks, came) = (Arc::default(), Arc::new(AtomicUsize::new(usize::MAX)));
    let src = p.add(Source {
        file: Arc::from(file),
        offer: pulled,
        at: 0,
        fault,
        held: Vec::new(),
        asks: Arc::clone(&asks),
        came: Arc::clone(&came),
    });
    let demux = p.add(Mp4Demux::resolved(reader));
    // small, so the read is far from the end when the seek comes
    p.set_element_pool_bytes(src, 4 << 10, 4, 16 << 10);
    p.set_element_pool_bytes(demux, 8 << 10, 16, 64 << 10);
    p.link(src.src(OUT), demux.sink(Mp4Demux::IN)).unwrap();
    p.preroll().unwrap();
    let seen: Arc<Mutex<Seen>> = Arc::default();
    for n in 0..3 {
        let pad = p.select(demux, n).unwrap();
        let sink = p.add(Sink { pad: n, seen: Arc::clone(&seen) });
        p.link(demux.src(pad), sink.sink(SinkPad(0))).unwrap();
    }
    Rig { pipeline: p, clock, seen, asks, came }
}

/// Plays `file` to its end, with a seek to `seek` once so many pictures went out.
fn play(
    file: &[u8],
    head: &[u8],
    pulled: bool,
    fault: Fault,
    seek: Option<(usize, u64)>,
) -> Played {
    let Rig { pipeline: mut p, clock, seen, asks, .. } = rig(file, head, pulled, fault);
    let mut run = p.step(Arc::new(clock.clone())).unwrap();
    let (mut sought, mut passes, mut failed) = (false, 0u64, false);
    loop {
        if let Some((after, ms)) = seek.filter(|_| !sought) {
            let out = seen.lock().unwrap().rows.iter().filter(|row| row.pad == 0).count();
            if out > after {
                sought = true;
                p.control().seek(Timestamp(ms * MS), SeekMode::Accurate).unwrap();
            }
        }
        run.service();
        let Some(group) = (0..run.groups()).find(|group| run.ready(*group)) else {
            let Some(to) = run.next_deadline() else { break };
            if to > clock.now() {
                clock.advance(Timestamp(to.0 - clock.now().0));
            }
            continue;
        };
        passes += 1;
        assert!(passes < 200_000, "the run spins");
        if run.pass(group).is_err() {
            failed = true;
            break;
        }
    }
    let ended = (0..run.groups()).all(|group| matches!(run.outcome(group), Some(Outcome::Exit)));
    assert!(failed || ended, "the run hangs behind {passes} passes");
    let _ = run.finish();
    let mut said = Vec::new();
    while let Some(message) = p.bus().try_recv() {
        if let BusMessage::Error { error, .. } | BusMessage::Warning { error, .. } = message {
            let error = error.to_string();
            said.extend((!error.starts_with("format announcement")).then_some(error));
        }
    }
    drop(p);
    let seen = std::mem::take(&mut *seen.lock().unwrap());
    let pads =
        [0, 1, 2].map(|pad| seen.rows.iter().filter(|row| row.pad == pad).cloned().collect());
    let asks = std::mem::take(&mut *asks.lock().unwrap());
    Played { pads, said, failed, asks, flushes: seen.flushes }
}

/// A film of [`FRAGMENTS`] with something odd in it.
struct Odd {
    name: &'static str,
    /// Every sample is there at the time its fragment is listed at.
    whole: bool,
    head: Vec<u8>,
    parts: Parts,
}

impl Odd {
    fn damaged(self) -> Odd {
        Odd { whole: false, ..self }
    }

    fn new(name: &'static str, parts: Parts) -> Odd {
        Odd { name, whole: true, head: head(false), parts }
    }
}

/// Every place `at` in [`even`] replaced by `part`.
fn with(laid: Laid, at: &[u32], part: impl Fn(u32) -> Vec<u8>) -> Parts {
    let mut parts = even(laid);
    at.iter().for_each(|&n| parts[n as usize].1 = part(n));
    parts
}

/// `octets` ahead of each fragment named in `at`.
fn between(laid: Laid, at: &[u32], octets: &[u8]) -> Parts {
    let mut parts = even(laid);
    at.iter().rev().for_each(|&n| parts.insert(n as usize, (None, octets.to_vec())));
    parts
}

fn odd_films() -> Vec<Odd> {
    let untimed = |tracks: &'static [u32]| {
        move |n: u32| {
            let mut runs = runs(n);
            runs.iter_mut()
                .filter(|run| tracks.contains(&run.track))
                .for_each(|run| run.time = None);
            stored(&runs, Laid::Behind)
        }
    };
    let all: Vec<u32> = (0..FRAGMENTS).collect();
    let small = [be32(&[4]), b"junk".to_vec(), vec![0x5A; 21]].concat();
    let unnamed = [be32(&[4000]), vec![1, 2, 3, 4], vec![0x5A; 5000]].concat();
    let over = [be32(&[0x4000_0000]), b"Zmoo".to_vec(), vec![0x5A; 40]].concat();
    let cut_tfhd = |n: u32| {
        let mut part = stored(&runs(n), Laid::Behind);
        let at = part.windows(4).position(|kind| kind == b"tfhd").unwrap();
        part[at..at + 4].copy_from_slice(b"free");
        part
    };
    let past = |n: u32| {
        let mut runs = runs(n);
        runs[1].off = 1 << 20;
        stored(&runs, Laid::Behind)
    };
    let large = |n: u32| {
        let mut part = stored(&runs(n), Laid::Behind);
        let at = part.windows(4).position(|kind| kind == b"mdat").unwrap() - 4;
        part[at..at + 4].copy_from_slice(&be32(&[0x4000_0000]));
        part
    };
    let overlap = |n: u32| {
        let mut runs = runs(n);
        runs.iter_mut().for_each(|run| run.time = run.time.map(|time| time - 200));
        stored(&runs, Laid::Behind)
    };
    let lost = |n: u32| {
        let mut all = runs(n);
        let rows = vec![(100, SYNC, vec![b'L'; 40]); 4];
        all.insert(0, Run { track: LOST, time: Some(n * LASTS), entry: None, rows, off: 0 });
        stored(&all, Laid::Behind)
    };
    vec![
        Odd::new("even", even(Laid::Behind)),
        Odd::new("mdat ahead", even(Laid::Ahead)),
        Odd::new("several mdats", even(Laid::Apart)),
        Odd::new("several mdats ahead", even(Laid::ApartAhead)),
        Odd::new("a small size", between(Laid::Behind, &[5, 14], &small)),
        Odd::new("a small size, mdat ahead", between(Laid::Ahead, &[5, 14], &small)).damaged(),
        Odd::new("no name", between(Laid::Behind, &[5, 14], &unnamed)),
        Odd::new("zeroes", between(Laid::Behind, &[5, 14], &[0; 4099])),
        Odd::new("a box over a fragment", between(Laid::Behind, &[5, 14], &over)),
        Odd::new("an mdat over a fragment", with(Laid::Behind, &[5, 14], large)),
        Odd::new("a tfhd cut", with(Laid::Behind, &[5, 14], cut_tfhd)).damaged(),
        Odd::new("a run past its mdat", with(Laid::Behind, &[5, 14], past)).damaged(),
        Odd::new("overlaps", with(Laid::Behind, &[5, 14], overlap)).damaged(),
        Odd::new("sound without times", with(Laid::Behind, &all, untimed(&[SOUND]))),
        Odd::new("no times", with(Laid::Behind, &all, untimed(&[VIDEO, SOUND, TEXT]))),
        Odd { head: head(true), ..Odd::new("a track lost", with(Laid::Behind, &all, lost)) },
    ]
}

/// Where a play that landed at `ms` starts in `rows` of a track played whole.
fn landing(rows: &[Row], pad: usize, ms: u64) -> usize {
    let lands = |row: &Row| pad > 0 || row.flags.contains(BufferFlags::KEYFRAME);
    rows.iter().rposition(|row| row.pts <= ms * MS && lands(row)).expect("a start")
}

const CAPTIONS: usize = TEXT as usize - 1;

/// Holds `played` to the file played whole, from where a seek to `ms` lands on. Captions that ended
/// before go out too where the restart lies ahead of them. A target the play is at already moves
/// nothing.
fn hold(what: &str, whole: &Played, played: &Played, ms: Option<u64>) {
    assert!(!played.failed, "{what}: {:?}", played.said);
    let ms = ms.filter(|_| played.flushes > 0);
    for (pad, (all, out)) in whole.pads.iter().zip(&played.pads).enumerate() {
        let (mut due, mut out): (Vec<&Row>, Vec<&Row>) =
            (all.iter().collect(), out.iter().collect());
        match ms {
            Some(ms) if pad == CAPTIONS => {
                due.retain(|row| row.end() > ms * MS);
                out.retain(|row| row.end() > ms * MS);
                // a pushed file is not read back for the one up
                if played.asks.is_empty() && due.len() == out.len() + 1 {
                    due.remove(0);
                }
            }
            Some(ms) => _ = due.drain(..landing(all, pad, ms)),
            None => {}
        }
        let first = (0..due.len().max(out.len())).find(|n| due.get(*n) != out.get(*n));
        let brief = |rows: &[&Row]| {
            let row = first.and_then(|first| rows.get(first));
            row.map(|row| (row.pts / MS, row.dts, row.lasts, row.flags, row.data.len()))
        };
        assert!(
            first.is_none(),
            "{what}, pad {pad}: {} of {} buffers, at {first:?} {:?} and not {:?}",
            out.len(),
            due.len(),
            brief(&out),
            brief(&due)
        );
    }
}

/// However a fragment is stored or damaged, a file pulled in windows puts out what it does pushed,
/// from its start and behind a seek. The caption up at the point is only pulled.
#[test]
fn a_pulled_file_of_odd_fragments_plays_as_a_pushed_one() {
    for (film, listed) in odd_films().iter().flat_map(|film| [(film, true), (film, false)]) {
        let file = file_of(&film.head, &film.parts, listed);
        let whole = play(&file, &film.head, false, Fault::None, None);
        let mut seeks = vec![None, Some((2, 6450)), Some((2, 2450)), Some((40, 2850))];
        if film.whole {
            assert_eq!(whole.pads[0].len(), 4 * FRAGMENTS as usize, "{}", film.name);
            seeks.extend([Some((2, 5650)), Some((2, 2000)), Some((40, 5600))]);
        }
        for seek in seeks {
            for (pulled, fault) in [(false, Fault::None), (true, Fault::None), (true, Fault::Late)]
            {
                let played = play(&file, &film.head, pulled, fault, seek);
                let what = format!("{} listed {listed} {seek:?} {pulled} {fault:?}", film.name);
                assert_eq!(played.asks.is_empty(), !pulled, "{what}");
                hold(&what, &whole, &played, seek.map(|(_, ms)| ms));
                if seek.is_none() {
                    assert_eq!(played.said, whole.said, "{what}");
                }
            }
        }
    }
}

const OUTSIDE: &str = "a sample outside its mdat";
const ENDED: &str = "the file is cut short";

/// A file cut anywhere plays to where it was cut and says so where that is inside a fragment,
/// read in windows, pushed, or refused every range from there on.
#[test]
fn a_file_cut_inside_a_fragment_plays_to_its_cut_and_says_so() {
    let (head, parts) = (head(false), even(Laid::Behind));
    let file = file_of(&head, &parts, false);
    let whole = play(&file, &head, false, Fault::None, None);
    let start = |n: usize| head.len() + parts[..n].iter().map(|part| part.1.len()).sum::<usize>();
    let moof = parts[9].1.windows(4).position(|kind| kind == b"mdat").unwrap() - 4;
    let cuts = [
        (start(9), None),
        (start(9) + 4, None),
        (start(9) + 100, Some(ENDED)),
        (start(9) + moof, Some(OUTSIDE)),
        (start(9) + moof + 8, Some(ENDED)),
        (start(9) + moof + 8 + 2 * PICTURE + 1, Some(ENDED)),
        (start(10) - 1, Some(ENDED)),
    ];
    for (cut, said) in cuts {
        let pushed = play(&file, &head, false, Fault::Cut(cut), None);
        let pulled = play(&file, &head, true, Fault::Cut(cut), None);
        for played in [&pushed, &pulled] {
            assert!(!played.failed, "{cut}: {:?}", played.said);
            let told: Vec<bool> =
                played.said.iter().map(|text| text.contains(said.unwrap_or("-"))).collect();
            assert_eq!(told, vec![true; said.iter().len()], "{cut}: {:?}", played.said);
            for (all, out) in whole.pads.iter().zip(&played.pads) {
                assert!(all.starts_with(out), "{cut}");
            }
            assert!(played.pads[0].len() >= 36, "{cut}: {}", played.pads[0].len());
        }
        assert_eq!(pushed.pads, pulled.pads, "{cut}");
        let refused = play(&file, &head, true, Fault::Empty(cut), None);
        assert!(whole.pads[0].starts_with(&refused.pads[0]) && !refused.failed, "{cut}");
        assert!(refused.pads[0].len() >= 32, "{cut}: {}", refused.pads[0].len());
    }
}

/// A seek past where the file was cut ends, one before it plays from there to the cut.
#[test]
fn a_seek_in_a_cut_file_ends() {
    let head = head(false);
    for listed in [true, false] {
        for laid in [Laid::Behind, Laid::Ahead, Laid::Apart] {
            let parts = even(laid);
            let file = file_of(&head, &parts, listed);
            let cut = head.len() + parts[..9].iter().map(|part| part.1.len()).sum::<usize>() + 3000;
            for (fault, ms) in [2850, 3650, 6450, 9500]
                .iter()
                .flat_map(|ms| [(Fault::Cut(cut), *ms), (Fault::Empty(cut), *ms)])
            {
                for pulled in [true, false] {
                    let played = play(&file, &head, pulled, fault, Some((2, ms)));
                    let what = format!("{laid:?} {listed} {fault:?} {pulled} {ms}");
                    assert!(!played.failed, "{what}: {:?}", played.said);
                    if ms == 2850 && played.flushes > 0 {
                        let (first, last) = (&played.pads[0][0], played.pads[0].last().unwrap());
                        assert_eq!(first.pts, 2800 * MS, "{what}");
                        assert!(last.pts >= 3100 * MS, "{what}");
                    }
                }
            }
        }
    }
}

/// A recording read while it is written, whole by the time of a seek.
#[test]
fn a_file_that_grew_is_read_to_its_new_end_behind_a_seek() {
    let (head, parts) = (head(false), even(Laid::Behind));
    let file = file_of(&head, &parts, true);
    let whole = play(&file, &head, false, Fault::None, None);
    let cut = head.len() + parts[..9].iter().map(|part| part.1.len()).sum::<usize>() + 3000;
    for ms in [450, 6450] {
        let played = play(&file, &head, true, Fault::Grows(cut), Some((34, ms)));
        assert!(played.flushes > 0, "{ms}");
        hold(&format!("{ms}"), &whole, &played, Some(ms));
    }
}

/// The fragments of a file with one caption, of `entry`, from 2400 ms on up for 5 s.
fn with_a_long_caption(entry: Option<u32>) -> Parts {
    let of = |n: u32| {
        let mut own = runs(n);
        own.truncate(if n == 6 { 3 } else { 2 });
        own.iter_mut().skip(2).for_each(|run| (run.entry, run.rows[0].0) = (entry, 5000));
        (Some(n * LASTS), stored(&own, Laid::Behind))
    };
    (0..FRAGMENTS).map(of).collect()
}

/// One read back whose bytes come short is not put out in part. TTML states no length to tell by.
#[test]
fn a_caption_read_back_that_comes_short_is_left_out() {
    let mut head = head(false);
    while let Some(at) = head.windows(4).position(|kind| kind == b"tx3g") {
        head[at..at + 4].copy_from_slice(b"stpp");
    }
    let parts = with_a_long_caption(None);
    let file = file_of(&head, &parts, true);
    let up = |fault: Fault| {
        let played = play(&file, &head, true, fault, Some((2, 6450)));
        assert!(played.flushes > 0 && !played.failed, "{fault:?}");
        played.pads[CAPTIONS].len()
    };
    let caption = file.windows(10).position(|text| text == b"caption 06").unwrap() as u64 - 2;
    assert_eq!((up(Fault::None), up(Fault::Short(caption))), (1, 0));
}

/// One read back is of the sample entry its fragment names, as when it is read in order. A pad
/// carries no other codec than that of the track's first.
#[test]
fn a_caption_read_back_is_of_its_own_entry() {
    let head = head_of(false, *b"wvtt");
    for (entry, out) in [(1, 1), (2, 0)] {
        let file = file_of(&head, &with_a_long_caption(Some(entry)), true);
        let whole = play(&file, &head, false, Fault::None, None);
        assert_eq!(whole.pads[CAPTIONS].len(), out, "{:?}", whole.said);
        let played = play(&file, &head, true, Fault::None, Some((2, 6450)));
        hold(&format!("entry {entry}"), &whole, &played, Some(6450));
    }
}

/// The samples of a pushed fragment are out before anything behind it comes, so a live stream is as
/// late as its chunks are long.
#[test]
fn a_chunk_is_out_once_it_is_in() {
    let head = head(false);
    for laid in [Laid::Behind, Laid::Apart, Laid::Ahead] {
        let parts = even(laid);
        let file = file_of(&head, &parts, false);
        let mut rig = rig(&file, &head, false, Fault::None);
        rig.came.store(head.len(), Relaxed);
        let mut run = rig.pipeline.step(Arc::new(rig.clock.clone())).unwrap();
        let (mut due, mut came) = (0, head.len());
        for (n, (_, chunk)) in parts.iter().enumerate() {
            came += chunk.len();
            due += runs(n as u32).iter().map(|run| run.rows.len()).sum::<usize>();
            rig.came.store(came, Relaxed);
            for _ in 0..40 {
                run.service();
                for group in 0..run.groups() {
                    if run.ready(group) {
                        run.pass(group).expect("plays");
                    }
                }
                rig.clock.advance(Timestamp(MS));
            }
            assert_eq!(rig.seen.lock().unwrap().rows.len(), due, "{laid:?}, chunk {n}");
        }
        let _ = run.finish();
    }
}

/// A `sidx` of the picture track, of whether each reference is to another, its octets and its ms.
fn sidx(earliest: u32, refs: &[(bool, usize, u32)]) -> Vec<u8> {
    let mut body = be32(&[VIDEO, 1000, earliest, 0, refs.len() as u32]);
    for (index, octets, ms) in refs {
        body.extend(be32(&[u32::from(*index) << 31 | *octets as u32, *ms, 0x9000_0000]));
    }
    full(b"sidx", &body)
}

/// An index of indexes (8.16.3) lists every fragment, so a seek reads none of those before its own.
#[test]
fn a_seek_goes_by_an_index_of_indexes() {
    let (head, parts) = (head(false), even(Laid::Behind));
    // the time, the length and the octets of each index with what it lists
    let up = |level: Vec<(u32, u32, Vec<u8>)>, by: usize, index: bool| {
        let join = |group: &[(u32, u32, Vec<u8>)]| {
            let refs: Vec<_> = group.iter().map(|(_, ms, part)| (index, part.len(), *ms)).collect();
            let held = group.iter().flat_map(|(.., part)| part.iter().copied());
            let part = sidx(group[0].0, &refs).into_iter().chain(held).collect();
            (group[0].0, group.iter().map(|(_, ms, _)| ms).sum(), part)
        };
        level.chunks(by).map(join).collect::<Vec<_>>()
    };
    let media: Vec<_> = parts.iter().map(|(at, part)| (at.unwrap(), LASTS, part.clone())).collect();
    let leaves = up(media, 4, false);
    let deep = up(up(leaves.clone(), 2, true), 3, true);
    for tree in [up(leaves, 6, true), deep] {
        assert_eq!(tree.len(), 1);
        let file = [&head[..], &tree[0].2].concat();
        let front = &file[..file.windows(4).position(|kind| kind == b"moof").unwrap() - 4];
        assert_eq!(tables(&file, front).fragments().len(), FRAGMENTS as usize);
        let whole = play(&file, front, false, Fault::None, None);
        let played = play(&file, front, true, Fault::None, Some((2, 8450)));
        hold("a tree", &whole, &played, Some(8450));
        let at = |ms: u32| {
            let n = (ms / LASTS) as usize;
            let own = parts[n].1.windows(64).position(|_| true).map(|_| &parts[n].1[..]).unwrap();
            file.windows(own.len()).position(|part| part == own).unwrap() as u64
        };
        let skipped = at(4800)..at(6000);
        assert!(played.asks.iter().all(|(from, _)| !skipped.contains(from)), "{:?}", played.asks);
    }
    // one that references itself ends
    let mut at = TailAt::new(1 << 20, Some(0));
    let own = [sidx(0, &[(true, 0, 0)]).repeat(8), vec![0; 1 << 12]].concat();
    profluens_core::fetch::drive_slice(&mut at, &own).unwrap();
}

/// The entry a `trex` names has no sample where every fragment names another. The pad is made of
/// that one, or all of the track were refused.
#[test]
fn a_track_is_of_the_entry_its_first_fragment_names() {
    let moov = head_of(false, *b"wvtt");
    let cue = boxed(b"vttc", &boxed(b"payl", b"up"));
    let part = |n: u32| {
        let mut own = runs(n);
        own.iter_mut().skip(2).for_each(|run| {
            (run.entry, run.rows[0].2) = (Some(2), cue.clone());
        });
        (Some(n * LASTS), stored(&own, Laid::Behind))
    };
    let mut parts: Parts = (0..FRAGMENTS).map(part).collect();
    // stated again as a join of two files does
    parts.insert(10, (None, moov.clone()));
    let file = file_of(&moov, &parts, true);
    let to = file.windows(4).position(|kind| kind == b"mdat").unwrap() - 4;
    let tracks = Tables::tracks_of(&file[..to]).unwrap();
    assert_eq!((tracks[CAPTIONS].family(), tracks[0].family()), ("subtitle/vtt", "vp9"));
    for pulled in [false, true] {
        let played = play(&file, &file[..to], pulled, Fault::None, None);
        assert_eq!(played.pads[CAPTIONS].len(), FRAGMENTS.div_ceil(3) as usize, "{pulled}");
        assert_eq!(played.said, Vec::<String>::new());
    }
}
