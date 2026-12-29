//! What the sample tables of a flat file say of a sample beside where it lies, played pushed in
//! small and large buffers and pulled, from the start and after a seek.

#![cfg(all(feature = "mp4_demux", feature = "mp4_mux"))]
// Test fixtures and a test rig, not an element.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::sync::{Arc, Mutex};

use profluens_containers::mp4::Mp4Demux;
use profluens_containers::mp4::writer::{self, Entry, Run, TrackMoov};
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
use profluens_core::format::{ConstraintDesc, FieldDesc, OfferDesc, Value};
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::log::DebugSpec;
use profluens_core::pipeline::{Pipeline, SeekMode};
use profluens_core::pull::Ask;
use profluens_core::sched::Stepped;
use profluens_core::time::Timestamp;

const MS: u64 = 1_000_000;

static BYTES: [OfferDesc; 1] = [OfferDesc::any("bytes")];
const fn any(field: &'static str) -> FieldDesc {
    FieldDesc { field, allowed: ConstraintDesc::Any, preferred: None }
}
/// An announcement with a name nothing declares is dropped whole.
static NAMES: [FieldDesc; 4] = [any("width"), any("height"), any("rate"), any("channels")];
static ANY: [OfferDesc; 2] =
    [OfferDesc::wildcard(), OfferDesc { family: "test/names", fields: &NAMES }];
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

/// Serves the ranges asked of it, or pushes the file `chunk` bytes at a time.
struct MemSrc {
    file: Arc<[u8]>,
    chunk: Option<usize>,
    at: usize,
}

impl Element for MemSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        if self.chunk.is_none() {
            ctx.offer_ranges(OUT);
        }
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        if let Some(chunk) = self.chunk {
            if self.at >= self.file.len() {
                return Ok(Flow::Eos);
            }
            let Some(mut buf) = ctx.try_alloc() else { return Ok(Flow::Ok) };
            let count = buf.memory.capacity().min(chunk).min(self.file.len() - self.at);
            let part = &self.file[self.at..self.at + count];
            buf.memory.as_mut_full()[..count].copy_from_slice(part);
            buf.memory.set_len(count);
            ctx.out(OUT).push(buf);
            self.at += count;
            return Ok(Flow::Ok);
        }
        while let Some(Ask { offset, len, tag, mut buf }) = ctx.next_ask(OUT) {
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
    /// The width or the rate of a format told.
    Format(i64),
    Head(Vec<u8>),
    Sample {
        ms: u64,
        key: bool,
        shown: bool,
    },
    Flush,
}

type Log = Arc<Mutex<[Vec<Seen>; 2]>>;

struct RecSink {
    pad: usize,
    out: Log,
}

impl Element for RecSink {
    fn desc(&self) -> &'static ElementDesc {
        &SINK
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let mut out = self.out.lock().unwrap();
        while let Some(buf) = inputs.pop() {
            out[self.pad].push(match buf.flags.contains(BufferFlags::HEADER) {
                true => Seen::Head(buf.memory.data().to_vec()),
                false => Seen::Sample {
                    ms: buf.pts.nanos().unwrap() / MS,
                    key: buf.flags.contains(BufferFlags::KEYFRAME),
                    shown: !buf.flags.contains(BufferFlags::DECODE_ONLY),
                },
            });
        }
        Ok(Flow::Ok)
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        let field = |name| ctx.field_id(name);
        let seen = match event {
            Event::FlushStart => Some(Seen::Flush),
            Event::FormatChange(format) => ["width", "rate"]
                .into_iter()
                .filter_map(field)
                .find_map(|field| format.get(field))
                .and_then(|value| match value {
                    Value::Int(value) => Some(Seen::Format(value)),
                    _ => None,
                }),
            _ => None,
        };
        self.out.lock().unwrap()[self.pad].extend(seen);
        Ok(())
    }
}

fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    [&((8 + body.len()) as u32).to_be_bytes()[..], kind, body].concat()
}

fn full(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    boxed(kind, &[&[0u8; 4][..], body].concat())
}

fn be32(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|value| value.to_be_bytes()).collect()
}

/// An `avcC` of one SPS and one PPS, 128x96 Baseline.
const AVCC: [u8; 39] = [
    0x01, 0x42, 0xC0, 0x0A, 0xFF, 0xE1, 0x00, 0x17, 0x67, 0x42, 0xC0, 0x0A, 0xD9, 0x02, 0x0D, 0xB0,
    0x11, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00, 0x1E, 0x0F, 0x12, 0x26, 0x48, 0x01,
    0x00, 0x05, 0x68, 0xCB, 0x83, 0xCB, 0x20,
];

/// An `avc1` of the parameter sets above, the last octet of the PPS `last`.
fn avc1(width: u16, last: u8) -> Vec<u8> {
    let mut entry = vec![0u8; 78];
    entry[7] = 1;
    entry[24..26].copy_from_slice(&width.to_be_bytes());
    entry[26..28].copy_from_slice(&96u16.to_be_bytes());
    let mut avcc = AVCC;
    avcc[38] = last;
    entry.extend(boxed(b"avcC", &avcc));
    boxed(b"avc1", &entry)
}

fn avc_head(last: u8) -> Vec<u8> {
    let (sps, mut pps) = (AVCC[8..31].to_vec(), AVCC[34..].to_vec());
    pps[4] = last;
    [&[0, 0, 0, 1][..], &sps, &[0, 0, 0, 1], &pps].concat()
}

