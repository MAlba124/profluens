//! Seeks in fragmented MP4 (ISO/IEC 14496-12 8.8) whose fragments and access points do not line up.

#![cfg(feature = "mp4_demux")]
// Test fixtures and a test rig, not an element.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::ops::Range;
use std::sync::{Arc, Mutex};

use profluens_containers::mp4::frag::{self, TailAt};
use profluens_containers::mp4::{Limits, Mp4Demux, Mp4Reader, Tables};
use profluens_core::batch::Inputs;
use profluens_core::buffer::BufferFlags;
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
use profluens_core::pipeline::{IndexEntry, Pipeline, SeekMode};
use profluens_core::pull::Ask;
use profluens_core::sched::Stepped;
use profluens_core::time::Timestamp;

const MS: u64 = 1_000_000;
/// The milliseconds a picture lasts, and the ticks at 48 kHz a packet of sound does.
const PICTURE: u32 = 100;
const PACKET: u32 = 1024;
const SIZE: usize = 1500;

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

/// The pictures and the packets of sound a fragment holds, and whether it states its times.
#[derive(Clone)]
struct Cut {
    pictures: Range<u32>,
    packets: Range<u32>,
    timed: bool,
}

/// What names the fragments.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Listed {
    Nowhere,
    /// A `sidx` with a reference a fragment of the pictures, those that start with a key said to.
    Sidx,
    /// One that also says how far into a fragment its key lies.
    SidxDeltas,
    /// One that says a fragment holds a key past its start, and nothing true of where.
    SidxWrong,
    /// An `mfra` with a table a track, the pictures' of those with a key.
    Mfra,
    /// A `sidx` or an `mfra` that names every fragment with pictures as one that starts with a
    /// key.
    SidxAll,
    MfraAll,
}

/// Where a fragment stores its samples.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Laid {
    Behind,
    /// In an `mdat` ahead of the `moof`, as QuickTime records.
    Ahead,
    /// Each track in an `mdat` of its own.
    Apart,
    /// The later half of the pictures ahead of the first.
    Turned,
}

#[derive(Clone)]
struct Film {
    cuts: Vec<Cut>,
    /// The pictures that are access points.
    keys: Vec<u32>,
    listed: Listed,
    laid: Laid,
    /// A text track without a caption, so the file is pulled where its source serves ranges.
    text: bool,
    /// The bytes of a picture.
    size: usize,
    /// How many fragments a `sidx` names, each stretch has its own ahead of it.
    segment: usize,
    /// When the first picture is decoded and shown in ms. An `mfra` counts from there.
    start: u32,
}

struct Made {
    film: Film,
    file: Vec<u8>,
    head: usize,
}

fn trak(id: u32, handler: &[u8; 4], scale: u32, dims: [u32; 2], entry: &[u8]) -> Vec<u8> {
    let mut tkhd = vec![0u8; 8];
    tkhd.extend(be32(&[id, 0, 0]));
    tkhd.extend([0u8; 52]);
    tkhd.extend(be32(&[dims[0] << 16, dims[1] << 16]));
    let mut mdhd = vec![0u8; 8];
    mdhd.extend(be32(&[scale, 0, 0x55c4_0000]));
    let hdlr = [&[0u8; 4][..], handler, &[0u8; 13]].concat();
    let stbl = [
        full(b"stsd", &[&be32(&[1])[..], entry].concat()),
        full(b"stts", &be32(&[0])),
        full(b"stsz", &be32(&[0, 0])),
        full(b"stsc", &be32(&[0])),
        full(b"stco", &be32(&[0])),
    ]
    .concat();
    let minf = boxed(b"minf", &boxed(b"stbl", &stbl));
    let mdia = boxed(b"mdia", &[full(b"mdhd", &mdhd), full(b"hdlr", &hdlr), minf].concat());
    boxed(b"trak", &[full(b"tkhd", &tkhd), mdia].concat())
}

/// A sample that names its track and number.
fn sample(track: u8, n: u32, size: usize) -> Vec<u8> {
    let mut body = vec![track; size];
    body[..4].copy_from_slice(&n.to_be_bytes());
    body
}

impl Film {
    /// A group of `gop` pictures over fragments of `cut` pictures, a second of sound beside.
    fn even(pictures: u32, gop: u32, cut: u32, listed: Listed) -> Film {
        let packets = |picture: u32| (picture * PICTURE * 48).div_ceil(PACKET);
        let cuts = (0..pictures).step_by(cut as usize).map(|from| Cut {
            pictures: from..(from + cut).min(pictures),
            packets: packets(from)..packets((from + cut).min(pictures)),
            timed: true,
        });
        let keys = (0..pictures).step_by(gop as usize).collect();
        Film {
            cuts: cuts.collect(),
            keys,
            listed,
            laid: Laid::Behind,
            text: false,
            size: 4 * SIZE,
            segment: usize::MAX,
            start: 0,
        }
    }