/// An `mp4a` led by the AudioSpecificConfig `config`.
fn mp4a(rate: u16, config: [u8; 2]) -> Vec<u8> {
    let mut entry = vec![0u8; 28];
    entry[7] = 1;
    entry[16..18].copy_from_slice(&[0, 2]);
    entry[24..26].copy_from_slice(&rate.to_be_bytes());
    let mut esds = vec![0x03, 22, 0, 1, 0, 0x04, 17, 0x40];
    esds.extend([0u8; 12]);
    esds.extend([0x05, 2, config[0], config[1]]);
    entry.extend(full(b"esds", &esds));
    boxed(b"mp4a", &entry)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Idr,
    /// An I picture a recovery point SEI leads.
    Open,
    /// An I picture nothing leads.
    Intra,
    Predicted,
}

#[derive(Clone, Copy, Debug)]
struct Picture {
    kind: Kind,
    /// Its place in presentation order, 100 ms each.
    shown: u32,
    /// Listed in the `stss`.
    sync: bool,
    entry: u32,
}

/// The NAL unit of a picture behind its length, a slice header up to the slice type.
fn picture(kind: Kind, number: u32) -> Vec<u8> {
    let (unit, slice) = match kind {
        Kind::Idr => (0x65, 0x88),
        Kind::Open | Kind::Intra => (0x41, 0x88),
        Kind::Predicted => (0x41, 0x9A),
    };
    let mut slice = vec![unit, slice, number as u8 | 0x80];
    slice.resize(700, 0x55);
    let sei: &[u8] =
        if kind == Kind::Open { &[0, 0, 0, 5, 0x06, 0x06, 0x01, 0xC4, 0x80] } else { &[] };
    [sei, &be32(&[slice.len() as u32]), &slice].concat()
}

struct Film {
    pictures: Vec<Picture>,
    video: Vec<Vec<u8>>,
    /// The entry of each audio frame, 1024 ticks of a 48 kHz clock each.
    frames: Vec<u32>,
    sound: Vec<Vec<u8>>,
    /// Without an `stss` every sample is a sync one.
    stss: bool,
    /// The `rap ` group names each open point.
    raps: bool,
    /// The media time in ms of the one edit of the video.
    edit: Option<u32>,
    /// The edits of the video in place of that, a length and a media time in ms.
    edits: Vec<(u32, u32)>,
    /// The samples of a second entry are in another file.
    elsewhere: bool,
}

impl Film {
    /// A GOP of five pictures each half second for 4 s, beside AAC.
    fn plain() -> Film {
        let picture = |shown: u32| {
            let key = shown.is_multiple_of(5);
            let kind = if key { Kind::Idr } else { Kind::Predicted };
            Picture { kind, shown, sync: key, entry: 1 }
        };
        Film {
            pictures: (0..40).map(picture).collect(),
            video: vec![avc1(128, 0x20)],
            frames: vec![1; 188],
            sound: vec![mp4a(48_000, [0x11, 0x90])],
            stss: true,
            raps: false,
            edit: None,
            edits: Vec::new(),
            elsewhere: false,
        }
    }

    /// The pictures of [`Film::plain`] with an IDR at the start alone. The I picture of each
    /// later half second is decoded ahead of the two pictures shown before it, and is in the
    /// `rap ` group and not in the `stss`, as MP4Box writes open groups.
    fn open_gops() -> Film {
        let mut film = Film::plain();
        for (number, one) in film.pictures.iter_mut().enumerate().skip(1) {
            let kind = match number % 5 {
                3 => Kind::Open,
                _ => Kind::Predicted,
            };
            let shown = match number % 5 {
                3 => number + 2,
                0 | 4 => number - 1,
                _ => number,
            };
            *one = Picture { kind, shown: shown as u32, sync: false, entry: 1 };
        }
        // the last I picture has all it leads
        film.pictures.truncate(38);
        film.raps = true;
        film
    }

    fn rap_group(&self) -> Vec<u8> {
        let mut rows = Vec::new();
        for one in &self.pictures {
            rows.extend([1, u32::from(one.kind == Kind::Open)]);
        }
        let kind = u32::from_be_bytes(*b"rap ");
        let count = self.pictures.len() as u32;
        [
            boxed(b"sgpd", &[&be32(&[1 << 24, kind, 1, 1])[..], &[0x82]].concat()),
            full(b"sbgp", &be32(&[&[kind, count][..], &rows].concat())),
        ]
        .concat()
    }

    /// A sample a chunk, the frames of each 100 ms behind the picture decoded then.
    fn file(&self) -> Vec<u8> {
        let base = self.head(&[], &[]).len() as u32 + 8;
        let (mut data, mut offsets) = (Vec::new(), [Vec::new(), Vec::new()]);
        let mut frames = 0..self.frames.len() as u32;
        // in a file of its own a place past the end of this one is as good as any
        let place = |at: usize, entry: u32| {
            let away = self.elsewhere && entry == 2;
            if away { 1 << 30 } else { base + at as u32 }
        };
        for (number, one) in self.pictures.iter().enumerate() {
            offsets[0].push(place(data.len(), one.entry));
            data.extend(picture(one.kind, number as u32));
            let until = (number as u32 + 1) * 4800;
            let last = number + 1 == self.pictures.len();
            while !frames.is_empty() && (last || frames.start * 1024 < until) {
                offsets[1].push(place(data.len(), self.frames[frames.start as usize]));
                data.extend([0x21, frames.start as u8, 0x55, 0x55, 0x55, 0x55]);
                frames.next();
            }
        }
        [self.head(&offsets[0], &offsets[1]), boxed(b"mdat", &data)].concat()
    }

    /// References to the file itself and to another by an alias, as QuickTime writes both.
    fn dinf(&self) -> Vec<u8> {
        if !self.elsewhere {
            return Vec::new();
        }
        let refs = [full(b"alis", &[]), boxed(b"alis", &[0; 314])];
        let own = [&refs[0][..11], &[1]].concat();
        boxed(b"dinf", &full(b"dref", &[&be32(&[2])[..], &own, &refs[1]].concat()))
    }

    fn head(&self, video_at: &[u32], sound_at: &[u32]) -> Vec<u8> {
        let count = self.pictures.len() as u32;
        let offsets = |at: &[u32], count: usize| {
            let mut offsets = at.to_vec();
            offsets.resize(count, 0);
            full(b"stco", &be32(&[&[count as u32][..], &offsets].concat()))
        };
        let entries = |entries: &[Vec<u8>]| {
            full(b"stsd", &[be32(&[entries.len() as u32]), entries.concat()].concat())
        };
        // a row where the entry turns
        let chunks = |of: &mut dyn Iterator<Item = u32>| {
            let (mut rows, mut last) = (Vec::new(), None);
            for (chunk, entry) in (1..).zip(of) {
                if last.replace(entry) != Some(entry) {
                    rows.extend([chunk, 1, entry]);
                }
            }
            full(b"stsc", &be32(&[&[rows.len() as u32 / 3][..], &rows].concat()))
        };
        let mut late = Vec::new();
        for (number, one) in self.pictures.iter().enumerate() {
            late.extend([1, ((one.shown as i32 - number as i32) * 100) as u32]);
        }
        let mut ctts = boxed(b"ctts", &be32(&[&[1 << 24, count][..], &late].concat()));
        if self.pictures.iter().zip(0..).all(|(one, number)| one.shown == number) {
            ctts.clear();
        }
        let sizes: Vec<u32> =
            self.pictures.iter().map(|one| picture(one.kind, 0).len() as u32).collect();
        let sync: Vec<u32> =
            self.pictures.iter().zip(1..).filter(|(one, _)| one.sync).map(|(_, n)| n).collect();
        let video = [
            entries(&self.video),
            full(b"stts", &be32(&[1, count, 100])),
            ctts,
            full(b"stsz", &be32(&[&[0, count][..], &sizes].concat())),
            chunks(&mut self.pictures.iter().map(|one| one.entry)),
            offsets(video_at, count as usize),
            match self.stss {
                true => full(b"stss", &be32(&[&[sync.len() as u32][..], &sync].concat())),
                false => Vec::new(),
            },
            if self.raps { self.rap_group() } else { Vec::new() },
        ]
        .concat();
        let frames = self.frames.len();
        let sound = [
            entries(&self.sound),
            full(b"stts", &be32(&[1, frames as u32, 1024])),
            full(b"stsz", &be32(&[6, frames as u32])),
            chunks(&mut self.frames.iter().copied()),
            offsets(sound_at, frames),
        ]
        .concat();
        let mut mvhd = vec![0u8; 8];
        mvhd.extend(be32(&[1000, count * 100]));
        mvhd.extend([0u8; 80]);
        let one = self.edit.map(|media| (count * 100 - media, media));
        let edits: Vec<_> = one.into_iter().chain(self.edits.iter().copied()).collect();
        let moov = [
            full(b"mvhd", &mvhd),
            trak(1, b"vide", (1000, count * 100), &edits, (&self.dinf(), &video)),
            trak(2, b"soun", (48_000, frames as u32 * 1024), &[], (&self.dinf(), &sound)),
        ]
        .concat();
        [boxed(b"ftyp", b"isom\0\0\0\0isom"), boxed(b"moov", &moov)].concat()
    }
}

/// The pictures of `film` alone in fragments of a second, each flagged a sync sample.
fn fragmented(film: &Film) -> Vec<u8> {
    let head = writer::video_head(1, Entry::Avc(AVCC.to_vec()), 128, 96);
    let tenth = head.timescale / 10;
    let mut file = Vec::new();
    writer::ftyp(&mut file, true);
    let track = TrackMoov {
        head: &head,
        edit: Default::default(),
        table: None,
        dts: &[],
        media_duration: 0,
    };
    writer::moov(&mut file, &[track], true);
    for (second, pictures) in (0u32..).zip(film.pictures.chunks(10)) {
        let data: Vec<Vec<u8>> = pictures.iter().map(|one| picture(one.kind, one.shown)).collect();
        let sizes: Vec<u32> = data.iter().map(|one| one.len() as u32).collect();
        let run = Run {
            track: 1,
            base_dts: u64::from(second * 10 * tenth),
            sizes: &sizes,
            durations: &[tenth; 10],
            cts: &[0; 10],
            sync: &[true; 10],
        };
        writer::moof(&mut file, second + 1, &[run]);
        file.extend(data.concat());
    }
    file
}