    /// The sound of each cut in a fragment of its own ahead of the pictures.
    fn parted(mut self) -> Film {
        let apart = |cut: Cut| {
            let Cut { pictures, packets, timed } = cut;
            let first = pictures.start;
            [Cut { pictures: first..first, packets, timed }, Cut { pictures, packets: 0..0, timed }]
        };
        self.cuts = self.cuts.drain(..).flat_map(apart).collect();
        self
    }

    fn head(&self) -> Vec<u8> {
        let mut vp09 = vec![0u8; 78];
        vp09[7] = 1;
        vp09[24..28].copy_from_slice(&[0, 64, 0, 48]);
        let mut mp4a = vec![0u8; 28];
        mp4a[7] = 1;
        mp4a[16..18].copy_from_slice(&[0, 2]);
        mp4a[24..26].copy_from_slice(&48_000u16.to_be_bytes());
        let mut esds = vec![0x03, 22, 0, 1, 0, 0x04, 17, 0x40];
        esds.extend([0u8; 12]);
        esds.extend([0x05, 2, 0x11, 0x90]);
        mp4a.extend(full(b"esds", &esds));
        let mut tx3g = vec![0, 0, 0, 0, 0, 0, 0, 1];
        tx3g.extend([0u8; 30]);
        let mut mvhd = vec![0u8; 8];
        mvhd.extend(be32(&[1000, 0]));
        mvhd.extend([0u8; 80]);
        let mut moov = full(b"mvhd", &mvhd);
        moov.extend(trak(1, b"vide", 1000, [64, 48], &boxed(b"vp09", &vp09)));
        moov.extend(trak(2, b"soun", 48_000, [0, 0], &boxed(b"mp4a", &mp4a)));
        let mut mvex = full(b"trex", &be32(&[1, 1, PICTURE, self.size as u32, 0]));
        mvex.extend(full(b"trex", &be32(&[2, 1, PACKET, SIZE as u32, 0])));
        if self.text {
            moov.extend(trak(3, b"text", 1000, [0, 0], &boxed(b"tx3g", &tx3g)));
            mvex.extend(full(b"trex", &be32(&[3, 1, 0, 0, 0])));
        }
        moov.extend(boxed(b"mvex", &mvex));
        [boxed(b"ftyp", b"isom\0\0\0\0isom"), boxed(b"moov", &moov)].concat()
    }

    fn fragment(&self, cut: &Cut) -> Vec<u8> {
        let Cut { pictures, packets, timed } = cut;
        // a run of samples for each part, `data` where the first one's octets lie
        let traf = |id: u32, at: u32, runs: &[(i32, &[u32])]| {
            if runs.iter().all(|(_, flags)| flags.is_empty()) {
                return Vec::new();
            }
            let mut body = boxed(b"tfhd", &be32(&[0x0002_0000, id]));
            if *timed {
                body.extend(full(b"tfdt", &be32(&[at])));
            }
            for (data, flags) in runs {
                let head = be32(&[0x0000_0401, flags.len() as u32, *data as u32]);
                body.extend(boxed(b"trun", &[head, be32(flags)].concat()));
            }
            boxed(b"traf", &body)
        };
        let shown: Vec<u32> = pictures
            .clone()
            .map(|n| if self.keys.contains(&n) { 0x0200_0000 } else { 0x0101_0000 })
            .collect();
        let heard = vec![0x0200_0000; packets.len()];
        let half = if self.laid == Laid::Turned { shown.len() / 2 } else { shown.len() };
        let (first, last) = shown.split_at(half);
        let octets = |pictures: usize| (pictures * self.size) as i32;
        let gap = if self.laid == Laid::Apart { 8 } else { 0 };
        let moof = |data: i32| {
            let sound = data + octets(shown.len()) + gap;
            let at = self.start + pictures.start * PICTURE;
            let turned = [(data + octets(last.len()), first), (data, last)];
            let runs = if last.is_empty() { &turned[..1] } else { &turned[..] };
            let mut body = traf(1, at, runs);
            let at = self.start * 48 + packets.start * PACKET;
            body.extend(traf(2, at, &[(sound, &heard)]));
            boxed(b"moof", &body)
        };
        let (first, last) = (pictures.start, pictures.start + half as u32);
        let stored = (last..pictures.end).chain(first..last);
        let shown: Vec<u8> = stored.flat_map(|n| sample(b'V', n, self.size)).collect();
        let heard: Vec<u8> = packets.clone().flat_map(|n| sample(b'A', n, SIZE)).collect();
        let behind = moof(0).len() as i32 + 8;
        match self.laid {
            Laid::Behind | Laid::Turned => {
                [moof(behind), boxed(b"mdat", &[shown, heard].concat())].concat()
            }
            Laid::Apart => [moof(behind), boxed(b"mdat", &shown), boxed(b"mdat", &heard)].concat(),
            Laid::Ahead => {
                let data = [shown, heard].concat();
                [boxed(b"mdat", &data), moof(-(data.len() as i32))].concat()
            }
        }
    }