fn trak(
    id: u32,
    handler: &[u8; 4],
    (scale, ticks): (u32, u32),
    edits: &[(u32, u32)],
    (dinf, stbl): (&[u8], &[u8]),
) -> Vec<u8> {
    let mdhd = [vec![0u8; 8], be32(&[scale, ticks, 0x55c4_0000])].concat();
    let hdlr = [&[0u8; 4][..], handler, &[0u8; 13]].concat();
    let minf = boxed(b"minf", &[dinf, &boxed(b"stbl", stbl)].concat());
    let mdia = [full(b"mdhd", &mdhd), full(b"hdlr", &hdlr), minf].concat();
    let mut tkhd = vec![0u8; 8];
    tkhd.extend(be32(&[id, 0, 4000]));
    tkhd.extend([0u8; 60]);
    let rows: Vec<u32> = edits.iter().flat_map(|(len, media)| [*len, *media, 1 << 16]).collect();
    let elst = full(b"elst", &be32(&[&[edits.len() as u32][..], &rows].concat()));
    let edts = if edits.is_empty() { Vec::new() } else { boxed(b"edts", &elst) };
    boxed(b"trak", &[full(b"tkhd", &tkhd), edts, boxed(b"mdia", &mdia)].concat())
}

struct Ran {
    seen: [Vec<Seen>; 2],
    warned: Vec<String>,
}

impl Ran {
    /// What pad `pad` saw behind its last flush.
    fn landed(&self, pad: usize) -> &[Seen] {
        let seen = &self.seen[pad];
        &seen[seen.iter().rposition(|one| *one == Seen::Flush).map_or(0, |at| at + 1)..]
    }
}

/// The ways a file is read, pulled and pushed in small and large buffers.
const WAYS: [Option<usize>; 4] = [None, Some(61), Some(4096), Some(1 << 20)];

/// Plays `file`, with `seek` until a picture of so many ms went out and from there to so many.
fn run(file: &[u8], chunk: Option<usize>, seek: Option<(u64, u64, SeekMode)>) -> Ran {
    let clock = MockClock::new();
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let mut p = Pipeline::with(DebugSpec::parse("warn"), false, Arc::clone(&shared));
    let src = p.add(MemSrc { file: Arc::from(file), chunk, at: 0 });
    let demux = p.add(Mp4Demux::new(file.to_vec()));
    p.set_element_pool_bytes(demux, 4 << 10, 16, 64 << 10);
    p.link(src.src(OUT), demux.sink(Mp4Demux::IN)).unwrap();
    let pads = p.preroll().unwrap().srcs;
    let out: Log = Arc::default();
    for (pad, src) in pads.iter().enumerate() {
        let sink = p.add(RecSink { pad, out: Arc::clone(&out) });
        p.link(src.element.src(src.pad), sink.sink(SinkPad(0))).unwrap();
    }
    let mut run: Stepped = p.step(Arc::clone(&shared)).unwrap();
    let go = |run: &mut Stepped, over: &dyn Fn() -> bool| {
        for _ in 0..1_000_000u64 {
            if over() {
                return;
            }
            run.service();
            let Some(group) = (0..run.groups()).find(|group| run.ready(*group)) else {
                let Some(to) = run.next_deadline() else { return };
                if to > clock.now() {
                    clock.advance(Timestamp(to.0 - clock.now().0));
                }
                continue;
            };
            run.pass(group).expect("a pass");
        }
        panic!("the run did not end");
    };
    if let Some((after, to, mode)) = seek {
        let past = |one: &Seen| matches!(one, Seen::Sample { ms, .. } if *ms >= after);
        go(&mut run, &|| out.lock().unwrap()[0].iter().any(past));
        p.control().seek(Timestamp(to * MS), mode).unwrap();
    }
    go(&mut run, &|| false);
    let _ = run.finish();
    let mut warned = Vec::new();
    while let Some(message) = p.bus().try_recv() {
        match message {
            BusMessage::Error { error, .. } => panic!("an error on the bus, {error}"),
            BusMessage::Warning { error, .. } => warned.push(error.to_string()),
            _ => {}
        }
    }
    drop(p);
    let seen = std::mem::take(&mut *out.lock().unwrap());
    Ran { seen, warned }
}

/// The samples and codec heads of `seen`, each head with the stamp of the sample behind it.
fn heads(seen: &[Seen]) -> Vec<(Vec<u8>, u64)> {
    let mut out = Vec::new();
    let mut head = None;
    for one in seen {
        match one {
            Seen::Head(bytes) => head = Some(bytes.clone()),
            Seen::Sample { ms, .. } => out.extend(head.take().map(|bytes| (bytes, *ms))),
            _ => {}
        }
    }
    out
}

fn stamps(seen: &[Seen]) -> Vec<u64> {
    let ms = |one: &Seen| match one {
        Seen::Sample { ms, .. } => Some(*ms),
        _ => None,
    };
    seen.iter().filter_map(ms).collect()
}

fn formats(seen: &[Seen]) -> Vec<i64> {
    let told = |one: &Seen| match one {
        Seen::Format(value) => Some(*value),
        _ => None,
    };
    seen.iter().filter_map(told).collect()
}

const TENTHS: fn(std::ops::Range<u64>) -> Vec<u64> = |range| range.map(|at| at * 100).collect();

/// The pictures from 2 s on and the sound from its frame 94 at 2005 ms on are of the second
/// entry, the pictures from 3 s on of the first again.
fn two_entries() -> Film {
    let mut film = Film::plain();
    film.video.push(avc1(96, 0x21));
    film.sound.push(mp4a(44_100, [0x12, 0x10]));
    film.pictures.iter_mut().skip(20).take(10).for_each(|one| one.entry = 2);
    film.frames.iter_mut().skip(94).for_each(|entry| *entry = 2);
    film
}

#[test]
fn samples_of_a_second_entry_are_led_by_its_codec_head() {
    let file = two_entries().file();
    let (first, second) = (avc_head(0x20), avc_head(0x21));
    for way in WAYS {
        let ran = run(&file, way, None);
        let video = [(first.clone(), 0), (second.clone(), 2000), (first.clone(), 3000)];
        assert_eq!(heads(&ran.seen[0]), video, "{way:?}");
        assert_eq!(stamps(&ran.seen[0]), TENTHS(0..40), "{way:?}");
        assert_eq!(formats(&ran.seen[0]), [128, 96, 128], "{way:?}");
        let sound = [(vec![0x11, 0x90], 0), (vec![0x12, 0x10], 2005)];
        assert_eq!(heads(&ran.seen[1]), sound, "{way:?}");
        assert_eq!(stamps(&ran.seen[1]).len(), 188, "{way:?}");
        assert_eq!(formats(&ran.seen[1]), [48_000, 44_100], "{way:?}");
        assert!(ran.warned.is_empty(), "{way:?} {:?}", ran.warned);
    }
}

#[test]
fn a_seek_behind_a_change_of_the_entry_is_led_by_the_head_in_force_there() {
    let file = two_entries().file();
    let (first, second) = (avc_head(0x20), avc_head(0x21));
    for way in WAYS {
        for mode in [SeekMode::Accurate, SeekMode::Key] {
            let ran = run(&file, way, Some((300, 2700, mode)));
            let seen = heads(ran.landed(0));
            assert_eq!(seen.first(), Some(&(second.clone(), 2500)), "{way:?} {mode:?}");
            if mode == SeekMode::Accurate {
                assert_eq!(seen[1..], [(first.clone(), 3000)], "{way:?}");
                let sound = heads(ran.landed(1));
                assert_eq!(sound.len(), 1, "{way:?}");
                assert_eq!(sound[0].0, [0x12, 0x10], "{way:?}");
            }
            // back ahead of the change
            let ran = run(&file, way, Some((3300, 700, mode)));
            assert_eq!(heads(ran.landed(0))[0], (first.clone(), 500), "{way:?} {mode:?}");
        }
    }
}

#[test]
fn a_track_whose_samples_all_name_a_later_entry_is_described_by_it() {
    let mut film = two_entries();
    film.pictures.iter_mut().for_each(|one| one.entry = 2);
    film.frames.fill(2);
    for way in WAYS {
        let ran = run(&film.file(), way, None);
        assert_eq!(heads(&ran.seen[0]), [(avc_head(0x21), 0)], "{way:?}");
        assert_eq!(heads(&ran.seen[1]), [(vec![0x12, 0x10], 0)], "{way:?}");
    }
}

/// Two entries that differ in their data reference and compressor name alone are one, and one the
/// `stsd` does not hold keeps the entry before it.
#[test]
fn an_entry_of_the_same_description_or_of_none_changes_nothing() {
    let mut film = Film::plain();
    let mut again = avc1(128, 0x20);
    (again[15], again[60]) = (2, b'x');
    film.video.push(again);
    film.pictures.iter_mut().skip(10).take(10).for_each(|one| one.entry = 2);
    film.pictures.iter_mut().skip(20).take(10).for_each(|one| one.entry = 9);
    film.pictures.iter_mut().skip(30).for_each(|one| one.entry = 0);
    for way in WAYS {
        let ran = run(&film.file(), way, None);
        assert_eq!(heads(&ran.seen[0]), [(avc_head(0x20), 0)], "{way:?}");
        assert_eq!(stamps(&ran.seen[0]), TENTHS(0..40), "{way:?}");
    }
}

/// Each change would send one of them again, so a small file could ask for any amount.
#[test]
fn a_track_with_a_codec_head_of_no_real_length_keeps_its_first() {
    let mut film = Film::plain();
    let pps = [&[0x68, 0xCB, 0x83, 0xCB][..], &[0x20; 20_000]].concat();
    let avcc = [&AVCC[..32], &(pps.len() as u16).to_be_bytes(), &pps].concat();
    let mut heavy = vec![0u8; 78];
    heavy[7] = 1;
    heavy[24..28].copy_from_slice(&[0, 128, 0, 96]);
    heavy.extend(boxed(b"avcC", &avcc));
    film.video.push(boxed(b"avc1", &heavy));
    film.pictures.iter_mut().skip(1).step_by(2).for_each(|one| one.entry = 2);
    for way in WAYS {
        let ran = run(&film.file(), way, None);
        assert_eq!(heads(&ran.seen[0]), [(avc_head(0x20), 0)], "{way:?}");
        assert_eq!(stamps(&ran.seen[0]), TENTHS(0..40), "{way:?}");
    }
}