    fn sidx(&self, cuts: &[Cut], fragments: &[Vec<u8>]) -> Vec<u8> {
        let from = self.start + cuts[0].pictures.start * PICTURE;
        let mut sidx = be32(&[1, 1000, from, 0, fragments.len() as u32]);
        for (fragment, cut) in fragments.iter().zip(cuts) {
            let key = self.keys.iter().find(|key| cut.pictures.contains(key));
            let sap = match (key.map(|key| key - cut.pictures.start), self.listed) {
                (Some(0), _) | (_, Listed::SidxAll) => 0x9000_0000,
                (Some(into), Listed::SidxDeltas) => 0x1000_0000 + into * PICTURE,
                (Some(_), Listed::SidxWrong) => 0x1000_0000,
                _ => 0,
            };
            let lasts = cut.pictures.len() as u32 * PICTURE;
            sidx.extend(be32(&[fragment.len() as u32, lasts, sap]));
        }
        full(b"sidx", &sidx)
    }

    fn made(self) -> Made {
        let mut file = self.head();
        let head = file.len();
        let mut at = Vec::new();
        for cuts in self.cuts.chunks(self.segment) {
            let fragments: Vec<Vec<u8>> = cuts.iter().map(|cut| self.fragment(cut)).collect();
            if !matches!(self.listed, Listed::Nowhere | Listed::Mfra | Listed::MfraAll) {
                file.extend(self.sidx(cuts, &fragments));
            }
            for fragment in &fragments {
                at.push(file.len() as u32);
                file.extend(fragment);
            }
        }
        if matches!(self.listed, Listed::Mfra | Listed::MfraAll) {
            let tfra = |id: u32, rows: Vec<[u32; 2]>| {
                let mut tfra = be32(&[id, 0, rows.len() as u32]);
                rows.iter().for_each(|row| tfra.extend([&be32(row)[..], &[1, 1, 1]].concat()));
                full(b"tfra", &tfra)
            };
            let cuts = || self.cuts.iter().zip(&at);
            let shown = cuts().filter_map(|(cut, at)| {
                let mut keys = self.keys.iter().copied();
                let key = match self.listed {
                    Listed::MfraAll => (!cut.pictures.is_empty()).then_some(cut.pictures.start),
                    _ => keys.find(|key| cut.pictures.contains(key)),
                };
                Some([key? * PICTURE, *at])
            });
            let heard = cuts().filter(|(cut, _)| !cut.packets.is_empty());
            let mut tables = tfra(1, shown.collect());
            tables.extend(tfra(
                2,
                heard.map(|(cut, at)| [cut.packets.start * PACKET, *at]).collect(),
            ));
            let mfro = full(b"mfro", &be32(&[tables.len() as u32 + 24]));
            file.extend(boxed(b"mfra", &[tables, mfro].concat()));
        }
        Made { film: self, file, head }
    }
}

/// The numbers of the pictures and of the packets that went out, each with its stamp.
type Out = [Vec<(u32, u64)>; 2];

fn picture(n: u32) -> (u32, u64) {
    (n, u64::from(n * PICTURE) * MS)
}

fn packet(n: u32) -> (u32, u64) {
    (n, u64::from(n * PACKET) * 1_000_000_000 / 48_000)
}

impl Made {
    /// The tables as an open reads them, off the head and the tail.
    fn tables(&self) -> Tables {
        let len = self.file.len() as u64;
        let head = &self.file[..self.head + 400.min(self.file.len() - self.head)];
        let at = TailAt::new(len, frag::sidx_chain(head));
        let mut at = at.keyed(Tables::keyed_track(head));
        let tail = profluens_core::fetch::drive_slice(&mut at, &self.file).unwrap();
        let mut tables = Tables::resolve(head, &tail.mfra, Limits::default()).expect("resolves");
        tables.last_fragment(&tail.moof);
        tables.second_fragment(tail.second_at, &tail.second);
        tables.sidx_chain(&tail, len);
        tables
    }

    /// The pictures from the last key at or before `ms` on, the sound from its preroll on.
    fn due(&self, ms: u32) -> Out {
        let (pictures, packets) = (
            self.film.cuts.iter().map(|cut| cut.pictures.end).max().unwrap(),
            self.film.cuts.iter().map(|cut| cut.packets.end).max().unwrap(),
        );
        let (start, ms) = (self.film.start, ms - self.film.start);
        let on = |(n, at): (u32, u64)| (n, at + u64::from(start) * MS);
        let key = self.film.keys.iter().rev().find(|key| **key * PICTURE <= ms).unwrap();
        // the one packet ahead that AAC warms up on
        let heard = (ms * 48).saturating_sub(PACKET) / PACKET;
        [
            (*key..pictures).map(picture).map(on).collect(),
            (heard..packets).map(packet).map(on).collect(),
        ]
    }