/// A decoder of the first codec makes nothing of them, an encrypted tail for one.
#[test]
fn samples_of_another_codec_are_left_out_and_told_once() {
    let mut film = Film::plain();
    let mut other = avc1(128, 0x20);
    other[4..8].copy_from_slice(b"encv");
    film.video.push(other);
    film.pictures.iter_mut().skip(10).take(10).for_each(|one| one.entry = 2);
    film.pictures.iter_mut().skip(30).for_each(|one| one.entry = 2);
    for way in WAYS {
        let ran = run(&film.file(), way, None);
        assert_eq!(stamps(&ran.seen[0]), [TENTHS(0..10), TENTHS(20..30)].concat(), "{way:?}");
        assert_eq!(stamps(&ran.seen[1]).len(), 188, "{way:?}");
        let [warned] = &ran.warned[..] else { panic!("{way:?} {:?}", ran.warned) };
        assert!(warned.contains("'encv'"), "{warned}");
    }
}

/// [`Film::plain`] whose pictures `away` and sound from frame 94 to 140 are of an entry in another
/// file.
fn parted(away: std::ops::Range<usize>, edits: &[(u32, u32)]) -> Vec<u8> {
    let mut film = Film::plain();
    let (mut video, mut sound) = (avc1(96, 0x21), mp4a(44_100, [0x12, 0x10]));
    (video[15], sound[15]) = (2, 2);
    film.video.push(video);
    film.sound.push(sound);
    film.pictures[away].iter_mut().for_each(|one| one.entry = 2);
    film.frames[94..141].fill(2);
    (film.edits, film.elsewhere) = (edits.to_vec(), true);
    film.file()
}

/// The octets at their places in this file are of something else. What follows stays where it is,
/// no entry is turned to and the file is not said to be cut short.
#[test]
fn samples_of_an_entry_in_another_file_are_left_out_and_told_once() {
    for (away, here) in [
        (10..20, [TENTHS(0..10), TENTHS(20..40)].concat()),
        (0..15, TENTHS(15..40)),
        (20..40, TENTHS(0..20)),
    ] {
        let file = parted(away.clone(), &[]);
        for way in WAYS {
            let ran = run(&file, way, None);
            assert_eq!(stamps(&ran.seen[0]), here, "{away:?} {way:?}");
            assert_eq!(heads(&ran.seen[0]), [(avc_head(0x20), here[0])], "{away:?} {way:?}");
            let sound = stamps(&ran.seen[1]);
            assert_eq!((sound.len(), sound[93], sound[94]), (188 - 47, 1984, 3008), "{way:?}");
            let told = ran.warned.iter().filter(|said| said.contains("in another file")).count();
            assert_eq!((told, ran.warned.len()), (2, 2), "{way:?} {:?}", ran.warned);
        }
    }
    // from within what is not here a seek starts at the key before it
    let file = parted(10..20, &[]);
    for way in WAYS {
        let ran = run(&file, way, Some((300, 1700, SeekMode::Accurate)));
        let landed = stamps(ran.landed(0));
        assert_eq!(landed, [TENTHS(5..10), TENTHS(20..40)].concat(), "{way:?}");
    }
}

/// An edit that shows what is not here alone is an empty one, one behind it is no step back. A
/// step back over what is left out decodes from a key that is here.
#[test]
fn edits_of_samples_in_another_file_keep_their_time() {
    let late = |first: u64, count: u64| TENTHS(first..first + count);
    for (away, edits, pulled, pushed) in [
        (30..40, &[(1000, 3000), (1000, 0)][..], late(10, 10), late(10, 10)),
        (
            30..40,
            &[(500, 0), (1000, 3000), (700, 500)],
            [late(0, 5), late(15, 7)].concat(),
            [late(0, 5), late(15, 7)].concat(),
        ),
        (10..20, &[(500, 3000), (1000, 700)], [late(0, 5), late(5, 3)].concat(), late(0, 5)),
        (
            13..17,
            &[(500, 3000), (600, 1200)],
            [late(0, 5), late(5, 1), late(10, 1)].concat(),
            late(0, 5),
        ),
    ] {
        let file = parted(away, edits);
        for way in WAYS {
            let ran = run(&file, way, None);
            let shown = |one: &Seen| match one {
                Seen::Sample { ms, shown: true, .. } => Some(*ms),
                _ => None,
            };
            let shown: Vec<u64> = ran.seen[0].iter().filter_map(shown).collect();
            let want = if way.is_none() { &pulled } else { &pushed };
            assert_eq!(&shown, want, "{edits:?} {way:?}");
            // each run starts at a key, one that goes back too
            let first = ran.seen[0].iter().find(|one| matches!(one, Seen::Sample { .. }));
            assert!(matches!(first, Some(Seen::Sample { key: true, .. })), "{edits:?} {way:?}");
        }
    }
}

/// As many entries as an `stsd` counts in 16 bits, and the pictures turn between them all the time.
/// Each is led by the head of its own, one past those read keeps the entry before it.
#[test]
fn a_track_of_very_many_entries_turns_to_the_one_each_chunk_names() {
    let mut film = Film::plain();
    film.video = (0..65_535).map(|at| avc1(16 + at as u16 % 4096, at as u8)).collect();
    let mut want = Vec::new();
    for (at, one) in film.pictures.iter_mut().enumerate() {
        one.entry = match at {
            0..10 => 1 + at as u32 * 113,
            10..20 => 1024,
            20..30 => 65_535 - at as u32,
            _ => 1 + at as u32 % 2,
        };
        if !(11..30).contains(&at) {
            want.push(((one.entry - 1) as u8, at as u64 * 100, 15 + i64::from(one.entry)));
        }
    }
    let file = film.file();
    assert!(file.len() > 65_535 * 100);
    for way in WAYS {
        let ran = run(&file, way, None);
        let turned: Vec<_> = want.iter().map(|(last, ms, _)| (avc_head(*last), *ms)).collect();
        assert_eq!(heads(&ran.seen[0]), turned, "{way:?}");
        let widths: Vec<i64> = want.iter().map(|(.., width)| *width).collect();
        assert_eq!(formats(&ran.seen[0]), widths, "{way:?}");
        assert_eq!(stamps(&ran.seen[0]), TENTHS(0..40), "{way:?}");
        assert!(ran.warned.is_empty(), "{way:?} {:?}", ran.warned);
    }
}

/// Three codecs and two entries of the first in turn. Each picture that plays is led by the head
/// of its own entry, also right behind one of another codec.
#[test]
fn a_track_that_turns_between_codecs_plays_its_first_with_the_right_head() {
    let mut film = Film::plain();
    let of = |kind: &[u8; 4]| {
        let mut entry = avc1(64, 0x22);
        entry[4..8].copy_from_slice(kind);
        entry
    };
    film.video.extend([avc1(96, 0x21), of(b"m2v1"), of(b"jpeg")]);
    let entries = [1, 3, 2, 4, 2, 3, 4, 1];
    film.pictures.iter_mut().enumerate().for_each(|(at, one)| one.entry = entries[at / 5]);
    let (first, second) = (avc_head(0x20), avc_head(0x21));
    for way in WAYS {
        let ran = run(&film.file(), way, None);
        let want = [(first.clone(), 0), (second.clone(), 1000), (first.clone(), 3500)];
        assert_eq!(heads(&ran.seen[0]), want, "{way:?}");
        assert_eq!(formats(&ran.seen[0]), [128, 96, 128], "{way:?}");
        let played = [TENTHS(0..5), TENTHS(10..15), TENTHS(20..25), TENTHS(35..40)].concat();
        assert_eq!(stamps(&ran.seen[0]), played, "{way:?}");
        assert_eq!(ran.warned.len(), 1, "{way:?} {:?}", ran.warned);
    }
}

/// The stamps of `seen` that are keys, and those that are decoded and not shown.
fn keys_and_hidden(seen: &[Seen]) -> (Vec<u64>, Vec<u64>) {
    let (mut keys, mut hidden) = (Vec::new(), Vec::new());
    for one in seen {
        if let Seen::Sample { ms, key, shown } = one {
            keys.extend(key.then_some(*ms));
            hidden.extend((!shown).then_some(*ms));
        }
    }
    (keys, hidden)
}

#[test]
fn a_seek_lands_on_the_open_point_of_the_rap_group_before_it() {
    let file = Film::open_gops().file();
    for way in WAYS {
        let ran = run(&file, way, None);
        let (keys, hidden) = keys_and_hidden(&ran.seen[0]);
        assert_eq!(keys, [0, 500, 1000, 1500, 2000, 2500, 3000, 3500], "{way:?}");
        assert!(hidden.is_empty(), "played through nothing is hidden, {way:?} {hidden:?}");
        for (to, key) in [(2700, 2500), (2500, 2500), (2400, 2000), (3700, 3500)] {
            for mode in [SeekMode::Accurate, SeekMode::Key] {
                let ran = run(&file, way, Some((300, to, mode)));
                let first = stamps(ran.landed(0)).first().copied();
                assert_eq!(first, Some(key), "{way:?} {mode:?} {to}");
            }
        }
    }
}

/// They refer to the group before, which a run that starts at the point did not read.
#[test]
fn pictures_that_lead_the_open_point_a_run_starts_at_are_not_shown() {
    let mut film = Film::open_gops();
    let file = film.file();
    for way in WAYS {
        let ran = run(&file, way, Some((300, 2700, SeekMode::Accurate)));
        let seen = ran.landed(0);
        assert_eq!(stamps(seen)[..5], [2500, 2300, 2400, 2600, 2700], "{way:?}");
        let (keys, hidden) = keys_and_hidden(seen);
        assert_eq!(keys, [2500, 3000, 3500], "{way:?}");
        assert_eq!(hidden, [2300, 2400], "those of a later point are shown, {way:?}");
    }
    // cut out of a longer one
    film.pictures.drain(..3);
    film.pictures.iter_mut().for_each(|one| one.shown -= 3);
    for way in WAYS {
        let ran = run(&film.file(), way, None);
        let (keys, hidden) = keys_and_hidden(&ran.seen[0]);
        assert_eq!(keys[..2], [200, 700], "{way:?}");
        assert_eq!(hidden, [0, 100], "{way:?}");
    }
}