    /// What a reader the seek restarts puts out, fed `chunk` bytes a time.
    fn read(&self, ms: u32, chunk: usize) -> Out {
        let mut reader = Mp4Reader::shared(Arc::new(self.tables()));
        let point = u64::from(ms) * MS;
        let restart = reader.tables().restart(point, point, &|_| true);
        reader.seek_stream(restart.to_byte, Some(point), point);
        let mut out = Out::default();
        for piece in self.file[restart.to_byte as usize..].chunks(chunk) {
            reader.push_bytes(piece);
            drain(&mut reader, &mut out);
        }
        reader.finish();
        drain(&mut reader, &mut out);
        assert_eq!(reader.take_error(), None);
        out
    }

    /// Plays `first` pictures and some through the element, seeks, and gives what went out behind
    /// the flush. None where the player stays in the group it is in.
    fn play(&self, pulled: bool, first: usize, ms: u32) -> Option<Out> {
        self.play_on(pulled, &[(first, ms)])
    }

    /// [`Self::play`] with a seek for each of `seeks`, counted from the one before.
    fn play_on(&self, pulled: bool, seeks: &[(usize, u32)]) -> Option<Out> {
        let clock = MockClock::new();
        let shared: Arc<dyn Clock> = Arc::new(clock.clone());
        let mut p = Pipeline::with(DebugSpec::parse("warn"), false, Arc::clone(&shared));
        p.set_select_all(false);
        let file = Arc::from(self.file.as_slice());
        let src = p.add(MemSrc { file, offer: pulled, at: 0 });
        let demux = p.add(Mp4Demux::resolved(Mp4Reader::shared(Arc::new(self.tables()))));
        // small, so the read is still in the first group when the seek comes
        p.set_element_pool_bytes(src, 4 << 10, 4, 16 << 10);
        p.set_element_pool_bytes(demux, 16 << 10, 16, 32 << 10);
        p.link(src.src(OUT), demux.sink(Mp4Demux::IN)).unwrap();
        p.preroll().unwrap();
        let out: Arc<Mutex<Seen>> = Arc::default();
        for n in 0..2 {
            let pad = p.select(demux, n).unwrap();
            let sink = p.add(RecSink { pad: n as usize, out: Arc::clone(&out) });
            p.link(demux.src(pad), sink.sink(SinkPad(0))).unwrap();
        }
        let mut run: Stepped = p.step(Arc::clone(&shared)).unwrap();
        let mut sought = 0usize;
        for _ in 0..1_000_000u64 {
            let due = |seen: &Seen, first: usize| {
                seen.flushes == [sought as u32; 2] && seen.numbers[0].len() > first
            };
            if let Some(&(first, ms)) = seeks.get(sought)
                && due(&out.lock().unwrap(), first)
            {
                p.control().seek(Timestamp(u64::from(ms) * MS), SeekMode::Accurate).unwrap();
                sought += 1;
            }
            run.service();
            let Some(group) = (0..run.groups()).find(|group| run.ready(*group)) else {
                let Some(to) = run.next_deadline() else { break };
                if to > clock.now() {
                    clock.advance(Timestamp(to.0 - clock.now().0));
                }
                continue;
            };
            run.pass(group).expect("a pass");
        }
        let _ = run.finish();
        let seen = out.lock().unwrap();
        assert_eq!(sought, seeks.len(), "the seeks came before the end");
        (seen.flushes == [sought as u32; 2]).then(|| seen.numbers.clone())
    }

    /// Every way to run a seek to `ms` gives what the file means.
    fn assert_seeks(&self, points: &[u32]) {
        let listed = self.film.listed;
        for &ms in points {
            let due = self.due(ms);
            for chunk in [1 << 20, 4000, 97] {
                assert_eq!(self.read(ms, chunk), due, "{listed:?} to {ms} ms in {chunk} bytes");
            }
            let texted = Film { text: true, ..self.film.clone() }.made();
            for (film, pulled) in [(self, false), (&texted, true)] {
                let Some(out) = film.play(pulled, 2, ms) else {
                    let index = film.tables().seek_index(&|_| true);
                    let named = |entry: &&IndexEntry| entry.time_ns <= u64::from(ms) * MS;
                    let before = index.entries.iter().filter(named).count();
                    assert_eq!(before, 1, "no seek to {ms} ms");
                    continue;
                };
                assert_eq!(out, due, "{listed:?} pulled {pulled} to {ms} ms");
            }
        }
    }
}

fn drain(reader: &mut Mp4Reader, out: &mut Out) {
    while let Some(sample) = reader.next_sample() {
        let at = reader.tracks()[sample.track_index].stamp_ns(sample.pts);
        out[sample.track_index].push((number(sample.payload.data()), at));
    }
}