/// An edit that starts among the pictures that lead an open point shows them, the group they
/// refer to is decoded ahead of it.
#[test]
fn an_edit_that_starts_at_a_leading_picture_decodes_the_group_before() {
    let mut film = Film::open_gops();
    // the point at 2 s, what leads it and what it needs up to 2.3 s, then the one at 2.5 s
    for (media, before, first) in [(2300, 5, [200, 0, 100]), (2500, 2, [0, 100, 200])] {
        film.edit = Some(media);
        for way in WAYS {
            let seen = run(&film.file(), way, None).seen;
            let (_, hidden) = keys_and_hidden(&seen[0]);
            assert_eq!(hidden.len(), before, "{media} {way:?}");
            let shown = |one: &Seen| match one {
                Seen::Sample { ms, shown: true, .. } => Some(*ms),
                _ => None,
            };
            let shown: Vec<u64> = seen[0].iter().filter_map(shown).collect();
            assert_eq!(shown[..3], first, "{media} {way:?}");
            assert_eq!(shown.len() as u32, 38 - media / 100, "{media} {way:?}");
        }
    }
}

/// Without an `stss` every sample counts as a sync one and only its NAL types tell. A pulled seek
/// goes back to the random access point before it, a pushed one cannot and waits for the next.
/// It put out the second picture behind the landing as a delta.
#[test]
fn a_seek_in_a_file_without_an_stss_starts_at_a_random_access_point() {
    let mut film = Film::plain();
    film.stss = false;
    let file = film.file();
    for way in WAYS {
        for (to, before, next) in [(2700, 2500, 3000), (900, 500, 1000)] {
            let ran = run(&file, way, Some((200, to, SeekMode::Accurate)));
            let Some(&Seen::Sample { ms, key: true, .. }) =
                ran.landed(0).iter().find(|one| matches!(one, Seen::Sample { .. }))
            else {
                panic!("{way:?} {to} starts on no key, {:?}", &ran.landed(0)[..3]);
            };
            // where the source pushed past the target before the seek its false keys are known
            assert!(ms == before || (way.is_some() && ms == next), "{way:?} {to} {ms}");
            let on: Vec<u64> = (ms / 100..40).map(|at| at * 100).collect();
            assert_eq!(stamps(ran.landed(0)), on, "{way:?} {to}");
        }
    }
}

/// A film of I pictures and no IDR has no random access point to wait for. Each decodes alone.
#[test]
fn a_pushed_seek_in_a_film_of_i_pictures_alone_opens_at_the_next() {
    let mut film = Film::plain();
    film.stss = false;
    film.pictures.iter_mut().skip(1).for_each(|one| one.kind = Kind::Intra);
    for way in &WAYS[1..3] {
        let ran = run(&film.file(), *way, Some((200, 2700, SeekMode::Accurate)));
        let first = stamps(ran.landed(0))[0];
        assert!((2700..=2800).contains(&first), "{way:?} {first}");
    }
}

/// Every picture of a fragment flagged a sync sample says nothing of which one is. The NAL types
/// do behind pictures held back, else the fragment is read from its first.
#[test]
fn a_seek_into_a_fragment_that_flags_every_picture_a_key_starts_at_its_random_access_point() {
    let file = fragmented(&Film::plain());
    for way in &WAYS[1..] {
        for (after, to, key) in [(200, 2700, 2500), (3300, 2000, 2000), (3300, 1400, 1000)] {
            let ran = run(&file, *way, Some((after, to, SeekMode::Accurate)));
            let first = ran.landed(0).iter().find(|one| matches!(one, Seen::Sample { .. }));
            let want = Seen::Sample { ms: key, key: true, shown: true };
            assert_eq!(first, Some(&want), "{way:?} {to}");
        }
    }
}

/// Where they are all keys the last at the point is one of them, none before it is decoded.
#[test]
fn a_seek_into_a_fragment_of_keys_alone_starts_at_the_last_before_the_point() {
    let mut film = Film::plain();
    film.pictures.iter_mut().for_each(|one| one.kind = Kind::Idr);
    let file = fragmented(&film);
    for way in &WAYS[1..] {
        for (after, to, from) in [(200, 2750, 27), (3300, 2000, 20), (3300, 1950, 19)] {
            let ran = run(&file, *way, Some((after, to, SeekMode::Accurate)));
            assert_eq!(stamps(ran.landed(0)), TENTHS(from..40), "{way:?} {to}");
        }
    }
}

/// Pictures all flagged keys of which the NAL types name none still open, at the first I picture
/// behind the one the fragment starts with.
#[test]
fn a_seek_into_a_fragment_of_i_pictures_alone_is_read_from_its_first() {
    let mut film = Film::plain();
    film.pictures.iter_mut().skip(1).for_each(|one| one.kind = Kind::Intra);
    let file = fragmented(&film);
    for way in &WAYS[1..] {
        let ran = run(&file, *way, Some((3300, 2700, SeekMode::Accurate)));
        assert_eq!(stamps(ran.landed(0)), TENTHS(21..40), "{way:?}");
    }
}

/// A film of one IDR that calls every picture a key opens on the flag at last, a pushed seek
/// would show nothing up to its end.
#[test]
fn a_pushed_seek_waits_for_a_random_access_point_within_a_bound() {
    let mut film = Film::plain();
    film.stss = false;
    let later = |shown| Picture { kind: Kind::Predicted, shown, sync: false, entry: 1 };
    film.pictures = (0..750).map(later).collect();
    film.pictures[0].kind = Kind::Idr;
    let ran = run(&film.file(), Some(4096), Some((200, 5000, SeekMode::Accurate)));
    let first = stamps(ran.landed(0))[0];
    assert!((65_000..=65_100).contains(&first), "{first}");
}