fn number(data: &[u8]) -> u32 {
    u32::from_be_bytes(data[..4].try_into().unwrap())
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

/// Serves the ranges asked, or pushes the file from byte `at` on.
struct MemSrc {
    file: Arc<[u8]>,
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
        assert_eq!(ctx.pulled(OUT), self.offer);
        if !self.offer {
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

/// What the pads saw behind their last flush.
#[derive(Default)]
struct Seen {
    numbers: Out,
    flushes: [u32; 2],
}

struct RecSink {
    pad: usize,
    out: Arc<Mutex<Seen>>,
}

impl Element for RecSink {
    fn desc(&self) -> &'static ElementDesc {
        &SINK
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(buf) = inputs.pop() {
            if !buf.flags.contains(BufferFlags::HEADER) {
                let number = number(buf.memory.data());
                let at = buf.pts.nanos().expect("a stamp");
                self.out.lock().unwrap().numbers[self.pad].push((number, at));
            }
        }
        Ok(Flow::Ok)
    }

    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if matches!(event, Event::FlushStart) {
            let mut seen = self.out.lock().unwrap();
            seen.numbers[self.pad].clear();
            seen.flushes[self.pad] += 1;
        }
        Ok(())
    }
}

/// Groups of 20 pictures in fragments of 5, so three of four fragments start with pictures that
/// need one before them.
#[test]
fn a_seek_into_a_group_over_several_fragments_starts_at_its_key() {
    for listed in [Listed::Nowhere, Listed::Mfra] {
        let film = Film::even(60, 20, 5, listed).made();
        film.assert_seeks(&[0, 700, 1_950, 2_000, 3_950, 4_050, 5_600, 5_950]);
    }
}

/// Groups of 80 MiB, more than is held back. One the index names as the last before the point goes
/// out from its key, where nothing says so the pictures start at the next key.
#[test]
fn a_group_too_large_to_hold_goes_out_where_the_index_names_it() {
    for (listed, first) in [(Listed::Mfra, 20), (Listed::Nowhere, 40)] {
        let mut film = Film::even(45, 20, 5, listed);
        film.size = 4 << 20;
        let film = film.made();
        let [shown, heard] = film.read(3_950, 1 << 20);
        assert_eq!(shown, (first..45).map(picture).collect::<Vec<_>>(), "{listed:?}");
        assert_eq!(heard, film.due(3_950)[1], "{listed:?}");
    }
}

/// A group of more pictures than are held, of four bytes each. Once the file was read its own keys
/// say that none comes past the one the group starts at.
#[test]
fn a_group_of_too_many_pictures_to_hold_goes_out_where_its_last_key_is_known() {
    let (gop, all) = (400_000, 401_000);
    let film = |listed| {
        let mut film = Film::even(all, gop, gop / 4, listed);
        film.cuts.iter_mut().for_each(|cut| cut.packets = 0..0);
        film.size = 4;
        film.made()
    };
    let shown = |seen: &Out| (seen[0].first().map(|one| one.0), seen[0].len() as u32);
    let ms = gop * PICTURE - 50;
    assert_eq!(shown(&film(Listed::Mfra).read(ms, 1 << 20)), (Some(0), all));
    let film = film(Listed::Nowhere);
    assert_eq!(shown(&film.read(ms, 1 << 20)), (Some(gop), all - gop));

    let mut reader = Mp4Reader::shared(Arc::new(film.tables()));
    let point = u64::from(ms) * MS;
    for (sought, count) in [(false, all), (true, all)] {
        let from = if sought { film.head } else { 0 };
        if sought {
            reader.seek_stream(from as u64, Some(point), point);
        }
        let mut out = Out::default();
        for piece in film.file[from..].chunks(1 << 20) {
            reader.push_bytes(piece);
            drain(&mut reader, &mut out);
        }
        assert_eq!(shown(&out), (Some(0), count), "sought {sought}");
    }
}

/// The sound goes on where it was when the source goes back for it, and the pictures held for the
/// point of the seek before are neither lost nor doubled.
#[test]
fn a_track_that_joins_while_a_group_is_held_leaves_it_whole() {
    let film = Film::even(60, 20, 5, Listed::Nowhere).made();
    let (ms, whole) = (3_700u32, film.due(3_700));
    let point = u64::from(ms) * MS;
    let cut = film.file.windows(4).enumerate().filter(|(_, kind)| kind == b"moof").nth(6);
    let cut = cut.unwrap().0 + 4000;
    let mut reader = Mp4Reader::shared(Arc::new(film.tables()));
    reader.select(1, false);
    let restart = reader.tables().restart(point, point, &|_| true).to_byte;
    reader.seek_stream(restart, Some(point), point);
    let mut out = Out::default();
    for (join, bytes) in [(false, restart as usize..cut), (true, restart as usize..film.file.len())]
    {
        if join {
            assert_eq!(out, Out::default(), "the group is still held");
            reader.rejoin(1, restart, point);
        }
        for piece in film.file[bytes].chunks(500) {
            reader.push_bytes(piece);
            drain(&mut reader, &mut out);
        }
    }
    assert_eq!(out, whole);
}

/// A reference that states no access point is no place to restart, one that states it later in
/// its fragment is from there on. One whose states cannot be true is from its end on.
#[test]
fn a_seek_restarts_where_the_sidx_states_an_access_point() {
    for listed in [Listed::Sidx, Listed::SidxDeltas, Listed::SidxWrong] {
        Film::even(60, 20, 5, listed)
            .made()
            .assert_seeks(&[700, 1_950, 2_000, 3_950, 4_050, 5_950]);
    }
    for listed in [Listed::SidxDeltas, Listed::SidxWrong] {
        let film = Film::even(63, 20, 7, listed).made();
        film.assert_seeks(&[700, 1_950, 2_000, 2_050, 2_800, 3_950, 4_000, 4_250, 5_950]);
        let index = film.tables().seek_index(&|_| true);
        let named: Vec<u64> = index.entries.iter().map(|entry| entry.time_ns / MS).collect();
        match listed {
            Listed::SidxDeltas => assert_eq!(named, [0, 2_000, 4_000, 6_000]),
            _ => assert_eq!(named.len(), 4, "{named:?}"),
        }
    }
}

/// A list whose references state nothing at all is taken as one that leaves it out.
#[test]
fn a_sidx_that_states_no_access_point_at_all_still_lists_its_fragments() {
    let mut film = Film::even(60, 20, 20, Listed::Sidx);
    let keys = std::mem::take(&mut film.keys);
    let mut bare = film.clone().made();
    film.keys = keys;
    let film = film.made();
    let from = |file: &[u8]| file.windows(4).position(|kind| kind == b"moof").unwrap();
    let (bare_at, film_at) = (from(&bare.file), from(&film.file));
    assert_eq!(bare_at, film_at);
    bare.file.splice(bare_at.., film.file[film_at..].iter().copied());
    bare.film = film.film.clone();
    assert_eq!(bare.tables().fragments(), film.tables().fragments());
    bare.assert_seeks(&[700, 2_000, 3_950, 5_950]);
}

/// A `sidx` whose first reference states no access point says nothing of what is shown before the
/// one it does state. A seek there lands where the movie starts and not past its target.
#[test]
fn a_seek_ahead_of_the_first_access_point_stated_starts_at_the_first_fragment() {
    let mut film = Film::even(60, 10, 10, Listed::Sidx).made();
    // the flags of the first reference
    let sap = film.head + 8 + 4 + 20 + 8;
    assert_eq!(film.file[sap..sap + 4], 0x9000_0000u32.to_be_bytes());
    film.file[sap..sap + 4].fill(0);
    let index = film.tables().seek_index(&|_| true);
    let first: Vec<u64> = index.entries.iter().take(2).map(|key| key.time_ns).collect();
    assert_eq!(first, [0, 1000 * MS]);
    film.assert_seeks(&[700, 1_950, 5_950]);
}

/// An `mfra` that names the fragments the other way round is not of its file, which is read as one
/// without.
#[test]
fn a_seek_in_a_movie_whose_mfra_runs_backwards_lands_right() {
    let mut film = Film::even(60, 10, 5, Listed::Mfra).made();
    let rows = film.file.windows(4).position(|kind| kind == b"tfra").unwrap() + 4 + 16;
    let offset = |n: usize| rows + 11 * n + 4;
    let named: Vec<[u8; 4]> =
        (0..6).map(|n| film.file[offset(n)..offset(n) + 4].try_into().unwrap()).collect();
    for (n, at) in named.iter().rev().enumerate() {
        film.file[offset(n)..offset(n) + 4].copy_from_slice(at);
    }
    assert_eq!(film.tables().fragments(), []);
    film.assert_seeks(&[700, 1_950, 3_950, 5_950]);
}

/// Nothing states a decode time but the lists, each a time of its own, so a restart takes it from
/// them, from the fragments walked, or reads from the start.
#[test]
fn a_seek_in_a_movie_without_decode_times_keeps_its_stamps() {
    let points = [0, 700, 1_950, 2_000, 3_950, 4_050, 5_950];
    for listed in [Listed::Nowhere, Listed::Mfra, Listed::Sidx] {
        for cut in [5, 20] {
            let mut film = Film::even(60, 20, cut, listed);
            film.cuts.iter_mut().for_each(|cut| cut.timed = false);
            let film = film.made();
            film.assert_seeks(&points);
            for (first, ms) in [(45, 700), (45, 2_450), (30, 4_450)] {
                let out = film.play(false, first, ms).unwrap_or_else(|| film.due(ms));
                assert_eq!(out, film.due(ms), "{listed:?} to {ms} ms from {first}");
            }
        }
    }
}

/// The first fragment of a segment states its times alone, as MP4Box writes them. The `sidx` times
/// the pictures and not the sound, so a restart goes to the start of a segment.
#[test]
fn a_seek_among_fragments_without_decode_times_restarts_at_a_segment() {
    // the last fragment starts a segment too, so it does not tell of the others
    for (cut, cuts, segment, size) in [(20, 7, 3, 40_000), (5, 25, 6, 4 * SIZE)] {
        let mut film = Film::even(cut * cuts, 20, cut, Listed::Sidx);
        (film.segment, film.size) = (segment, size);
        for (n, cut) in film.cuts.iter_mut().enumerate() {
            cut.timed = n % segment == 0;
        }
        let film = film.made();
        // sought before and after the second fragment is read
        for first in [2, 45] {
            for ms in [7_450, 9_950, 11_000] {
                let out = film.play(false, first, ms).expect("a seek");
                assert_eq!(out, film.due(ms), "to {ms} ms from {first}, {segment} a segment");
            }
        }
    }
}

/// A seek that lands on the start of a segment read a fragment that states its times. That says
/// nothing of the others, so one right behind it goes back to such a start too.
#[test]
fn a_seek_right_behind_one_to_the_start_of_a_segment_restarts_at_a_segment() {
    let (cut, segment) = (20, 3);
    let mut film = Film::even(cut * 7, 20, cut, Listed::SidxDeltas);
    // a second into a fragment, so the sound of a key lies in it too
    film.keys = std::iter::once(0).chain((1..7).map(|n| n * cut + 10)).collect();
    (film.segment, film.size) = (segment, 40_000);
    // the sound of a fragment starts a few packets behind its pictures
    let shifted = |packet: u32| if packet == 0 { 0 } else { packet + 4 };
    let all = film.cuts.last().expect("a fragment").packets.end;
    for (n, cut) in film.cuts.iter_mut().enumerate() {
        cut.timed = n % segment == 0;
        cut.packets = shifted(cut.packets.start)..shifted(cut.packets.end).min(all);
    }
    let film = film.made();
    for ms in [9_950, 11_000] {
        let out = film.play_on(false, &[(2, 7_500), (0, ms)]).expect("two seeks");
        assert_eq!(out, film.due(ms), "to {ms} ms");
    }
}

/// The sound of a fragment starts 30 packets behind its pictures, the 0.6 s ahead of it lie in the
/// fragment before. Nothing lists the sound but the `mfra`.
#[test]
fn a_seek_reaches_sound_stored_with_earlier_pictures() {
    for listed in [Listed::Nowhere, Listed::Sidx, Listed::Mfra] {
        let mut film = Film::even(60, 5, 5, listed);
        let last = film.cuts.len() - 1;
        for (n, cut) in film.cuts.iter_mut().enumerate() {
            let shifted = |packet: u32| if packet == 0 { 0 } else { packet + 30 };
            let end = if n == last { cut.packets.end } else { shifted(cut.packets.end) };
            cut.packets = shifted(cut.packets.start).min(end)..end;
        }
        film.made().assert_seeks(&[0, 700, 1_950, 2_000, 2_100, 3_950, 4_050, 5_200]);
    }
}

/// The first fragment lies past the head behind media of the `moov`. The last one tells what the
/// `mfra` states of the sound then, the times of the list went unused.
#[test]
fn the_last_fragment_vouches_for_the_list_where_the_first_lies_past_the_head() {
    let mut film = Film::even(60, 5, 5, Listed::Mfra);
    for cut in film.cuts.iter_mut().skip(1) {
        cut.packets = cut.packets.start + 30..cut.packets.end + 30;
    }
    film.cuts[0].packets.end += 30;
    let made = film.made();
    let head = &made.file[..made.head];
    let mut at = TailAt::new(made.file.len() as u64, None);
    let tail = profluens_core::fetch::drive_slice(&mut at, &made.file).unwrap();
    let mut tables = Tables::resolve(head, &tail.mfra, Limits::default()).expect("resolves");
    let restarts = |tables: &Tables| -> Vec<u64> {
        let points = [700, 2_100, 3_950, 5_200].map(|ms| ms * MS);
        points.map(|point| tables.restart(point, point, &|_| true).to_byte).to_vec()
    };
    let unread = restarts(&tables);
    tables.last_fragment(&tail.moof);
    let due = restarts(&made.tables());
    assert_ne!(unread, due, "the list has to matter");
    assert_eq!(restarts(&tables), due);
}

/// The sound of a stretch comes in a fragment of its own, ahead of that of its pictures.
#[test]
fn a_seek_reaches_sound_in_a_fragment_ahead_of_its_pictures() {
    for listed in [Listed::Nowhere, Listed::Mfra] {
        Film::even(60, 10, 10, listed)
            .parted()
            .made()
            .assert_seeks(&[0, 700, 1_950, 2_000, 2_100, 3_950, 4_050, 5_200]);
    }
}

/// Every fragment is listed as if it started with a key, as ffmpeg writes those it cuts by time.
/// The last fragment read at open tells for an `mfra`, the first fragments read for a `sidx`.
#[test]
fn a_seek_past_fragments_listed_without_a_key_starts_at_the_key_before() {
    for keys in [vec![0, 20, 40], vec![0, 23, 48]] {
        for listed in [Listed::MfraAll, Listed::SidxAll] {
            let film = Film { keys: keys.clone(), ..Film::even(60, 20, 5, listed) }.made();
            for ms in [700, 1_950, 2_100, 2_450, 3_950, 4_050, 4_900, 5_950] {
                for (first, pulled) in [(12, false), (45, false)] {
                    let Some(out) = film.play(pulled, first, ms) else { continue };
                    assert_eq!(out, film.due(ms), "{listed:?} {keys:?} to {ms} ms from {first}");
                }
            }
            if listed == Listed::MfraAll {
                film.assert_seeks(&[2_100, 2_450, 3_950, 4_050, 4_900, 5_950]);
            }
        }
    }
}

/// The last fragment starts with a key where the others an `mfra` lists do not all. The second one
/// read at open tells, and a list that is right costs no way back.
#[test]
fn a_last_fragment_with_a_key_does_not_vouch_for_the_others_listed() {
    let film = Film::even(45, 20, 5, Listed::MfraAll).made();
    film.assert_seeks(&[700, 1_950, 2_450, 3_950, 4_450]);
    let restart = |film: &Made| film.tables().restart(4_450 * MS, 4_450 * MS, &|_| true).at_ns;
    assert_eq!(restart(&film), 0, "a key less than its reach before may be any");
    let right = Film::even(45, 5, 5, Listed::MfraAll).made();
    assert_eq!(restart(&right), 4_000 * MS);
}

/// A row that states another time than the fragment holds, FFmpeg wrote decode times once, is no
/// key's either where the fragment has none.
#[test]
fn a_second_fragment_without_a_key_tells_whatever_time_its_row_states() {
    let film = Film::even(45, 20, 5, Listed::MfraAll).made();
    let head = &film.file[..film.head];
    let at = TailAt::new(film.file.len() as u64, None).keyed(Tables::keyed_track(head));
    let mut tail = profluens_core::fetch::drive_slice(&mut { at }, &film.file).unwrap();
    let tfdt = tail.second.windows(4).position(|kind| kind == b"tfdt").unwrap();
    tail.second[tfdt + 8..tfdt + 12].copy_from_slice(&9_000u32.to_be_bytes());
    let mut tables = Tables::resolve(head, &tail.mfra, Limits::default()).expect("resolves");
    let restart = |tables: &Tables| tables.restart(4_450 * MS, 4_450 * MS, &|_| true).at_ns;
    assert_eq!(restart(&tables), 4_000 * MS);
    tables.second_fragment(tail.second_at, &tail.second);
    assert_eq!(restart(&tables), 0);
}

/// The packet up at the start of a fragment's pictures is the last of the fragment before, by the
/// times the sound's own list states.
#[test]
fn a_seek_between_a_fragments_pictures_and_its_sound_starts_in_the_fragment_before() {
    // the sound of the fragment at 1000 ms starts at 1002.7 ms, a packet warms the decoder up
    Film::even(30, 10, 10, Listed::Mfra).made().assert_seeks(&[1_021, 1_022, 1_023, 1_025]);
}

/// The `mfra` counts from the first picture, which the fragments show at 3 s. The first fragment
/// tells.
#[test]
fn a_seek_by_a_list_of_other_times_lands_by_those_of_the_fragments() {
    let film = Film { start: 3_000, ..Film::even(60, 20, 10, Listed::Mfra) }.made();
    film.assert_seeks(&[3_000, 3_700, 5_100, 6_950, 7_050]);
}

/// The samples of a fragment lie where its runs say (8.8.8), in an `mdat` ahead of the `moof`, in
/// several behind it, or not in the order they are decoded.
#[test]
fn a_seek_finds_the_samples_wherever_a_fragment_stores_them() {
    for laid in [Laid::Behind, Laid::Ahead, Laid::Apart, Laid::Turned] {
        for listed in [Listed::Nowhere, Listed::Sidx, Listed::Mfra] {
            // an `mfra` names the `moof`, a restart there is past data ahead of it
            if (laid, listed) == (Laid::Ahead, Listed::Mfra) {
                continue;
            }
            let film = Film { laid, ..Film::even(120, 12, 12, listed) };
            film.made().assert_seeks(&[1500, 2300]);
        }
    }
}

/// Played from the start, every sample goes out once and in the order of its track.
#[test]
fn a_movie_plays_whole_wherever_its_fragments_store_the_samples() {
    for laid in [Laid::Behind, Laid::Ahead, Laid::Apart, Laid::Turned] {
        let film = Film { laid, ..Film::even(60, 12, 7, Listed::Nowhere) }.made();
        for chunk in [1 << 20, 4000, 97, 1] {
            assert_eq!(film.read(0, chunk), film.due(0), "{laid:?} in {chunk} bytes");
        }
    }
}
