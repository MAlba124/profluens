//! `mkvdemux` played pushed and pulled through damage, trailing garbage, truncation, seeks sent
//! before the stream head was read, and Block timing.

#![cfg(all(feature = "mkv_demux", feature = "mkv_mux"))]
// Test fixtures and a test rig, not an element.
#![allow(clippy::disallowed_methods)]

use std::ops::Range;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use profluens_codec_parsers::record::nal_head_from_config;
use profluens_containers::mkv::ebml::{self, ReadError, id};
use profluens_containers::mkv::{MatroskaReader, MkvDemux, Parsed};
use profluens_containers::mp4::Mp4Reader;
use profluens_core::batch::Inputs;
use profluens_core::buffer::BufferFlags;
use profluens_core::bus::BusMessage;
use profluens_core::clock::{Clock, MockClock};
use profluens_core::command::ALL;
use profluens_core::ctx::{Ctx, SeekTarget};
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::fetch::drive_slice;
use profluens_core::format::OfferDesc;
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::log::DebugSpec;
use profluens_core::pipeline::{Pipeline, SeekMode, Serves};
use profluens_core::time::Timestamp;
use profluens_probe::sniff::head::MkvHeadAt;

const MS: u64 = 1_000_000;
const S: u64 = 1_000_000_000;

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

/// Pushes `chunk` octets a pass, or serves ranges when pulled.
struct MemSrc {
    file: Arc<[u8]>,
    pull: bool,
    /// Where each read asked of it starts.
    asked: Arc<Mutex<Vec<u64>>>,
    /// The most octets one read asked for.
    most: Arc<AtomicU32>,
    pos: usize,
    stamp: Timestamp,
    chunk: usize,
    /// The first read from here is never answered.
    withholds: Range<u64>,
}

impl Element for MemSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC
    }

    fn preroll(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        ctx.publish_serves(Serves::FILE);
        Ok(())
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        ctx.publish_serves(Serves::FILE);
        if self.pull {
            ctx.offer_ranges(OUT);
        }
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        if ctx.pulled(OUT) {
            while let Some(ask) = ctx.next_ask(OUT) {
                let profluens_core::pull::Ask { offset, len, tag, mut buf } = ask;
                let from = offset.min(self.file.len() as u64) as usize;
                let n = (len as usize).min(self.file.len() - from).min(buf.memory.capacity());
                buf.memory.as_mut_full()[..n].copy_from_slice(&self.file[from..from + n]);
                buf.memory.set_len(n);
                self.asked.lock().unwrap().push(offset);
                if self.withholds.contains(&offset) {
                    self.withholds = 0..0;
                    continue;
                }
                self.most.fetch_max(len, Ordering::Relaxed);
                ctx.serve(OUT, tag, buf);
            }
            return Ok(if ctx.asks_over(OUT) { Flow::Eos } else { Flow::Ok });
        }
        if self.pos >= self.file.len() {
            return Ok(Flow::Eos);
        }
        let Some(mut buf) = ctx.try_alloc() else { return Ok(Flow::Ok) };
        let n = self.chunk.min(buf.memory.capacity()).min(self.file.len() - self.pos);
        buf.memory.as_mut_full()[..n].copy_from_slice(&self.file[self.pos..self.pos + n]);
        buf.memory.set_len(n);
        buf.pts = std::mem::replace(&mut self.stamp, Timestamp::NONE);
        ctx.out(OUT).push(buf);
        self.pos += n;
        Ok(Flow::Ok)
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if !matches!(event, Event::FlushStart) || ctx.pulled(OUT) {
            return Ok(());
        }
        let t = ctx.seek_target().unwrap_or(SeekTarget { to_byte: 0, at: Timestamp::ZERO });
        self.pos = t.to_byte.min(self.file.len() as u64) as usize;
        self.stamp = t.at;
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct Rec {
    pts: Option<u64>,
    dur: Option<u64>,
    key: bool,
    unheard: bool,
    padded: bool,
    until_next: bool,
    len: usize,
    first: u8,
    head: Vec<u8>,
}

struct RecSink {
    out: Arc<Mutex<Vec<Rec>>>,
    heads: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl Element for RecSink {
    fn desc(&self) -> &'static ElementDesc {
        &SINK
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(buf) = inputs.pop() {
            if buf.flags.contains(BufferFlags::HEADER) {
                self.heads.lock().unwrap().push(buf.memory.data().to_vec());
                continue;
            }
            self.out.lock().unwrap().push(Rec {
                pts: buf.pts.nanos(),
                dur: buf.duration.nanos(),
                key: buf.flags.contains(BufferFlags::KEYFRAME),
                unheard: buf.flags.contains(BufferFlags::DECODE_ONLY),
                padded: buf.flags.contains(BufferFlags::PADDED),
                until_next: buf.flags.contains(BufferFlags::UNTIL_NEXT),
                len: buf.memory.len(),
                first: buf.memory.data().first().copied().unwrap_or(0),
                head: buf.memory.data()[..buf.memory.len().min(4)].to_vec(),
            });
        }
        Ok(Flow::Ok)
    }
}

enum Seek {
    None,
    Bytes {
        to_byte: u64,
        at: Timestamp,
    },
    Time {
        to: Timestamp,
        mode: SeekMode,
    },
    /// To the key ahead of here, and again as the first read of the first Cluster gets no answer.
    Twice {
        to: Timestamp,
    },
}

struct Ran {
    frames: Vec<Rec>,
    heads: Vec<Vec<u8>>,
    /// Where each read of a pull starts.
    asked: Vec<u64>,
    most: u32,
    failed: bool,
    warnings: Vec<String>,
}

impl Ran {
    fn pts(&self) -> Vec<Option<u64>> {
        self.frames.iter().map(|f| f.pts).collect()
    }
}

/// Plays `file` through mkvdemux with the seek sent before the first pass.
fn play(file: &[u8], pull: bool, chunk: usize, seek: Seek) -> Ran {
    play_to(file, pull, chunk, 0, seek)
}

/// [`play`] with the seek sent once `shown` frames are out, or [`AHEAD`] of the first.
fn play_to(file: &[u8], pull: bool, chunk: usize, shown: usize, seek: Seek) -> Ran {
    play_known(file, None, (pull, chunk), shown, seek)
}

/// Everything ahead of the sinks done, which have had no pass yet.
const AHEAD: usize = usize::MAX;

/// [`play_to`] of a file known to be `len` octets long.
fn play_known(file: &[u8], len: Option<u64>, how: (bool, usize), shown: usize, seek: Seek) -> Ran {
    play_by(headed(file, len), file, how, shown, seek, None)
}

/// [`play_to`] of the pads `only` names, the length of the file told or not.
fn play_as(
    (file, told): (&[u8], bool),
    how: (bool, usize),
    shown: usize,
    seek: Seek,
    only: Option<&[usize]>,
) -> Ran {
    play_by(headed(file, told.then_some(file.len() as u64)), file, how, shown, seek, only)
}

/// A demuxer given what lies ahead of the first Cluster of `file`.
fn headed(file: &[u8], len: Option<u64>) -> MkvDemux {
    let cl = file.windows(4).position(|w| w == id::CLUSTER).unwrap_or(file.len());
    let demux = MkvDemux::new(file[..cl].to_vec());
    match len {
        Some(len) => demux.with_len(len),
        None => demux,
    }
}

/// [`play_as`] by a demuxer made for `file`.
fn play_by(
    demux: MkvDemux,
    file: &[u8],
    (pull, chunk): (bool, usize),
    mut shown: usize,
    seek: Seek,
    only: Option<&[usize]>,
) -> Ran {
    let withholds = match seek {
        Seek::Twice { .. } => {
            let cluster = file.windows(4).position(|octets| octets == id::CLUSTER).unwrap() as u64;
            cluster..cluster + 1
        }
        _ if shown == AHEAD => file.len() as u64..u64::MAX,
        _ => 0..0,
    };
    let clock = MockClock::new();
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let mut p = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
    let (asked, most) = (Arc::new(Mutex::new(Vec::new())), Arc::new(AtomicU32::new(0)));
    let src = p.add(MemSrc {
        file: Arc::from(file),
        pull,
        asked: Arc::clone(&asked),
        most: Arc::clone(&most),
        pos: 0,
        stamp: Timestamp::NONE,
        chunk,
        withholds,
    });
    let demux = p.add(demux);
    p.set_element_pool(src, 1 << 20, 8);
    p.set_element_pool_bytes(demux, 64 << 10, 64, 64 << 20);
    p.link(src.src(OUT), demux.sink(MkvDemux::IN)).unwrap();
    let added = p.preroll().unwrap();
    let out = Arc::new(Mutex::new(Vec::new()));
    let heads = Arc::new(Mutex::new(Vec::new()));
    let linked = |pad: usize| only.is_none_or(|only| only.contains(&pad));
    for (_, a) in added.srcs.iter().enumerate().filter(|(pad, _)| linked(*pad)) {
        let sink = p.add(RecSink { out: Arc::clone(&out), heads: Arc::clone(&heads) });
        p.link(demux.src(a.pad), sink.sink(SinkPad(0))).unwrap();
    }
    let mut run = p.step(Arc::clone(&shared)).unwrap();
    let control = p.control();
    let mut seek = Some(seek);
    let (mut failed, mut idle) = (false, false);
    for passes in 0u64.. {
        if idle || out.lock().unwrap().len() >= shown {
            match seek.take() {
                Some(Seek::Bytes { to_byte, at }) => {
                    control.seek_bytes(at, &[(ALL, to_byte, at)]).unwrap();
                }
                Some(Seek::Time { to, mode }) => {
                    control.seek(to, mode).unwrap();
                }
                Some(Seek::Twice { to }) => {
                    control.seek(to, SeekMode::Keyframe).unwrap();
                    seek = Some(Seek::Time { to, mode: SeekMode::Keyframe });
                    shown = AHEAD;
                }
                Some(Seek::None) | None => {}
            }
        }
        assert!(passes < 2_000_000, "the run did not end");
        let holds = shown == AHEAD && seek.is_some();
        let groups = run.groups() - usize::from(holds);
        let ready: Vec<usize> = (0..groups).filter(|g| run.ready(*g)).collect();
        if ready.is_empty() {
            match run.next_deadline() {
                Some(at) if at > clock.now() => clock.advance(Timestamp(at.0 - clock.now().0)),
                Some(_) => {}
                None if seek.is_some() => idle = true,
                None => break,
            }
            continue;
        }
        if run.pass(ready[passes as usize % ready.len()]).is_err() {
            failed = true;
            break;
        }
    }
    let _ = run.finish();
    let mut warnings = Vec::new();
    while let Some(m) = p.bus().try_recv() {
        match m {
            BusMessage::Error { error, .. } => panic!("an error on the bus, {error}"),
            BusMessage::Warning { error, .. } => warnings.push(error.to_string()),
            _ => {}
        }
    }
    drop(p);
    let frames = Arc::try_unwrap(out).unwrap().into_inner().unwrap();
    let asked = asked.lock().unwrap().clone();
    let most = most.load(Ordering::Relaxed);
    let heads = heads.lock().unwrap().clone();
    Ran { frames, heads, asked, most, failed, warnings }
}

fn el(out: &mut Vec<u8>, eid: &[u8], body: &[u8]) {
    ebml::write_id(out, eid);
    ebml::write_size(out, body.len() as u64);
    out.extend_from_slice(body);
}

fn uint(eid: &[u8], v: u64) -> Vec<u8> {
    let mut o = Vec::new();
    ebml::write_uint(&mut o, eid, v);
    o
}

fn text(eid: &[u8], v: &str) -> Vec<u8> {
    let mut o = Vec::new();
    ebml::write_string(&mut o, eid, v);
    o
}

fn master(eid: &[u8], kids: &[Vec<u8>]) -> Vec<u8> {
    let mut o = Vec::new();
    el(&mut o, eid, &kids.concat());
    o
}

fn simple_block(track: u8, rel: i16, flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut b = vec![0x80 | track];
    b.extend_from_slice(&rel.to_be_bytes());
    b.push(flags);
    b.extend_from_slice(payload);
    let mut o = Vec::new();
    el(&mut o, id::SIMPLE_BLOCK, &b);
    o
}

fn cluster(tick: u64, blocks: &[Vec<u8>]) -> Vec<u8> {
    let mut kids = vec![uint(id::TIMESTAMP, tick)];
    kids.extend(blocks.iter().cloned());
    master(id::CLUSTER, &kids)
}

fn vp8_track() -> Vec<u8> {
    master(
        id::TRACK_ENTRY,
        &[
            uint(id::TRACK_NUMBER, 1),
            uint(id::TRACK_TYPE, 1),
            text(id::CODEC_ID, "V_VP8"),
            master(id::VIDEO, &[uint(id::PIXEL_WIDTH, 64), uint(id::PIXEL_HEIGHT, 48)]),
        ],
    )
}

/// EBML header, a Segment, Info and Tracks, then the Clusters. A `duration` in ticks sizes the
/// Segment so a time seek has a byte estimate.
fn file(scale: u64, duration: Option<f64>, tracks: &[Vec<u8>], clusters: &[Vec<u8>]) -> Vec<u8> {
    let mut f = master(id::EBML, &[text(id::DOC_TYPE, "matroska"), uint(id::DOC_TYPE_VERSION, 4)]);
    let mut info = uint(id::TIMESTAMP_SCALE, scale);
    if let Some(d) = duration {
        ebml::write_f64(&mut info, id::DURATION, d);
    }
    let mut body = master(id::INFO, &[info]);
    body.extend(master(id::TRACKS, tracks));
    clusters.iter().for_each(|c| body.extend_from_slice(c));
    ebml::write_id(&mut f, id::SEGMENT);
    match duration {
        Some(_) => ebml::write_size(&mut f, body.len() as u64),
        None => ebml::write_unknown_size(&mut f),
    }
    f.extend(body);
    f
}

/// Clusters of three 40 octet VP8 frames 10 ticks apart, the first a keyframe. A frame's octets
/// are its Cluster's index.
fn vp8_clusters(ticks_per_cluster: u64, count: usize) -> Vec<Vec<u8>> {
    (0..count)
        .map(|c| {
            let blocks: Vec<Vec<u8>> = (0..3)
                .map(|k| simple_block(1, k * 10, if k == 0 { 0x80 } else { 0 }, &[c as u8; 40]))
                .collect();
            cluster(c as u64 * ticks_per_cluster, &blocks)
        })
        .collect()
}

fn vp8_file(scale: u64, ticks_per_cluster: u64, count: usize) -> Vec<u8> {
    file(scale, None, &[vp8_track()], &vp8_clusters(ticks_per_cluster, count))
}

fn cluster_offsets(f: &[u8]) -> Vec<usize> {
    f.windows(4).enumerate().filter(|(_, w)| *w == id::CLUSTER).map(|(i, _)| i).collect()
}

/// Every mode, pushed in small chunks and in one push, and pulled.
const MODES: [(bool, usize); 3] = [(false, 64), (false, 1 << 20), (true, 0)];

fn clusters_seen(ran: &Ran) -> Vec<u8> {
    let mut seen: Vec<u8> = ran.frames.iter().map(|f| f.first).collect();
    seen.dedup();
    seen
}

#[test]
fn a_junk_octet_in_one_cluster_costs_that_cluster_alone() {
    let mut f = vp8_file(MS, 1000, 4);
    let at = cluster_offsets(&f);
    // A 0x00 inside the second Cluster's Timestamp, so it reads as a VINT wider than 8 octets.
    f.insert(at[1] + 4 + 1 + 3, 0x00);
    for (pull, chunk) in MODES {
        let ran = play(&f, pull, chunk, Seek::None);
        let how = format!("pull {pull} chunk {chunk}");
        assert!(!ran.failed, "{how}: the run failed");
        let seen = clusters_seen(&ran);
        assert_eq!(seen.first(), Some(&0), "{how}: {seen:?}");
        assert!(seen.ends_with(&[2, 3]), "{how}: the clusters past the damage play, {seen:?}");
        let tail: Vec<_> = ran.frames.iter().filter(|r| r.first >= 2).map(|r| r.pts).collect();
        let want: Vec<_> = [2000, 2010, 2020, 3000, 3010, 3020].map(|t| Some(t * MS)).into();
        assert_eq!(tail, want, "{how}");
        assert!(ran.warnings.iter().any(|w| w.contains("damaged")), "{how}: {:?}", ran.warnings);
    }
}

/// A reader must skip an element it does not know that fits its parent (RFC 9559 section 7).
#[test]
fn an_element_no_one_knows_in_a_sized_cluster_costs_nothing() {
    let want: Vec<_> =
        (0..4u64).flat_map(|c| (0..3).map(move |k| Some((c * 1000 + k * 10) * MS))).collect();
    for unknown in [&[0xCF][..], &[0x4F, 0xFF], &[0x1F, 0x4D, 0xBB, 0x01]] {
        // ahead of the blocks, between two and behind the last, one of them past a small push
        for (before, len) in [(0, 12), (1, 12), (1, 400), (3, 12)] {
            let clusters: Vec<Vec<u8>> = (0..4u8)
                .map(|c| {
                    let picture =
                        |k: i16| simple_block(1, k * 10, if k == 0 { 0x80 } else { 0 }, &[c]);
                    let mut blocks: Vec<Vec<u8>> = (0..3).map(picture).collect();
                    blocks.insert(before, binary(unknown, &vec![0xA3; len]));
                    cluster(u64::from(c) * 1000, &blocks)
                })
                .collect();
            let f = file(MS, Some(4000.0), &[vp8_track()], &clusters);
            for (pull, chunk) in MODES {
                let ran = play(&f, pull, chunk, Seek::None);
                let how = format!("{unknown:02X?} at {before}, pull {pull} chunk {chunk}");
                assert_eq!((ran.pts(), ran.failed), (want.clone(), false), "{how}");
                assert_eq!(ran.warnings, Vec::<String>::new(), "{how}");
            }
        }
    }
}

/// The same with Clusters of unknown size, as a stream has. Nothing near bounds it there, a known
/// element behind it tells it from damage.
#[test]
fn an_element_no_one_knows_in_a_cluster_of_unknown_size_costs_nothing() {
    let want: Vec<_> =
        (0..4u64).flat_map(|c| (0..3).map(move |k| Some((c * 1000 + k * 10) * MS))).collect();
    for unknown in [&[0xCF][..], &[0x4F, 0xFF], &[0x1F, 0x4D, 0xBB, 0x01]] {
        // ahead of the Timestamp too, and past the first window read
        for (before, len) in [(0, 12), (1, 12), (2, 400), (2, 20_000), (4, 12)] {
            let mut clusters = Vec::new();
            for index in 0..4u8 {
                let picture =
                    |k: i16| simple_block(1, k * 10, if k == 0 { 0x80 } else { 0 }, &[index]);
                let mut children = vec![uint(id::TIMESTAMP, u64::from(index) * 1000)];
                children.extend((0..3).map(picture));
                children.insert(before, binary(unknown, &vec![0xA3; len]));
                let mut open = Vec::new();
                ebml::write_id(&mut open, id::CLUSTER);
                ebml::write_unknown_size(&mut open);
                open.extend(children.concat());
                clusters.push(open);
            }
            for duration in [None, Some(4000.0)] {
                let f = file(MS, duration, &[vp8_track()], &clusters);
                for (pull, chunk) in MODES.into_iter().chain([(false, 1)]) {
                    if chunk == 1 && len > 400 {
                        continue;
                    }
                    let ran = play(&f, pull, chunk, Seek::None);
                    let how = format!("{unknown:02X?} of {len} at {before}, {pull} {chunk}");
                    assert_eq!((ran.pts(), ran.failed), (want.clone(), false), "{how}");
                    assert_eq!(ran.warnings, Vec::<String>::new(), "{how}");
                }
            }
        }
    }
}

/// A seek scans for the Cluster it starts at, whatever small element is ahead of the Timestamp.
#[test]
fn a_seek_finds_a_cluster_whose_timestamp_comes_second() {
    for ahead in [id::VOID, &[0x58, 0x54], &[0xCF]] {
        let clusters: Vec<Vec<u8>> = (0..4u8)
            .map(|index| {
                let picture = simple_block(1, 0, 0x80, &[index; 40]);
                let timestamp = uint(id::TIMESTAMP, u64::from(index) * 1000);
                master(id::CLUSTER, &[binary(ahead, &[0; 12]), timestamp, picture])
            })
            .collect();
        let f = file(MS, Some(4000.0), &[vp8_track()], &clusters);
        let to_byte = cluster_offsets(&f)[2] as u64;
        for (pull, chunk) in MODES {
            let seek = Seek::Bytes { to_byte, at: Timestamp(2 * S) };
            let ran = play(&f, pull, chunk, seek);
            let shown = ran.pts();
            assert!(shown.contains(&Some(2 * S)), "{ahead:02X?}, {pull} {chunk}, {shown:?}");
            assert_eq!(shown.last(), Some(&Some(3 * S)), "{ahead:02X?}, {pull} {chunk}");
        }
    }
}

#[test]
fn trailing_zeros_end_the_stream_like_its_end() {
    let mut f = vp8_file(MS, 1000, 4);
    f.extend(std::iter::repeat_n(0u8, 64));
    for (pull, chunk) in MODES {
        let ran = play(&f, pull, chunk, Seek::None);
        assert!(!ran.failed, "pull {pull} chunk {chunk}: the run failed");
        assert_eq!(ran.frames.len(), 12, "pull {pull} chunk {chunk}");
    }
}

#[test]
fn a_file_cut_inside_a_cluster_plays_up_to_the_cut() {
    let f = vp8_file(MS, 1000, 4);
    let at = cluster_offsets(&f);
    let cut = &f[..at[3] + 30];
    for (pull, chunk) in MODES {
        let ran = play(cut, pull, chunk, Seek::None);
        assert!(!ran.failed, "pull {pull} chunk {chunk}: the run failed");
        assert_eq!(clusters_seen(&ran), [0, 1, 2], "pull {pull} chunk {chunk}");
        assert_eq!(ran.frames.len(), 9, "pull {pull} chunk {chunk}");
    }
}

/// The octet and the Cluster ID behind it read as the head of an element longer than the file.
#[test]
fn a_junk_octet_ahead_of_the_last_cluster_costs_none_of_it() {
    let mut f = vp8_file(MS, 1000, 4);
    let last = cluster_offsets(&f)[3];
    f.insert(last, 0x50);
    for (pull, chunk) in MODES {
        let ran = play(&f, pull, chunk, Seek::None);
        assert!(!ran.failed, "pull {pull} chunk {chunk}: the run failed");
        assert_eq!(clusters_seen(&ran), [0, 1, 2, 3], "pull {pull} chunk {chunk}");
        assert_eq!(ran.frames.len(), 12, "pull {pull} chunk {chunk}");
        let said = ran.warnings.iter().any(|w| w.contains("damaged"));
        assert!(said, "pull {pull} chunk {chunk}: {:?}", ran.warnings);
    }
}

#[test]
fn a_bad_lace_costs_its_block_alone() {
    let mut clusters = vp8_clusters(1000, 4);
    let blocks: Vec<Vec<u8>> = (0..3)
        .map(|k| match k {
            // Xiph lacing of three frames whose sizes run past the block.
            1 => simple_block(1, 10, 0x02, &[2, 0xFF, 0xFF, 0x10, 1, 2]),
            _ => simple_block(1, k * 10, if k == 0 { 0x80 } else { 0 }, &[1; 40]),
        })
        .collect();
    clusters[1] = cluster(1000, &blocks);
    let f = file(MS, None, &[vp8_track()], &clusters);
    for (pull, chunk) in MODES {
        let ran = play(&f, pull, chunk, Seek::None);
        assert!(!ran.failed, "pull {pull} chunk {chunk}: the run failed");
        let pts = ran.pts();
        assert_eq!(pts.len(), 11, "pull {pull} chunk {chunk}: {pts:?}");
        assert!(!pts.contains(&Some(1010 * MS)), "pull {pull} chunk {chunk}: {pts:?}");
        assert!(ran.warnings.iter().any(|w| w.contains("damaged")), "{:?}", ran.warnings);
    }
}

/// TimestampScale 100 us and a Cluster every 2 s, the seek sent before the head was read.
#[test]
fn a_seek_before_the_head_was_read_stamps_by_the_file_scale() {
    let f = vp8_file(100_000, 20_000, 4);
    let at = cluster_offsets(&f);
    for (pull, chunk) in MODES {
        let how = format!("pull {pull} chunk {chunk}");
        let exact = Seek::Bytes { to_byte: at[2] as u64, at: Timestamp(4 * S) };
        let ran = play(&f, pull, chunk, exact);
        assert!(!ran.failed, "{how}: the run failed");
        let want: Vec<_> = [4000, 4001, 4002, 6000, 6001, 6002].map(|t| Some(t * MS)).into();
        assert_eq!(ran.pts(), want, "{how}");
        // An estimated byte inside the Cluster before resyncs to the next.
        let inside = Seek::Bytes { to_byte: at[2] as u64 - 20, at: Timestamp(5 * S) };
        let ran = play(&f, pull, chunk, inside);
        assert!(!ran.failed, "{how}: the run failed");
        assert_eq!(ran.pts(), want, "{how}: from a byte inside a Cluster");
    }
}

/// A sized Segment with a Duration and no Cues, so the byte is estimated. The seek coalesces
/// with the start in pull mode.
#[test]
fn a_time_seek_sent_before_the_first_pass_plays_from_a_cluster() {
    let f = file(MS, Some(12_000.0), &[vp8_track()], &vp8_clusters(2000, 6));
    for (pull, chunk) in MODES {
        let how = format!("pull {pull} chunk {chunk}");
        let ran =
            play(&f, pull, chunk, Seek::Time { to: Timestamp(7 * S), mode: SeekMode::Keyframe });
        assert!(!ran.failed, "{how}: the run failed");
        let first = ran.frames.first().unwrap_or_else(|| panic!("{how}: nothing played"));
        // pulled it aims back by a guess of the spacing, none read yet, for a keyframe before
        // the target, pushed it reads on from the estimated byte
        let near = |t: u64| if pull { (2 * S..=7 * S).contains(&t) } else { t >= 4 * S };
        assert!(first.key && first.pts.is_some_and(near), "{how}: {:?}", ran.pts());
        assert_eq!(ran.frames.last().and_then(|f| f.pts), Some(10_020 * MS), "{how}");
    }
}

/// A file that ends ahead of its Segment says so once, wherever it is cut and after a seek too.
/// One of no known length, one written on since and one whose Segment states no size say nothing.
#[test]
fn a_file_cut_short_says_so_once() {
    let whole = file(MS, Some(12_000.0), &[vp8_track()], &vp8_clusters(2000, 6));
    let clusters = cluster_offsets(&whole);
    let live = file(MS, None, &[vp8_track()], &vp8_clusters(2000, 6));
    let cuts = [whole.len() - 1, whole.len() - 60, clusters[5], clusters[5] + 3, clusters[3] + 40];
    for (pull, chunk) in MODES {
        let mode = (pull, chunk);
        let how = format!("pull {pull} chunk {chunk}");
        let known = |file: &[u8], len: usize| {
            play_known(file, Some(len as u64), mode, 0, Seek::None).warnings
        };
        for cut in cuts {
            let want = format!("it ends at octet {cut} and its Segment at {}", whole.len());
            let said = known(&whole[..cut], cut);
            assert!(said.len() == 1 && said[0].contains(&want), "{how} cut at {cut}: {said:?}");
            let none = play(&whole[..cut], pull, chunk, Seek::None);
            assert!(!none.warnings.iter().any(|said| said.contains("cut short")), "{how}");
            assert_eq!(known(&whole, cut), [""; 0], "{how} grown past {cut}");
        }
        let seek = Seek::Time { to: Timestamp(5 * S), mode: SeekMode::Keyframe };
        let said = play_known(&whole[..cuts[1]], Some(cuts[1] as u64), mode, 14, seek).warnings;
        assert_eq!(said.len(), 1, "{how} with a seek: {said:?}");
        // to the end again behind a seek the sink has seen nothing of it yet
        let seek = Seek::Time { to: Timestamp(5 * S), mode: SeekMode::Keyframe };
        let ran = play_known(&whole[..cuts[1]], Some(cuts[1] as u64), mode, AHEAD, seek);
        assert_eq!(ran.warnings.len(), 1, "{how}, read to the end twice: {:?}", ran.warnings);
        assert!(!ran.frames.is_empty());
        assert_eq!(known(&whole, whole.len()), [""; 0], "{how} whole");
        assert_eq!(known(&live, live.len()), [""; 0], "{how} live");
        assert_eq!(known(&live[..live.len() - 20], live.len() - 20), [""; 0], "{how} live cut");
    }
}

fn opus_track() -> Vec<u8> {
    let mut head = b"OpusHead".to_vec();
    head.extend_from_slice(&[1, 2, 0x38, 0x01, 0x80, 0xBB, 0, 0, 0, 0, 0]);
    let mut private = Vec::new();
    el(&mut private, id::CODEC_PRIVATE, &head);
    master(
        id::TRACK_ENTRY,
        &[
            uint(id::TRACK_NUMBER, 1),
            uint(id::TRACK_TYPE, 2),
            text(id::CODEC_ID, "A_OPUS"),
            private,
            master(id::AUDIO, &[uint(id::CHANNELS, 2)]),
        ],
    )
}

/// The last Block of an ffmpeg Opus WebM, a BlockGroup carrying DiscardPadding.
fn padded_group(rel: i16, packet: &[u8], discard: &[u8]) -> Vec<u8> {
    let mut block = vec![0x81];
    block.extend_from_slice(&rel.to_be_bytes());
    block.push(0);
    block.extend_from_slice(packet);
    let mut b = Vec::new();
    el(&mut b, id::BLOCK, &block);
    b.extend(uint(id::BLOCK_DURATION, 7));
    el(&mut b, id::DISCARD_PADDING, discard);
    master(id::BLOCK_GROUP, &[b])
}

#[test]
fn discard_padding_shortens_the_last_opus_packet() {
    // TOC config 31 code 0, one 20 ms CELT frame.
    let packet = [0xF8, 0xFF, 0xFE];
    let mut blocks: Vec<Vec<u8>> = (0..3).map(|k| simple_block(1, k * 20, 0x80, &packet)).collect();
    blocks.push(padded_group(60, &packet, &[0x00, 0xCD, 0xFE, 0x60]));
    // A negative DiscardPadding pads the start, not cut at the end.
    blocks.push(padded_group(80, &packet, &[0xFF, 0x0B, 0xDC]));
    let f = file(MS, None, &[opus_track()], &[cluster(0, &blocks)]);
    for (pull, chunk) in MODES {
        let ran = play(&f, pull, chunk, Seek::None);
        assert!(!ran.failed, "pull {pull} chunk {chunk}: the run failed");
        let durations: Vec<_> = ran.frames.iter().map(|r| r.dur).collect();
        let want = [20_000, 20_000, 20_000, 6_500, 20_000].map(|us| Some(us * 1_000));
        assert_eq!(durations, want, "pull {pull} chunk {chunk}");
    }
}

/// Sound whose frames time themselves leaves with what its last one keeps and marked so, for the
/// decoder to cut. The rounded duration of the Block is no measure. PCM is cut here.
#[test]
fn discard_padding_reaches_the_decoder_of_every_sound_that_times_itself() {
    let sound = |codec: &str, private: &[u8]| {
        let mut head = Vec::new();
        el(&mut head, id::CODEC_PRIVATE, private);
        let mut audio = uint(id::CHANNELS, 2);
        ebml::write_f64(&mut audio, id::SAMPLING_FREQUENCY, 48_000.0);
        audio.extend(uint(id::BIT_DEPTH, 16));
        master(
            id::TRACK_ENTRY,
            &[
                uint(id::TRACK_NUMBER, 1),
                uint(id::TRACK_TYPE, 2),
                text(id::CODEC_ID, codec),
                head,
                master(id::AUDIO, &[audio]),
            ],
        )
    };
    let mut ac3 = vec![0x0B, 0x77, 0, 0, 30, 8 << 3];
    ac3.resize(1792, 0);
    // 1 ms of 24, 32 and 21.333 ms, and 48 of 480 frames
    type Case<'a> = (&'a str, &'a [u8], &'a [u8], u64, usize);
    let info = [16, 0, 16, 0, 0, 0, 0, 0, 0, 0, 0x0B, 0xB8, 0x02, 0xF0, 0, 0, 0, 0];
    let flac = [&b"fLaC\x80\0\0\x22"[..], &info, &[0; 16]].concat();
    let mut alac = [0; 24];
    (alac[2], alac[22], alac[23]) = (16, 0xBB, 0x80);
    let dts = [0x7F, 0xFE, 0x80, 0x01, 0xFC, 0x3C, 0x7D, 0xB2, 0x74, 0];
    let cases: [Case; 8] = [
        // 1 ms of 85.333 ms twice, 10.667 and 0.833 ms
        ("A_FLAC", &flac, &[0xFF, 0xF8, 0xC0, 0x18, 0, 0, 0, 0], 84_333_333, 8),
        ("A_ALAC", &alac, &[0x20, 0, 0], 84_333_333, 3),
        ("A_DTS", &[], &dts, 9_666_666, 10),
        ("A_TRUEHD", &[], &[0xF0, 0x02, 0, 0], 0, 4),
        ("A_MPEG/L3", &[], &[0xFF, 0xFB, 0x94, 0], 23_000_000, 4),
        ("A_AC3", &[], &ac3, 31_000_000, 1792),
        ("A_AAC", &[0x11, 0x90], &[0x21, 0x10], 20_333_333, 2),
        ("A_PCM/INT/LIT", &[], &[1; 1920], 7_000_000, 1728),
    ];
    for (codec, private, frame, heard, len) in cases {
        let blocks = [
            simple_block(1, 0, 0x80, frame),
            padded_group(30, frame, &[0x0F, 0x42, 0x40]),
            simple_block(1, 60, 0x80, frame),
        ];
        let f = file(MS, None, &[sound(codec, private)], &[cluster(0, &blocks)]);
        for (pull, chunk) in MODES {
            let ran = play(&f, pull, chunk, Seek::None);
            assert!(!ran.failed, "{codec} pull {pull} chunk {chunk}: the run failed");
            let padded: Vec<_> = ran.frames.iter().map(|r| r.padded).collect();
            assert_eq!(padded, [false, codec != "A_PCM/INT/LIT", false], "{codec} pull {pull}");
            let last = &ran.frames[1];
            assert_eq!((last.dur, last.len), (Some(heard), len), "{codec} pull {pull}");
            assert_eq!(ran.frames[2].len, frame.len(), "{codec} the next is whole");
        }
    }
}

#[test]
fn a_lace_without_default_duration_stamps_its_first_frame_and_splits_the_block_duration() {
    let track = master(
        id::TRACK_ENTRY,
        &[uint(id::TRACK_NUMBER, 1), uint(id::TRACK_TYPE, 2), text(id::CODEC_ID, "A_VORBIS")],
    );
    // Xiph lacing of three 3 octet frames, the Block lasting 60 ms.
    let mut laced = vec![0x81, 0, 0, 0x02, 2, 3, 3];
    laced.extend_from_slice(&[1, 1, 1, 2, 2, 2, 3, 3, 3]);
    let mut block = Vec::new();
    el(&mut block, id::BLOCK, &laced);
    block.extend(uint(id::BLOCK_DURATION, 60));
    let after = simple_block(1, 100, 0x80, &[4; 3]);
    let f = file(MS, None, &[track], &[cluster(0, &[master(id::BLOCK_GROUP, &[block]), after])]);
    let mut r = profluens_containers::mkv::MatroskaReader::new();
    r.push(&f).expect("the file reads");
    let frames: Vec<_> =
        std::iter::from_fn(|| r.next_frame()).map(|f| (f.pts_ns, f.duration_ns)).collect();
    let none = profluens_containers::mkv::PTS_NONE;
    let twenty = Some(20 * MS);
    assert_eq!(frames, [(0, twenty), (none, twenty), (none, twenty), (100 * MS, None)]);
    for (pull, chunk) in MODES {
        let ran = play(&f, pull, chunk, Seek::None);
        let got: Vec<_> = ran.frames.iter().map(|r| (r.pts, r.dur, r.first)).collect();
        let want =
            [(Some(0), twenty, 1), (None, twenty, 2), (None, twenty, 3), (Some(100 * MS), None, 4)];
        assert_eq!(got, want, "pull {pull} chunk {chunk}");
    }
}

/// Opus at 20 ms a packet for 3 s, a keyframe and so a Cluster and a CuePoint each second.
fn cued_opus() -> Vec<u8> {
    let mut head = b"OpusHead".to_vec();
    head.extend_from_slice(&[1, 2, 0x38, 0x01, 0x80, 0xBB, 0, 0, 0, 0, 0]);
    let track = profluens_containers::mkv::TrackConfig::audio(1, "A_OPUS", head, 48_000.0, 2, 0);
    let mut w = profluens_containers::mkv::MatroskaWriter::new(vec![track]);
    w.enable_cues();
    w.set_duration_ns(3 * S);
    let mut out = Vec::new();
    w.write_header(&mut out).unwrap();
    for k in 0..150u64 {
        let packet = [0xF8, (k % 50) as u8, (k / 50) as u8];
        w.write_frame(&mut out, 1, k * 20 * MS, &packet, k % 50 == 0).unwrap();
    }
    w.finalize(&mut out);
    out
}

/// A pulled seek holds the packet at the pre-roll line, copied out of its window.
#[test]
fn a_pulled_audio_seek_hands_on_the_packet_at_its_line() {
    let f = cued_opus();
    let ran = play(&f, true, 0, Seek::Time { to: Timestamp(1_500 * MS), mode: SeekMode::Accurate });
    assert!(!ran.failed);
    // The packet at the line, the point less the Opus pre-roll, then every one after it.
    let first = ran.frames[0].pts.expect("stamped") / (20 * MS);
    assert!((51..=71).contains(&first), "the held packet {first} is past 1 s and the line");
    let want: Vec<_> = (first..150).map(|k| Some(k * 20 * MS)).collect();
    assert_eq!(ran.pts(), want);
    for (k, rec) in (first..).zip(&ran.frames) {
        assert_eq!(rec.head, [0xF8, (k % 50) as u8, (k / 50) as u8], "packet {k} intact");
    }
}

fn binary(eid: &[u8], body: &[u8]) -> Vec<u8> {
    let mut o = Vec::new();
    el(&mut o, eid, body);
    o
}

/// A SeekHead naming `target` at Segment Position `pos`, the position always 8 octets.
fn seek_head(target: &[u8], pos: u64) -> Vec<u8> {
    let entry = master(
        id::SEEK,
        &[binary(id::SEEK_ID, target), binary(id::SEEK_POSITION, &pos.to_be_bytes())],
    );
    master(id::SEEK_HEAD, &[entry])
}

/// `clusters` a second apart, each cued.
fn cued_file(track: Vec<u8>, clusters: &[Vec<u8>]) -> Vec<u8> {
    let mut info = uint(id::TIMESTAMP_SCALE, MS);
    ebml::write_f64(&mut info, id::DURATION, clusters.len() as f64 * 1000.0);
    let head_len = seek_head(id::CUES, 0).len();
    let mut body = vec![0u8; head_len];
    body.extend(master(id::INFO, &[info]));
    body.extend(master(id::TRACKS, &[track]));
    let mut points = Vec::new();
    for (second, cluster) in (0..).zip(clusters) {
        let at = binary(id::CUE_CLUSTER_POSITION, &(body.len() as u64).to_be_bytes());
        let track = master(id::CUE_TRACK_POSITIONS, &[uint(id::CUE_TRACK, 1), at]);
        points.push(master(id::CUE_POINT, &[uint(id::CUE_TIME, second * 1000), track]));
        body.extend(cluster);
    }
    let cues_at = body.len() as u64;
    body.extend(master(id::CUES, &points));
    body.splice(..head_len, seek_head(id::CUES, cues_at));
    let mut film =
        master(id::EBML, &[text(id::DOC_TYPE, "matroska"), uint(id::DOC_TYPE_VERSION, 4)]);
    el(&mut film, id::SEGMENT, &body);
    film
}

/// Its front SeekHead names only a second one at the end, which names the Cues. The first
/// Cluster is most of the file, so a byte estimate lands in it.
fn hopped_file() -> Vec<u8> {
    let mut clusters = vp8_clusters(2000, 6);
    let blocks: Vec<Vec<u8>> = (0..3)
        .map(|k| simple_block(1, k * 10, if k == 0 { 0x80 } else { 0 }, &[0; 4000]))
        .collect();
    clusters[0] = cluster(0, &blocks);
    let mut info = uint(id::TIMESTAMP_SCALE, MS);
    ebml::write_f64(&mut info, id::DURATION, 12_000.0);
    let head_len = seek_head(id::SEEK_HEAD, 0).len();
    let mut body = vec![0u8; head_len];
    body.extend(master(id::INFO, &[info]));
    body.extend(master(id::TRACKS, &[vp8_track()]));
    let mut points = Vec::new();
    for (c, bytes) in clusters.iter().enumerate() {
        let at = binary(id::CUE_CLUSTER_POSITION, &(body.len() as u64).to_be_bytes());
        let track = master(id::CUE_TRACK_POSITIONS, &[uint(id::CUE_TRACK, 1), at]);
        points.push(master(id::CUE_POINT, &[uint(id::CUE_TIME, c as u64 * 2000), track]));
        body.extend_from_slice(bytes);
    }
    let cues_at = body.len() as u64;
    body.extend(master(id::CUES, &points));
    let second = body.len() as u64;
    body.extend(seek_head(id::CUES, cues_at));
    body.splice(..head_len, seek_head(id::SEEK_HEAD, second));
    let mut f = master(id::EBML, &[text(id::DOC_TYPE, "matroska"), uint(id::DOC_TYPE_VERSION, 4)]);
    ebml::write_id(&mut f, id::SEGMENT);
    ebml::write_size(&mut f, body.len() as u64);
    f.extend(body);
    f
}

#[test]
fn a_pulled_seek_finds_the_cues_through_a_second_seek_head() {
    let f = hopped_file();
    let info = profluens_containers::mkv::parse_seek_head(&f[..cluster_offsets(&f)[0]])
        .expect("a Segment");
    assert_eq!((info.cues_pos, info.next_head.is_some()), (None, true));
    let ran = play(&f, true, 0, Seek::Time { to: Timestamp(9 * S), mode: SeekMode::Keyframe });
    assert!(!ran.failed);
    let want: Vec<_> = [8000, 8010, 8020, 10_000, 10_010, 10_020].map(|t| Some(t * MS)).into();
    assert_eq!(ran.pts(), want, "the Cluster the Cues place at 8 s");
}

/// Unknown-size Clusters have no end to hold a child to, the sized Segment does.
#[test]
fn a_pulled_walk_takes_a_size_past_the_segment_for_damage() {
    let clusters: Vec<Vec<u8>> = vp8_clusters(1000, 4)
        .iter()
        .enumerate()
        .map(|(c, sized)| {
            let h = ebml::read_element_header(sized, 0).unwrap();
            let mut open = id::CLUSTER.to_vec();
            ebml::write_unknown_size(&mut open);
            if c == 1 {
                // A Void claiming 256 MiB, its size damaged.
                open.extend_from_slice(&[0xEC, 0x1F, 0xFF, 0xFF, 0xFE]);
            }
            open.extend_from_slice(&sized[h.data_start..]);
            open
        })
        .collect();
    let f = file(MS, Some(4000.0), &[vp8_track()], &clusters);
    let ran = play(&f, true, 0, Seek::None);
    assert!(!ran.failed);
    assert_eq!(clusters_seen(&ran), [0, 2, 3], "the walk resyncs at the next Cluster");
    assert!(ran.warnings.iter().any(|w| w.contains("past its Segment")), "{:?}", ran.warnings);
}

fn audio_track(codec: &str) -> Vec<u8> {
    let sound = [uint(id::CHANNELS, 2), uint(id::BIT_DEPTH, 16)];
    let kids = [
        uint(id::TRACK_NUMBER, 1),
        uint(id::TRACK_TYPE, 2),
        text(id::CODEC_ID, codec),
        uint(id::DEFAULT_DURATION, 20_000_000),
        master(id::AUDIO, &sound),
    ];
    master(id::TRACK_ENTRY, &kids)
}

/// A Block may lie before zero, by its time against that of its Cluster (RFC 9559 section 11.2).
#[test]
fn sound_before_zero_is_handed_out_as_not_to_be_heard() {
    let marked = |ran: &Ran| ran.frames.iter().map(|f| (f.first, f.unheard)).collect::<Vec<_>>();
    let ms = |at: u64| Some(at * 1_000_000);
    for pull in [false, true] {
        let blocks: Vec<Vec<u8>> =
            (0..5u8).map(|n| simple_block(1, i16::from(n) * 20 - 50, 0x80, &[n; 8])).collect();
        let play = |track, blocks: &[Vec<u8>]| {
            let ran = play(
                &file(1_000_000, None, &[track], &[cluster(0, blocks)]),
                pull,
                4096,
                Seek::None,
            );
            assert!(!ran.failed, "{:?}", ran.warnings);
            ran
        };
        let ran = play(audio_track("A_AC3"), &blocks);
        let want = [(0, true), (1, true), (2, true), (3, false), (4, false)];
        assert_eq!(marked(&ran), want, "pulled {pull}");
        assert_eq!(ran.pts(), [ms(0), ms(0), ms(0), ms(10), ms(30)], "pulled {pull}");

        let ran = play(audio_track("A_PCM/INT/LIT"), &blocks);
        assert_eq!(marked(&ran), [(3, false), (4, false)], "no decoder leaves it out, {pull}");

        // the last picture stands on at zero
        let ran = play(vp8_track(), &blocks);
        assert!(ran.frames.iter().all(|f| !f.unheard), "pulled {pull}");

        // fixed lacing, five frames of 20 ms from 50 ms before zero
        let mut laced = vec![4];
        (0..5u8).for_each(|n| laced.extend([n; 8]));
        let ran = play(audio_track("A_AC3"), &[simple_block(1, -50, 0x84, &laced)]);
        assert_eq!(marked(&ran), want, "laced, pulled {pull}");
        assert_eq!(ran.pts(), [ms(0), ms(0), ms(0), ms(10), ms(30)], "laced, pulled {pull}");
    }
}

/// A Void or an element no one knows may lie between the EBML header and the Segment (RFC 8794
/// section 11.3.2). A pulled walk knew the Segment's end ahead of its header, took the element for
/// damage and lost what lies ahead of the next Cluster.
#[test]
fn an_element_before_a_sized_segment_costs_nothing() {
    let sound = file(MS, Some(8000.0), &[vp8_track()], &vp8_clusters(2000, 4));
    let segment = sound.windows(4).position(|window| window == id::SEGMENT).unwrap();
    let want = play(&sound, true, 0, Seek::None).pts();
    assert_eq!(want.len(), 12);
    for between in [[0xEC, 0x83, 1, 2, 3], [0xB1, 0x83, 1, 2, 3]] {
        let mut laid = sound.clone();
        laid.splice(segment..segment, between);
        for (pull, chunk) in MODES {
            let ran = play(&laid, pull, chunk, Seek::None);
            let how = format!("{:#x} pull {pull} chunk {chunk}", between[0]);
            assert!(!ran.failed && ran.warnings.is_empty(), "{how}, {:?}", ran.warnings);
            assert_eq!(ran.pts(), want, "{how}");
        }
    }
}

/// A Segment inside a sized one ends with it, as any child does with its parent (RFC 8794 section
/// 6.2). One behind the other's end, or behind the head of another file, has its own.
#[test]
fn each_segment_ends_where_its_header_or_the_one_around_it_says() {
    let open = vp8_file(MS, 2000, 4);
    let sized = file(MS, Some(8000.0), &[vp8_track()], &vp8_clusters(2000, 4));
    let at = |film: &[u8]| film.windows(4).position(|four| four == id::SEGMENT).unwrap();
    let want = play(&open, true, 0, Seek::None).pts();
    assert_eq!(want.len(), 12);
    let around = |film: &[u8]| {
        let mut outer = film[..at(film)].to_vec();
        el(&mut outer, id::SEGMENT, &film[at(film)..]);
        outer
    };
    // a sized Segment of no Cluster ahead of the film
    let behind = |film: &[u8]| {
        let mut first = film[..at(film)].to_vec();
        el(&mut first, id::SEGMENT, &master(id::INFO, &[uint(id::TIMESTAMP_SCALE, MS)]));
        first.extend_from_slice(&film[at(film)..]);
        first
    };
    let films = [
        ("open in sized", around(&open)),
        ("sized in sized", around(&sized)),
        ("open behind sized", behind(&open)),
        ("sized behind sized", behind(&sized)),
    ];
    for (name, film) in films {
        for (pull, chunk) in MODES {
            let ran = play(&film, pull, chunk, Seek::None);
            let how = format!("{name}, pull {pull} chunk {chunk}");
            assert!(!ran.failed && ran.warnings.is_empty(), "{how}, {:?}", ran.warnings);
            assert_eq!(ran.pts(), want, "{how}");
        }
    }
    for (pull, chunk) in MODES {
        let ran = play(&[sized.clone(), sized.clone()].concat(), pull, chunk, Seek::None);
        assert!(!ran.failed && ran.warnings.is_empty(), "{:?}", ran.warnings);
        assert_eq!(ran.pts().len(), 24, "two files joined, pull {pull} chunk {chunk}");
    }
}

/// Without Cues every flagged picture a seek meets may be a delta. The search steps back by
/// itself, none of them goes out as a keyframe.
#[test]
fn a_seek_without_cues_opens_the_video_at_no_false_key() {
    // a keyframe flagged each 2 s, one in three is one by its frame tag
    let clusters: Vec<Vec<u8>> = (0..90u64)
        .map(|sec| {
            let flags = if sec % 2 == 0 { 0x80 } else { 0 };
            let tag = u8::from(sec % 6 != 0);
            cluster(sec * 1000, &[simple_block(1, 0, flags, &[tag; 40])])
        })
        .collect();
    let film = file(MS, Some(90_000.0), &[vp8_track()], &clusters);
    for target in [10_000, 20_000, 29_990, 41_000, 59_990, 65_000, 89_990] {
        for mode in [SeekMode::Keyframe, SeekMode::Accurate] {
            let ran = play(&film, true, 0, Seek::Time { to: Timestamp(target * MS), mode });
            assert!(!ran.failed);
            let first = ran.frames.first().expect("a picture");
            let early = (target * MS).checked_sub(first.pts.expect("a time"));
            assert!(first.key && first.first == 0, "{mode:?} {target} ms, {:?}", first.pts);
            assert!(early.is_some(), "{mode:?} {target} ms starts late, {:?}", first.pts);
            assert!(ran.frames.iter().all(|frame| !frame.key || frame.first == 0));
        }
    }
}

/// Cues for each video keyframe are only recommended (RFC 9559 section 22.1). Those of the captions
/// alone say nothing of where the pictures have a keyframe.
#[test]
fn a_seek_by_cues_of_captions_alone_starts_the_video_at_a_keyframe_before() {
    let captions = master(
        id::TRACK_ENTRY,
        &[uint(id::TRACK_NUMBER, 2), uint(id::TRACK_TYPE, 0x11), text(id::CODEC_ID, "S_TEXT/UTF8")],
    );
    let mut info = uint(id::TIMESTAMP_SCALE, MS);
    ebml::write_f64(&mut info, id::DURATION, 90_000.0);
    let head_len = seek_head(id::CUES, 0).len();
    let mut body = vec![0u8; head_len];
    body.extend(master(id::INFO, &[info]));
    body.extend(master(id::TRACKS, &[vp8_track(), captions]));
    let mut points = Vec::new();
    // a keyframe each 5 s and a caption each 7 s
    for sec in 0..90u64 {
        let key = sec % 5 == 0;
        let flags = if key { 0x80 } else { 0 };
        let mut blocks = vec![simple_block(1, 0, flags, &[u8::from(!key); 40])];
        if sec % 7 == 0 {
            let at = binary(id::CUE_CLUSTER_POSITION, &(body.len() as u64).to_be_bytes());
            let track = master(id::CUE_TRACK_POSITIONS, &[uint(id::CUE_TRACK, 2), at]);
            points.push(master(id::CUE_POINT, &[uint(id::CUE_TIME, sec * 1000), track]));
            blocks.push(simple_block(2, 0, 0x80, b"text"));
        }
        body.extend(cluster(sec * 1000, &blocks));
    }
    let cues_at = body.len() as u64;
    body.extend(master(id::CUES, &points));
    body.splice(..head_len, seek_head(id::CUES, cues_at));
    let mut film =
        master(id::EBML, &[text(id::DOC_TYPE, "matroska"), uint(id::DOC_TYPE_VERSION, 4)]);
    el(&mut film, id::SEGMENT, &body);
    for target in [8, 22, 48, 71, 88] {
        let to = Seek::Time { to: Timestamp(target * S), mode: SeekMode::Keyframe };
        let ran = play(&film, true, 0, to);
        assert!(!ran.failed);
        let picture = ran.frames.iter().find(|frame| frame.first != b't').expect("a picture");
        let at = picture.pts.expect("a time");
        assert!(picture.key && at <= target * S, "a seek to {target} s starts at {at}");
    }
}

/// A film of 90 s with a keyframe each 5 s whose Cues put the keyframe at `(ticks, byte)` where
/// `lie` says, bytes from the start of the Segment's data.
fn film_cued(lie: fn(u64, u64) -> (u64, u64)) -> Vec<u8> {
    film_cued_by(1, lie)
}

/// [`film_cued`] with the cues those of track `cued`, 2 a sound beside the pictures.
fn film_cued_by(cued: u64, lie: fn(u64, u64) -> (u64, u64)) -> Vec<u8> {
    let sound = [uint(id::TRACK_NUMBER, 2), uint(id::TRACK_TYPE, 2), text(id::CODEC_ID, "A_AAC")];
    let mut info = uint(id::TIMESTAMP_SCALE, MS);
    ebml::write_f64(&mut info, id::DURATION, 90_000.0);
    let head_len = seek_head(id::CUES, 0).len();
    let mut body = vec![0u8; head_len];
    body.extend(master(id::INFO, &[info]));
    body.extend(master(id::TRACKS, &[vp8_track(), master(id::TRACK_ENTRY, &sound)]));
    let mut points = Vec::new();
    for sec in 0..90u64 {
        let key = sec % 5 == 0;
        if key {
            let (ticks, at) = lie(sec * 1000, body.len() as u64);
            let at = binary(id::CUE_CLUSTER_POSITION, &at.to_be_bytes());
            let track = master(id::CUE_TRACK_POSITIONS, &[uint(id::CUE_TRACK, cued), at]);
            points.push(master(id::CUE_POINT, &[uint(id::CUE_TIME, ticks), track]));
        }
        let flags = if key { 0x80 } else { 0 };
        body.extend(cluster(sec * 1000, &[simple_block(1, 0, flags, &[u8::from(!key); 400])]));
    }
    let cues_at = body.len() as u64;
    body.extend(master(id::CUES, &points));
    body.splice(..head_len, seek_head(id::CUES, cues_at));
    let mut film =
        master(id::EBML, &[text(id::DOC_TYPE, "matroska"), uint(id::DOC_TYPE_VERSION, 4)]);
    el(&mut film, id::SEGMENT, &body);
    film
}

/// The Cues of a file changed, cut or damaged since they were written name bytes no Cluster of
/// their time lies at. Past the end nothing played, inside a Cluster the video began a keyframe
/// late and in the last group never.
#[test]
fn a_seek_by_cues_that_point_wrong_plays_from_before_its_target() {
    type Lie = fn(u64, u64) -> (u64, u64);
    let lies: [(&str, Lie); 6] = [
        ("true", |ticks, at| (ticks, at)),
        ("inside", |ticks, at| (ticks, at + 7)),
        ("before", |ticks, at| (ticks, at - 7)),
        ("past the end", |ticks, at| (ticks, at + 1_000_000)),
        ("past any file", |ticks, _| (ticks, u64::MAX - 5)),
        ("20 s on", |ticks, at| (ticks.saturating_sub(20_000), at)),
    ];
    for (name, lie) in lies {
        let film = film_cued(lie);
        for mode in [SeekMode::Keyframe, SeekMode::Accurate] {
            for target in [0, 12, 48, 88] {
                let ran = play(&film, true, 0, Seek::Time { to: Timestamp(target * S), mode });
                let how = format!("{name}, {mode:?} to {target} s");
                assert!(!ran.failed, "{how}");
                let first = ran.frames.first().unwrap_or_else(|| panic!("{how}, nothing played"));
                let at = first.pts.expect("a time");
                // the last cue of those 20 s on is for 65 s
                let near = if name == "20 s on" { 25 * S } else { 10 * S };
                assert!(first.key && at <= target * S, "{how} starts at {at}");
                assert!(at + near >= target * S, "{how} starts at {at}");
                assert_eq!(ran.pts().last(), Some(&Some(89 * S)), "{how} plays to the end");
            }
        }
    }
}

/// One bit of a Cluster's ID flipped leaves an element not known, small as a Cluster of sound or
/// captions is. The Clusters it holds are the film's.
#[test]
fn a_cluster_in_an_element_not_known_is_played() {
    let clusters = vp8_clusters(2000, 4);
    // 5F43 and a size of 54 octets, where a Cluster of unknown size and one behind it lay
    let mut broken = vec![0x5F, 0x43, 0x40, 0];
    let inner = [vec![0xE7, 0x81, 0], clusters[2].clone()].concat();
    broken[2..4].copy_from_slice(&(0x4000 | inner.len() as u16).to_be_bytes());
    broken.extend_from_slice(&inner);
    for (name, laid, want) in [
        ("last", vec![clusters[0].clone(), broken.clone()], vec![0, 2]),
        ("between", vec![clusters[0].clone(), broken, clusters[3].clone()], vec![0, 2, 3]),
    ] {
        for duration in [None, Some(8000.0)] {
            let film = file(MS, duration, &[vp8_track()], &laid);
            for (pull, chunk) in MODES {
                let ran = play(&film, pull, chunk, Seek::None);
                let how = format!("{name}, sized {} pull {pull} chunk {chunk}", duration.is_some());
                assert!(!ran.failed, "{how}");
                assert_eq!(clusters_seen(&ran), want, "{how}");
            }
        }
    }
}

/// A size too small for its Segment, as a writer leaves that never came back to it. It is told and
/// all is played, the rest of the Cluster it ends in was lost.
#[test]
fn clusters_past_the_end_a_segment_states_are_played() {
    let film = file(MS, Some(8000.0), &[vp8_track()], &vp8_clusters(2000, 4));
    let segment = film.windows(4).position(|four| four == id::SEGMENT).unwrap();
    let second = cluster_offsets(&film)[1];
    let want = play(&film, true, 0, Seek::None).pts();
    let header = ebml::read_element_header(&film, segment).unwrap();
    let mut short = film[..segment].to_vec();
    ebml::write_id(&mut short, id::SEGMENT);
    ebml::write_size(&mut short, (second + 30 - header.data_start) as u64);
    short.extend_from_slice(&film[header.data_start..]);
    for (pull, chunk) in MODES {
        let ran = play(&short, pull, chunk, Seek::None);
        assert!(!ran.failed);
        assert_eq!(ran.pts(), want, "pull {pull} chunk {chunk}");
        assert!(ran.warnings.iter().any(|told| told.contains("past its Segment")), "told");
    }
}

/// The octets of a Cluster ID in an element not known say nothing without a Timestamp behind them,
/// and those in an element known are never looked at.
#[test]
fn a_cluster_id_by_chance_leaves_its_element_skipped_whole() {
    let clusters = vp8_clusters(2000, 3);
    let chance = [&b"some"[..], id::CLUSTER, &[0x85], b"thing", id::CLUSTER, &[0x81, 0xE7]];
    let hidden = [b"font".to_vec(), clusters[1].clone()].concat();
    for (name, between) in [
        ("not known", binary(&[0x5F, 0x43], &chance.concat())),
        ("Void", binary(id::VOID, &hidden)),
        ("Attachments", binary(id::ATTACHMENTS, &hidden)),
    ] {
        let laid = [clusters[0].clone(), between, clusters[2].clone()];
        let film = file(MS, Some(6000.0), &[vp8_track()], &laid);
        for (pull, chunk) in MODES {
            let ran = play(&film, pull, chunk, Seek::None);
            let how = format!("{name}, pull {pull} chunk {chunk}");
            assert!(!ran.failed && ran.warnings.is_empty(), "{how}, {:?}", ran.warnings);
            assert_eq!(clusters_seen(&ran), [0, 2], "{how}");
        }
    }
}

/// Two sized Segments behind each other, each with an Info and Tracks of its own.
#[test]
fn a_second_segment_behind_a_sized_one_has_its_own_scale_and_tracks() {
    let clusters = vp8_clusters(2000, 2);
    let with_sound = master(
        id::TRACK_ENTRY,
        &[uint(id::TRACK_NUMBER, 7), uint(id::TRACK_TYPE, 17), text(id::CODEC_ID, "S_TEXT/UTF8")],
    );
    let first = file(MS / 2, Some(8000.0), &[vp8_track()], &clusters);
    let second = file(MS, Some(4000.0), &[with_sound, vp8_track()], &clusters);
    // the default, not the scale of the Segment before
    let mut bare = file(MS, Some(4000.0), &[vp8_track()], &clusters);
    let scale = uint(id::TIMESTAMP_SCALE, MS);
    let at = bare.windows(scale.len()).position(|octets| octets == scale).unwrap();
    bare[at..at + scale.len()].copy_from_slice(&binary(id::VOID, &vec![0; scale.len() - 2]));
    let stamps = |tick: u64| [0, 10, 20, 2000, 2010, 2020].map(|t| Some(t * tick));
    for (name, behind) in [("its own", &second), ("the default", &bare)] {
        let film = [&first[..], behind].concat();
        for (pull, chunk) in MODES {
            let ran = play(&film, pull, chunk, Seek::None);
            let how = format!("{name}, pull {pull} chunk {chunk}");
            assert!(!ran.failed && ran.warnings.is_empty(), "{how}, {:?}", ran.warnings);
            assert_eq!(ran.pts(), [stamps(MS / 2), stamps(MS)].concat(), "{how}");
        }
    }
}

/// A download stopped inside a block with another file joined behind it. The block's size covers
/// the other file's head, whose Clusters lie past where the first Segment was to end.
#[test]
fn a_file_joined_behind_one_cut_in_a_block_is_played() {
    let film = file(MS, Some(8000.0), &[vp8_track()], &vp8_clusters(2000, 4));
    let want = play(&[film.clone(), film.clone()].concat(), true, 0, Seek::None).pts();
    assert_eq!(want.len(), 24);
    // inside the last block of 46 octets
    for short in [5, 30] {
        let joined = [&film[..film.len() - short], &film[..]].concat();
        for (pull, chunk) in MODES {
            let ran = play(&joined, pull, chunk, Seek::None);
            let how = format!("{short} short, pull {pull} chunk {chunk}");
            assert!(!ran.failed && ran.warnings.len() == 1, "{how}, {:?}", ran.warnings);
            assert_eq!(ran.pts(), want, "{how}");
        }
    }
}

/// A seek from the second of two joined files back into the first plays by the first's Info.
#[test]
fn a_seek_back_into_an_earlier_file_plays_by_its_own_scale() {
    let clusters = vp8_clusters(2000, 40);
    let first = file(MS / 2, None, &[vp8_track()], &clusters);
    let second = file(MS, None, &[vp8_track()], &clusters);
    let film = [&first[..], &second].concat();
    let to_byte = cluster_offsets(&film)[10] as u64;
    let at = Timestamp(20_000 * MS / 2);
    let linear = play(&film, true, 0, Seek::None).pts();
    assert_eq!(linear.len(), 240);
    // a pull without Cues goes by an estimate, two Clusters ahead of what a push is told
    for (pull, chunk, from) in [(true, 0, 24), (false, 64, 30)] {
        let ran = play_to(&film, pull, chunk, 130, Seek::Bytes { to_byte, at });
        assert!(!ran.failed);
        let (pts, tail) = (ran.pts(), &linear[from..]);
        assert!(pts.len() >= 130 + tail.len(), "pull {pull}, the seek went back");
        assert_eq!(&pts[pts.len() - tail.len()..], tail, "pull {pull}");
    }
}

/// The size of a Void, Tags or Cues ahead of the last Cluster grown past the end of the file.
#[test]
fn an_element_claiming_more_than_the_file_holds_costs_no_cluster_in_it() {
    let clusters = vp8_clusters(2000, 4);
    let sized = |eid: &[u8], size: u64| {
        let mut grown = Vec::new();
        ebml::write_id(&mut grown, eid);
        ebml::write_size(&mut grown, size);
        grown.extend_from_slice(&[0; 9]);
        grown
    };
    for (name, eid) in [("Void", id::VOID), ("Tags", id::TAGS), ("Cues", id::CUES)] {
        for size in [20_000, 1 << 24] {
            let mut laid = clusters[..3].to_vec();
            laid.push(sized(eid, size));
            laid.push(clusters[3].clone());
            let film = file(MS, None, &[vp8_track()], &laid);
            for (pull, chunk) in MODES {
                let ran = play(&film, pull, chunk, Seek::None);
                let how = format!("{name} of {size}, pull {pull} chunk {chunk}");
                assert!(!ran.failed, "{how}");
                assert_eq!(ran.warnings.len(), 1, "{how}, {:?}", ran.warnings);
                // a push has let go of what a large one held
                let want: &[u8] = if pull || size == 20_000 { &[0, 1, 2, 3] } else { &[0, 1, 2] };
                assert_eq!(clusters_seen(&ran), want, "{how}");
            }
        }
        // cut in one that holds no Cluster the file ends there
        let film = file(MS, None, &[vp8_track()], &[clusters.concat(), sized(eid, 20_000)]);
        for (pull, chunk) in MODES {
            let ran = play(&film, pull, chunk, Seek::None);
            assert!(!ran.failed && ran.warnings.is_empty(), "{name}, {:?}", ran.warnings);
            assert_eq!(clusters_seen(&ran), [0, 1, 2, 3], "{name}");
        }
    }
}

/// A Cluster's size that runs into the Segment behind it says nothing of that one's elements.
#[test]
fn a_segment_behind_a_cluster_of_a_size_too_large_keeps_its_info() {
    let clusters = vp8_clusters(2000, 2);
    let mut long = Vec::new();
    let inner = ebml::read_element_header(&clusters[1], 0).unwrap().data_start;
    ebml::write_id(&mut long, id::CLUSTER);
    ebml::write_size(&mut long, (clusters[1].len() - inner + 14) as u64);
    long.extend_from_slice(&clusters[1][inner..]);
    let first = file(MS / 2, None, &[vp8_track()], &[clusters[0].clone(), long]);
    let second = file(MS, None, &[vp8_track()], &clusters);
    let segment = second.windows(4).position(|four| four == id::SEGMENT).unwrap();
    // no head of a file between them, which would end the Cluster too
    let film = [&first[..], &second[segment..]].concat();
    for (pull, chunk) in MODES {
        let ran = play(&film, pull, chunk, Seek::None);
        assert!(!ran.failed && ran.warnings.is_empty(), "{:?}", ran.warnings);
        let want: Vec<_> = [MS / 2, MS]
            .iter()
            .flat_map(|tick| [0, 10, 20, 2000, 2010, 2020].map(|t| Some(t * tick)))
            .collect();
        assert_eq!(ran.pts(), want, "pull {pull} chunk {chunk}");
    }
}

/// A Cluster ID by chance behind damage, what follows it running past the end of the file. It
/// waits on octets that never come and the last Cluster lies among those it waits for.
#[test]
fn a_cluster_id_that_waits_past_the_end_hides_no_cluster_behind_it() {
    let clusters = vp8_clusters(2000, 3);
    let mut laid = clusters[..2].to_vec();
    // damage, then the ID and an element not known of more than is left
    laid.push([&[0x00, 0x00][..], id::CLUSTER, &[0xFF, 0x5F, 0x43, 0x40, 0xE0]].concat());
    laid.push(clusters[2].clone());
    let film = file(MS, None, &[vp8_track()], &laid);
    assert!(clusters[2].len() < 0xE0, "the last Cluster ends ahead of the claim");
    for (pull, chunk) in MODES {
        let ran = play(&film, pull, chunk, Seek::None);
        assert!(!ran.failed);
        assert_eq!(clusters_seen(&ran), [0, 1, 2], "pull {pull} chunk {chunk}");
    }
}

/// The frames of two joined files go by the codings of their own Tracks, after a seek back too.
#[test]
fn a_seek_back_into_an_earlier_file_plays_by_its_own_codings() {
    let clusters = vp8_clusters(2000, 40);
    let strip = [uint(id::CONTENT_COMP_ALGO, 3), binary(id::CONTENT_COMP_SETTINGS, &[0xAB])];
    let coding = master(id::CONTENT_ENCODING, &[master(id::CONTENT_COMPRESSION, &strip)]);
    let stripped = master(
        id::TRACK_ENTRY,
        &[
            uint(id::TRACK_NUMBER, 1),
            uint(id::TRACK_TYPE, 1),
            text(id::CODEC_ID, "V_VP8"),
            master(id::VIDEO, &[uint(id::PIXEL_WIDTH, 64), uint(id::PIXEL_HEIGHT, 48)]),
            master(id::CONTENT_ENCODINGS, &[coding]),
        ],
    );
    let first = file(MS, None, &[vp8_track()], &clusters);
    let film = [&first[..], &file(MS, None, &[stripped], &clusters)].concat();
    let to_byte = cluster_offsets(&film)[10] as u64;
    let seek = Seek::Bytes { to_byte, at: Timestamp(20_000 * MS) };
    let ran = play_to(&film, false, 64, 130, seek);
    assert!(!ran.failed);
    let firsts: Vec<u8> = ran.frames.iter().map(|frame| frame.first).collect();
    let linear: Vec<u8> = (10..40).flat_map(|c| [c; 3]).chain([0xAB; 120]).collect();
    assert!(firsts.len() > 130 + linear.len() - 1, "the seek went back");
    assert_eq!(firsts[firsts.len() - linear.len()..], linear);
}

/// The first frame of a lace without a DefaultDuration has the one stamp, the rest follow it. A
/// sound of an unknown codec was held for its end as a caption is and went out behind them.
#[test]
fn a_lace_goes_out_in_its_order_whatever_its_track() {
    for codec in ["A_NOBODY/KNOWS", "S_TEXT/ASCII", "S_TEXT/UTF8"] {
        let track = master(
            id::TRACK_ENTRY,
            &[uint(id::TRACK_NUMBER, 1), uint(id::TRACK_TYPE, 2), text(id::CODEC_ID, codec)],
        );
        // three frames of one size, fixed-size lacing
        let lace = |first: u8| [&[2][..], &[first; 5], &[first + 1; 5], &[first + 2; 5]].concat();
        let blocks: Vec<Vec<u8>> =
            (0..3).map(|k| simple_block(1, k * 40, 0x84, &lace(b'a' + 3 * k as u8))).collect();
        let film = file(MS, None, &[track], &[cluster(0, &blocks)]);
        for (pull, chunk) in MODES {
            let ran = play(&film, pull, chunk, Seek::None);
            assert!(!ran.failed);
            let firsts: Vec<u8> = ran.frames.iter().map(|frame| frame.first).collect();
            assert_eq!(firsts, *b"abcdefghi", "{codec} pull {pull} chunk {chunk}");
            let stamps: Vec<_> = (0..9).map(|k| (k % 3 == 0).then_some(k / 3 * 40 * MS)).collect();
            assert_eq!(ran.pts(), stamps, "{codec} pull {pull} chunk {chunk}");
        }
    }
}

/// H.264 put in Matroska as its AVI held it, Annex B with a block time for each picture in decode
/// order. The pictures were stamped by those as they came, so one with B-frames showed out of
/// order. A block time that goes back is a presentation time and stays.
#[test]
fn h264_of_an_avi_is_stamped_by_the_order_it_shows_in() {
    let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/mp4/bframes_h264.mp4");
    let movie = std::fs::read(fixture).unwrap();
    let mut reader = Mp4Reader::new(&movie).unwrap();
    let record = reader.tracks()[0].entry.config_record.clone();
    let (sets, width) = nal_head_from_config(&record, false).unwrap();
    reader.push_bytes(&movie);
    reader.finish();
    let mut pictures: Vec<(i64, Vec<u8>)> = Vec::new();
    while let Some(sample) = reader.next_sample() {
        let mut unit = if sample.sync { sets.clone() } else { Vec::new() };
        let mut rest = sample.payload.data();
        while !rest.is_empty() {
            let (length, behind) = rest.split_at(width);
            let length = length.iter().fold(0, |sum, octet| sum << 8 | usize::from(*octet));
            unit.extend_from_slice(&[0, 0, 0, 1]);
            unit.extend_from_slice(&behind[..length]);
            rest = &behind[length..];
        }
        pictures.push((sample.pts, unit));
    }
    let place = |pts: i64| pictures.iter().filter(|other| other.0 < pts).count() as u64;
    let shown: Vec<u64> = pictures.iter().map(|picture| place(picture.0) * 40).collect();
    assert!(!shown.is_sorted(), "B-frames");
    let mut bitmap = [40u32, 64, 48, 0x18_0001].map(u32::to_le_bytes).concat();
    bitmap.extend(b"H264");
    bitmap.extend([0; 20]);
    let entry = [
        uint(id::TRACK_NUMBER, 1),
        uint(id::TRACK_TYPE, 1),
        text(id::CODEC_ID, "V_MS/VFW/FOURCC"),
        binary(id::CODEC_PRIVATE, &bitmap),
        uint(id::DEFAULT_DURATION, 40 * MS),
        master(id::VIDEO, &[uint(id::PIXEL_WIDTH, 64), uint(id::PIXEL_HEIGHT, 48)]),
    ];
    let decoded: Vec<u64> = (0..pictures.len() as u64).map(|picture| picture * 40).collect();
    for times in [&decoded, &shown] {
        let blocks: Vec<Vec<u8>> = pictures
            .iter()
            .zip(times)
            .zip(0..)
            .map(|(((_, unit), time), at)| {
                simple_block(1, *time as i16, if at == 0 { 0x80 } else { 0 }, unit)
            })
            .collect();
        let film = file(MS, None, &[master(id::TRACK_ENTRY, &entry)], &[cluster(0, &blocks)]);
        for (pull, chunk) in MODES {
            let ran = play(&film, pull, chunk, Seek::None);
            assert!(!ran.failed && ran.warnings.is_empty(), "{:?}", ran.warnings);
            let want: Vec<_> = shown.iter().map(|time| Some(time * MS)).collect();
            assert_eq!(ran.pts(), want, "pull {pull} chunk {chunk}");
        }
    }
}

/// Pictures behind start codes, as the sets of the CodecPrivate are. One of the length its start
/// code reads as was taken for one behind a length, and an IDR its Block does not mark for none.
#[test]
fn a_picture_on_a_track_of_start_codes_is_never_read_by_lengths() {
    let sets = [&[0, 0, 0, 1, 0x67, 0x42, 0, 0x0A][..], &[0, 0, 0, 1, 0x68, 0xCE, 0x38, 0x80]];
    let entry = [
        uint(id::TRACK_NUMBER, 1),
        uint(id::TRACK_TYPE, 1),
        text(id::CODEC_ID, "V_MPEG4/ISO/AVC"),
        binary(id::CODEC_PRIVATE, &sets.concat()),
        master(id::VIDEO, &[uint(id::PIXEL_WIDTH, 64), uint(id::PIXEL_HEIGHT, 48)]),
    ];
    let picture = |header: u8| {
        let mut unit = vec![0, 0, 1, header, 0x88];
        unit.resize(4 + 0x100 + usize::from(header), 0x5A);
        unit
    };
    let blocks = [(0x65, 0x80), (0x41, 0), (0x65, 0), (0x41, 0)];
    let blocks: Vec<Vec<u8>> = (0..)
        .zip(blocks)
        .map(|(at, (header, flags))| simple_block(1, at * 40, flags, &picture(header)))
        .collect();
    let film = file(MS, None, &[master(id::TRACK_ENTRY, &entry)], &[cluster(0, &blocks)]);
    for (pull, chunk) in MODES {
        let ran = play(&film, pull, chunk, Seek::None);
        let keys: Vec<bool> = ran.frames.iter().map(|frame| frame.key).collect();
        assert_eq!(keys, [true, false, true, false], "pull {pull} chunk {chunk}");
    }
}

/// H.264 of an AVI has its parameter sets in the first picture alone as a rule. A seek sent ahead
/// of it dropped every picture behind and said nothing, for nothing told how they are framed.
#[test]
fn a_seek_past_the_only_parameter_sets_takes_them_from_the_first_block() {
    let prefixed = |nals: &[&[u8]]| -> Vec<u8> {
        nals.iter().flat_map(|nal| [&(nal.len() as u32).to_be_bytes(), *nal].concat()).collect()
    };
    let started = |nals: &[&[u8]]| -> Vec<u8> {
        nals.iter().flat_map(|nal| [&[0, 0, 0, 1], *nal].concat()).collect()
    };
    // Baseline of 64 by 48, which shows as it is decoded
    let sets: [&[u8]; 2] =
        [&[0x67, 0x42, 0xC0, 0x0A, 0xDA, 0x11, 0x3E, 0x40], &[0x68, 0xCE, 0x3C, 0x80]];
    // units past what is read at first, and past all that is read
    for (long, told) in [(20, true), (200 << 10, true), (5 << 20, false)] {
        let sei = [&[6, 5][..], &vec![0x55; long]].concat();
        let own = master(
            id::TRACK_ENTRY,
            &[
                uint(id::TRACK_NUMBER, 1),
                uint(id::TRACK_TYPE, 1),
                text(id::CODEC_ID, "V_MPEG4/ISO/AVC"),
                master(id::VIDEO, &[uint(id::PIXEL_WIDTH, 64), uint(id::PIXEL_HEIGHT, 48)]),
            ],
        );
        type Framing<'a> = (Vec<u8>, &'a dyn Fn(&[&[u8]]) -> Vec<u8>);
        let framings: [Framing; 3] =
            [(vfw_track(b"H264"), &started), (own.clone(), &started), (own, &prefixed)];
        for (track, frame) in framings {
            let clusters: Vec<Vec<u8>> = (0..8u8)
                .map(|at| {
                    let slice: &[u8] = &[0x65, 0x88, 0x84, 0x20 + at];
                    let key = match at {
                        0 => frame(&[&sei, sets[0], sets[1], slice]),
                        _ => frame(&[&[9, 0xF0], slice]),
                    };
                    let blocks = [
                        simple_block(1, 0, 0x80, &key),
                        simple_block(1, 40, 0, &frame(&[&[0x41, 0x9A, 0x20 + at]])),
                    ];
                    cluster(u64::from(at) * 1000, &blocks)
                })
                .collect();
            let film = cued_file(track, &clusters);
            let whole = play(&film, true, 0, Seek::None);
            assert_eq!((whole.frames.len(), whole.heads.len()), (16, 0));
            let seek = Seek::Time { to: Timestamp(5 * S), mode: SeekMode::Keyframe };
            let ran = play(&film, true, 0, seek);
            assert!(!ran.failed);
            if !told {
                assert!(ran.frames.is_empty());
                assert_eq!(ran.warnings.len(), 1, "said once: {:?}", ran.warnings);
                continue;
            }
            let from = 5000..=7000;
            let want = from.step_by(1000).flat_map(|at| [Some(at * MS), Some((at + 40) * MS)]);
            assert_eq!(ran.pts(), want.collect::<Vec<_>>(), "{long}");
            assert!(ran.frames.iter().step_by(2).all(|frame| frame.key));
            assert_eq!(ran.heads, [started(&sets)], "the sets lead");
            assert_eq!(ran.warnings, [""; 0]);
            let again = play(&film, true, 0, Seek::Twice { to: Timestamp(5 * S) });
            assert_eq!(again.pts(), ran.pts(), "the seek again while the sets are read");
            assert_eq!(again.heads, ran.heads);
            // sent later the first block told both
            let later = Seek::Time { to: Timestamp(5 * S), mode: SeekMode::Keyframe };
            let ran = play_to(&film, true, 0, 1, later);
            assert_eq!(ran.heads, [started(&sets)]);
            assert_eq!(ran.pts().last(), Some(&Some(7040 * MS)));
        }
    }
}

/// The blocks read for parameter sets alone are none of the run's, which gives a track up behind
/// 256 it cannot use.
#[test]
fn blocks_read_for_their_sets_alone_leave_a_track_its_chance() {
    let started = |nals: &[&[u8]]| -> Vec<u8> {
        nals.iter().flat_map(|nal| [&[0, 0, 0, 1], *nal].concat()).collect()
    };
    let slices = |count: i16| (0..count).map(|at| (at, started(&[&[0x41, 0x9A, 0x20]])));
    let block = |(at, unit): (i16, Vec<u8>)| simple_block(1, at, 0, &unit);
    let mut first: Vec<Vec<u8>> = slices(200).map(block).collect();
    first.push(simple_block(1, 300, 0, &started(&[&[&[6, 5][..], &vec![0x55; 5 << 20]].concat()])));
    let mut second: Vec<Vec<u8>> = slices(100).map(block).collect();
    let sets: [&[u8]; 2] =
        [&[0x67, 0x42, 0xC0, 0x0A, 0xDA, 0x11, 0x3E, 0x40], &[0x68, 0xCE, 0x3C, 0x80]];
    let key = started(&[sets[0], sets[1], &[0x65, 0x88, 0x84, 0x20]]);
    second.push(simple_block(1, 500, 0x80, &key));
    let film = cued_file(vfw_track(b"H264"), &[cluster(0, &first), cluster(1000, &second)]);
    let seek = Seek::Time { to: Timestamp(S), mode: SeekMode::Keyframe };
    let ran = play(&film, true, 0, seek);
    assert!(!ran.failed);
    assert_eq!(ran.pts(), [Some(1500 * MS)]);
}

/// `groups` of ten MPEG-2 pictures I P B B P B B P B B in decode order, a Cluster each, by a
/// fourcc and by the times of decode order. A picture starts with its number, `shown_at` says
/// when it shows.
fn vfw_groups(groups: u8) -> Vec<Vec<u8>> {
    (0..groups)
        .map(|group| {
            let blocks: Vec<Vec<u8>> = (0..10u8)
                .map(|at| {
                    let kind =
                        [1, 2, 3, 3][usize::from(if at < 4 { at } else { (at - 1) % 3 + 1 })];
                    let picture = [group * 10 + at, 0xFF, 0, 0, 1, 0, 0, kind << 3, 0xFF];
                    let flags = if at == 0 { 0x80 } else { 0 };
                    simple_block(1, i16::from(at) * 40, flags, &picture)
                })
                .collect();
            cluster(u64::from(group) * 400, &blocks)
        })
        .collect()
}

fn shown_at(number: u8) -> Option<u64> {
    let place = [0, 3, 1, 2, 6, 4, 5, 9, 7, 8][usize::from(number % 10)];
    Some((u64::from(number / 10) * 10 + place) * 40 * MS)
}

fn vfw_track(fourcc: &[u8; 4]) -> Vec<u8> {
    let mut bitmap = [40u32, 64, 48, 0x18_0001].map(u32::to_le_bytes).concat();
    bitmap.extend(fourcc);
    bitmap.extend([0; 20]);
    let size = [uint(id::PIXEL_WIDTH, 64), uint(id::PIXEL_HEIGHT, 48)];
    master(
        id::TRACK_ENTRY,
        &[
            uint(id::TRACK_NUMBER, 1),
            uint(id::TRACK_TYPE, 1),
            text(id::CODEC_ID, "V_MS/VFW/FOURCC"),
            binary(id::CODEC_PRIVATE, &bitmap),
            master(id::VIDEO, &size),
        ],
    )
}

/// The pictures held for their order at a seek are of the run before it.
#[test]
fn a_seek_drops_the_pictures_that_wait_for_their_order() {
    let film = file(MS, Some(8000.0), &[vfw_track(b"MPG2")], &vfw_groups(20));
    for (pull, chunk) in MODES {
        for shown in [1, 2, 3, 4, 27, 60] {
            for to in [0, 1000, 5000] {
                let seek = Seek::Time { to: Timestamp(to * MS), mode: SeekMode::Keyframe };
                let ran = play_to(&film, pull, chunk, shown, seek);
                let how = format!("to {to} after {shown}, pull {pull} chunk {chunk}");
                for frame in &ran.frames {
                    assert_eq!(frame.pts, shown_at(frame.first), "{how}, {}", frame.first);
                }
                let numbers: Vec<u8> = ran.frames.iter().map(|frame| frame.first).collect();
                let turn = numbers.windows(2).position(|two| two[1] != two[0] + 1);
                let from = numbers[turn.map_or(0, |at| at + 1)];
                assert_eq!(from % 10, 0, "{how}, a key behind the seek");
                assert_eq!(numbers.last(), Some(&199), "{how}");
            }
        }
    }
}

/// Pictures laced in one Block follow it by the track's frame time, each its place in the order.
#[test]
fn laced_pictures_of_an_avi_are_stamped_by_the_order_they_show_in() {
    let picture = |number: u8, kind: u8| [number, 0xFF, 0, 0, 1, 0, 0, kind << 3, 0xFF];
    let kinds = [1, 2, 3, 3, 2, 3, 3, 2, 3, 3];
    let blocks: Vec<Vec<u8>> = (0..5u8)
        .map(|at| {
            let two = [2 * at, 2 * at + 1].map(|n| picture(n, kinds[usize::from(n)])).concat();
            // two frames of one size
            let flags = if at == 0 { 0x84 } else { 0x04 };
            simple_block(1, i16::from(at) * 80, flags, &[&[1], &two[..]].concat())
        })
        .collect();
    let mut entry = vfw_track(b"MPG2");
    let lasts = uint(id::DEFAULT_DURATION, 40 * MS);
    entry = [&entry[..1], &[entry[1] + lasts.len() as u8], &entry[2..], &lasts].concat();
    let film = file(MS, None, &[entry], &[cluster(0, &blocks)]);
    for (pull, chunk) in MODES {
        let ran = play(&film, pull, chunk, Seek::None);
        let numbers: Vec<u8> = ran.frames.iter().map(|frame| frame.first).collect();
        assert_eq!(numbers, (0..10).collect::<Vec<u8>>(), "pull {pull}");
        assert!(ran.frames.iter().all(|frame| frame.pts == shown_at(frame.first)), "{pull}");
    }
}

/// A still goes on past a key Block whose VOP is not coded, it holds no picture.
#[test]
fn a_still_of_a_vop_not_coded_is_that_of_the_next_key() {
    let clusters: Vec<Vec<u8>> = (0..4u8)
        .map(|at| {
            let mut vop = vec![0, 0, 1, 0xB6, 0x10, at];
            vop.resize(if at == 2 { 6 } else { 30 }, 0x55);
            cluster(u64::from(at) * 1000, &[simple_block(1, 0, 0x80, &vop)])
        })
        .collect();
    let film = file(MS, Some(4000.0), &[vfw_track(b"XVID")], &clusters);
    for (to, shown) in [(1000, 1000), (2000, 3000)] {
        let seek = Seek::Time { to: Timestamp(to * MS), mode: SeekMode::Key };
        let ran = play(&film, true, 0, seek);
        assert_eq!(ran.pts(), [Some(shown * MS)], "to {to}");
    }
}

/// The times start over in a film joined behind a film, and one Block has a time far off.
#[test]
fn a_jump_in_the_times_costs_the_pictures_around_it() {
    let groups = vfw_groups(12);
    let one = file(MS, None, &[vfw_track(b"MPG2")], &groups);
    let twice = [&one[..], &one].concat();
    let mut far = one.clone();
    // the Block of the fifth picture of a group, its time behind the track's number
    let at = far.windows(2).position(|two| two == [54, 0xFF]).unwrap() - 3;
    far[at] = 0x70;
    for (pull, chunk) in MODES {
        let ran = play(&twice, pull, chunk, Seek::None);
        assert_eq!(ran.frames.len(), 240);
        assert!(ran.frames.iter().all(|frame| frame.pts == shown_at(frame.first)), "{pull}");
        let ran = play(&far, pull, chunk, Seek::None);
        let wrong = ran.frames.iter().filter(|frame| frame.pts != shown_at(frame.first));
        assert!((1..=3).contains(&wrong.count()), "pull {pull} chunk {chunk}");
    }
}

/// A caption without a duration goes out beside pictures that wait for their order, and pictures
/// without one are not held as a caption is.
#[test]
fn a_caption_beside_pictures_timed_by_decode_order_is_not_held() {
    let caption = master(
        id::TRACK_ENTRY,
        &[uint(id::TRACK_NUMBER, 2), uint(id::TRACK_TYPE, 0x11), text(id::CODEC_ID, "S_TEXT/UTF8")],
    );
    let mut groups = vfw_groups(20);
    groups.insert(1, cluster(400, &[simple_block(2, 0, 0x80, b"\xFEone")]));
    let film = file(MS, None, &[vfw_track(b"MPG2"), caption], &groups);
    for (pull, chunk) in [(false, 64), (true, 0)] {
        let ran = play(&film, pull, chunk, Seek::None);
        let at = ran.frames.iter().position(|frame| frame.first == 0xFE).expect("a caption");
        let ahead = ran.frames[..at].iter().filter_map(|frame| frame.pts).max();
        assert!(ahead < Some(3000 * MS), "pull {pull}, out behind {ahead:?}");
        assert_eq!(ran.frames.len(), 201);
        assert!(ran.frames.iter().all(|frame| frame.dur.is_none()), "no Block states one");
    }
}

/// Octets of no element behind the Segment's header, or between the elements of the head. The file
/// was refused whole where they lay ahead of the Tracks.
#[test]
fn a_head_reads_on_past_damage_ahead_of_its_tracks() {
    let film = vp8_file(MS, 2000, 2);
    let segment = film.windows(4).position(|four| four == id::SEGMENT).unwrap() + 5;
    let tracks = film.windows(4).position(|four| four == id::TRACKS).unwrap();
    // text, an ID alone as a SeekHead holds it, a size of no meaning
    let seek = [id::SEEK_ID, &[0x84], id::TRACKS, id::SEEK_POSITION, &[0x82, 1, 2]].concat();
    for damage in [&[0x0A; 134][..], &[&[0; 3][..], &seek].concat(), &[0x48, 0xB2, 0, 0x0F]] {
        for at in [segment, tracks] {
            let broken = [&film[..at], damage, &film[at..]].concat();
            for (pull, chunk) in MODES {
                let ran = play(&broken, pull, chunk, Seek::None);
                assert!(!ran.failed);
                assert_eq!(clusters_seen(&ran), [0, 1], "at {at} pull {pull} chunk {chunk}");
            }
            for chunk in [1, 7, broken.len()] {
                let mut reader = MatroskaReader::new();
                broken.chunks(chunk).for_each(|part| reader.push(part).unwrap());
                assert_eq!(std::iter::from_fn(|| reader.next_frame()).count(), 6, "by {chunk}");
            }
        }
    }
}

/// Octets from a generator of its own, the same for each seed.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut octet = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 24) as u8
    };
    (0..len).map(|_| octet()).collect()
}

/// A film with a SeekHead, a Void, an Info of half a millisecond a tick and Tracks, and where each
/// element of the head starts, the first Cluster last.
fn headed_film(sized: bool, info_lead: &[u8]) -> (Vec<u8>, Vec<usize>) {
    let mut film = master(id::EBML, &[text(id::DOC_TYPE, "matroska")]);
    let info = [info_lead, &uint(id::TIMESTAMP_SCALE, MS / 2)[..]].concat();
    let parts = [
        seek_head(id::TRACKS, 90),
        binary(id::VOID, &[0; 20]),
        master(id::INFO, &[info]),
        master(id::TRACKS, &[vp8_track()]),
        vp8_clusters(2000, 2).concat(),
    ];
    let mut starts = vec![film.len()];
    ebml::write_id(&mut film, id::SEGMENT);
    match sized {
        true => ebml::write_size(&mut film, parts.concat().len() as u64),
        false => ebml::write_unknown_size(&mut film),
    }
    for part in &parts {
        starts.push(film.len());
        film.extend_from_slice(part);
    }
    (film, starts)
}

/// The film as the player opens it, the head read by the probe.
fn opened(film: &[u8]) -> Option<Parsed> {
    let mut machine = MkvHeadAt::new(64 << 20).with_len(film.len() as u64);
    let head = drive_slice(&mut machine, film).ok()?;
    let mut parsed = Parsed::of_parts(&head.head, &head.behind).ok()?;
    parsed.first_cluster = head.first_cluster;
    if head.damaged {
        parsed.behind_damage(head.head.len() as u64);
    }
    Some(parsed)
}

type Shown = Vec<(Option<u64>, u8)>;

/// What the bare reader, a pushed and a pulled play make of `film`, and the damage each tells.
fn three_ways(film: &[u8]) -> [(Shown, bool); 3] {
    let shown = |ran: Ran| {
        assert!(!ran.failed);
        (ran.frames.iter().map(|f| (f.pts, f.first)).collect(), !ran.warnings.is_empty())
    };
    let mut plays = [false, true].map(|pull| match opened(film) {
        Some(parsed) => {
            let demux = MkvDemux::with_parsed(Arc::new(parsed)).with_len(film.len() as u64);
            shown(play_by(demux, film, (pull, 512), 0, Seek::None, None))
        }
        None => (Vec::new(), true),
    });
    let mut reader = MatroskaReader::new();
    let (mut frames, mut told) = (Vec::new(), false);
    for part in film.chunks(61) {
        told |= reader.push(part).is_err() | reader.take_damage().is_some();
    }
    told |= reader.finish().is_err() | reader.take_damage().is_some();
    while let Some(frame) = reader.next_frame() {
        frames.push((Some(frame.pts_ns), frame.data[0]));
    }
    [(frames, told), std::mem::take(&mut plays[0]), std::mem::take(&mut plays[1])]
}

/// Damage whose octets read as an element was skipped by the size they gave, the Info, the Tracks
/// or the first Cluster with it. The reader then showed nothing and told nothing, or the player
/// refused a film the reader played.
#[test]
fn noise_ahead_of_the_clusters_costs_nothing_and_all_who_read_the_head_agree() {
    for sized in [false, true] {
        let (film, starts) = headed_film(sized, &[]);
        let sound = three_ways(&film);
        assert_eq!((sound[0].0.len(), sound[0].0[3].0), (6, Some(1_000 * MS)));
        assert!(sound.iter().all(|way| way.0 == sound[0].0 && !way.1), "{sound:?}");
        for (which, &at) in starts.iter().enumerate() {
            for len in [1, 2, 3, 5, 9, 13, 40, 134, 300, 5000] {
                for seed in 0..8 {
                    let mut damage = noise(seed ^ (len as u64) << 8 ^ (at as u64) << 32, len);
                    if seed % 4 == 3 {
                        damage.iter_mut().for_each(|octet| *octet = b' ' + *octet % 95);
                    }
                    // a Void of any size is taken in a Segment of none
                    damage[0] |= u8::from(damage[0] == 0xEC);
                    let broken = [&film[..at], &damage, &film[at..]].concat();
                    for (way, got) in ["reader", "pushed", "pulled"].iter().zip(three_ways(&broken))
                    {
                        let place = format!("{way}, {len} octets of seed {seed} ahead of {which}");
                        assert_eq!(got.0, sound[0].0, "sized {sized}, {place}");
                    }
                }
            }
        }
    }
}

/// What a reader makes of `film` cut into pushes of `piece` octets.
#[derive(Debug, PartialEq)]
struct ReadBy {
    failed: bool,
    tracks: String,
    scale: u64,
    duration: Option<u64>,
    damage: Option<(u64, ReadError)>,
    frames: Vec<(u64, u64, Vec<u8>)>,
}

fn read_by(film: &[u8], piece: usize) -> ReadBy {
    let mut reader = MatroskaReader::new();
    let failed = film.chunks(piece).any(|part| reader.push(part).is_err());
    let failed = failed || reader.finish().is_err();
    let damage_at = reader.damage_at();
    ReadBy {
        failed,
        tracks: format!("{:?}", reader.tracks()),
        scale: reader.timestamp_scale(),
        duration: reader.duration_ns(),
        damage: reader.take_damage().map(|cause| (damage_at, cause)),
        frames: std::iter::from_fn(|| reader.next_frame())
            .map(|frame| (frame.track_number, frame.pts_ns, frame.data))
            .collect(),
    }
}

/// An element that claims a little more than the walk of the head skips was skipped as it came
/// and not held, the search past damage then had none of it to look through. A file pushed at
/// once gave the tracks in it and one pushed by the octet none.
#[test]
fn a_damaged_head_reads_the_same_however_its_file_is_cut() {
    const SMALL: u64 = 64 << 10;
    let claims = [0, 40, SMALL - 4, SMALL, SMALL + 1, SMALL + 9, 2 * SMALL - 40, 3 * SMALL];
    let names = [&[0x5B][..], &[0x55, 0x44], id::VOID, id::TAGS, id::ATTACHMENTS, id::SEEK_HEAD];
    let (mut heads, mut found) = (0, 0);
    let mut alike = |film: &[u8], what: &dyn std::fmt::Display| {
        let whole = read_by(film, film.len());
        for piece in 1..film.len() {
            assert_eq!(read_by(film, piece), whole, "{what}, cut by {piece}");
        }
        (heads, found) = (heads + 1, found + usize::from(whole.frames.len() == 6));
    };
    for sized in [false, true] {
        let (film, starts) = headed_film(sized, &[]);
        for (which, &at) in starts.iter().enumerate() {
            for (name, claim) in names.iter().flat_map(|name| claims.map(|claim| (name, claim))) {
                // alone and behind one not known
                for ahead in [&[][..], &[0x55, 0x45, 0x81, 0]] {
                    let mut broken = [&film[..at], ahead, name].concat();
                    ebml::write_size(&mut broken, claim);
                    broken.extend_from_slice(&film[at..]);
                    let what = format!("{name:02X?} of {claim} ahead of {which}, sized {sized}");
                    alike(&broken, &what);
                }
            }
            for (seed, len) in [(1, 1), (2, 2), (3, 5), (4, 9), (5, 20), (6, 60), (7, 134)] {
                let damage = noise(seed ^ (at as u64) << 32, len);
                let broken = [&film[..at], &damage, &film[at..]].concat();
                alike(&broken, &format!("{len} octets of noise ahead of {which}, sized {sized}"));
            }
        }
    }
    assert!(found * 4 > heads * 3, "{found} of {heads} heads read whole");
}

/// Text ahead of the Tracks whose octets read as an element that holds them, and an Info that
/// claims more than one holds, none or 80 MB.
#[test]
fn a_size_ahead_of_the_tracks_that_can_not_be_skips_no_tracks_and_is_told() {
    let (film, starts) = headed_film(false, &[]);
    let want = three_ways(&film)[0].0.clone();
    let words = b"the quick brown fox ".repeat(7);
    let swallows = [&[0x55, 0x44, 0x50, 0xFF][..], &[7; 10]].concat();
    for (name, damage) in [("words", &words), ("an unknown one", &swallows)] {
        for at in [starts[1], starts[3], starts[4]] {
            let broken = [&film[..at], damage, &film[at..]].concat();
            for (got, told) in three_ways(&broken) {
                assert_eq!(got, want, "{name} at {at}");
                assert!(told, "{name} at {at} is told");
            }
        }
    }
    let size = starts[3] + 4;
    for lie in [&[0x14, 0xC4, 0xB4, 0x00][..], &[0xFF]] {
        let broken = [&film[..size], lie, &film[size + 1..]].concat();
        for (got, _) in three_ways(&broken) {
            assert_eq!(got, want, "an Info of size {lie:02X?}");
        }
    }
}

/// One of an ID no one knows is no damage. What it holds is none of the file's.
#[test]
fn an_element_no_one_knows_ahead_of_the_clusters_is_skipped_by_its_size() {
    let mut other = vp8_track();
    let number = other.windows(3).position(|three| three == [0xD7, 0x81, 1]).unwrap() + 2;
    other[number] = 5;
    let held = [&[0; 9][..], &master(id::TRACKS, &[other])].concat();
    for sized in [false, true] {
        let (film, starts) = headed_film(sized, &[]);
        let want = three_ways(&film)[0].0.clone();
        for at in &starts[1..] {
            for body in [&[][..], &held] {
                let unknown = binary(&[0x55, 0x44], body);
                let mut more = [&film[..*at], &unknown, &film[*at..]].concat();
                for (got, told) in three_ways(&more) {
                    // a sized Segment it was not written with ends ahead of its last Cluster
                    assert_eq!((got, told && !sized), (want.clone(), false), "at {at}");
                }
                if sized {
                    let size = (more.len() - starts[1]) as u64;
                    let mut stated = Vec::new();
                    ebml::write_size_fixed(&mut stated, size, starts[1] - starts[0] - 4);
                    more[starts[0] + 4..starts[1]].copy_from_slice(&stated);
                }
                for (got, told) in three_ways(&more) {
                    assert_eq!((got, told), (want.clone(), false), "at {at} sized {sized}");
                }
                assert_eq!(opened(&more).unwrap().tracks[0].track_number, 1);
            }
        }
    }
}

/// The Void mkvmerge leaves ahead of the first Cluster, or an element no one knows in the head,
/// dropped the end of the Segment, and a download cut short was played with nothing told.
#[test]
fn filler_in_the_head_leaves_a_cut_file_told() {
    let (film, starts) = headed_film(true, &[]);
    let cluster = starts[5];
    let filler = [Vec::new(), binary(id::VOID, &[0; 90]), binary(&[0x55, 0x44], &[7; 9])];
    let cases = filler.iter().flat_map(|between| starts[1..].iter().map(move |at| (between, *at)));
    for (between, at) in cases {
        let laid = [&film[..at], between, &film[at..]].concat();
        let cut = &laid[..laid.len() - between.len() - 20];
        let parsed = opened(cut).expect("it opens");
        assert_eq!(parsed.segment_end, Some(film.len() as u64), "{between:02X?} at {at}");
        assert_eq!(parsed.damage, None, "{between:02X?}");
        for pull in [false, true] {
            let demux = MkvDemux::with_parsed(Arc::new(parsed.clone())).with_len(cut.len() as u64);
            let ran = play_by(demux, cut, (pull, 512), 0, Seek::None, None);
            let told = ran.warnings.iter().any(|told| told.contains("cut short"));
            assert!(told, "{between:02X?} pull {pull}, {:?}", ran.warnings);
        }
    }
    // octets of no element there are none the size counts
    let broken = [&film[..cluster], &[0; 9], &film[cluster..]].concat();
    assert_eq!(Parsed::of(&broken).unwrap().segment_end, None);
}

/// Damage ahead of the Info was told, unless filler ended the head. The end of the head was then
/// told in its place, which is no damage.
#[test]
fn filler_at_the_end_of_a_head_hides_no_damage_ahead_of_it() {
    let (film, starts) = headed_film(false, &[]);
    let (info, cluster) = (starts[3], starts[5]);
    for filler in [Vec::new(), binary(id::VOID, &[0; 90]), binary(&[0x55, 0x44], &[7; 9])] {
        let whole = [&film[..cluster], &filler].concat();
        assert_eq!(Parsed::of(&whole).unwrap().damage, None, "{filler:02X?}");
        let broken = [&film[..info], &[0; 40], &film[info..cluster], &filler].concat();
        let damage = Parsed::of(&broken).unwrap().damage;
        assert_eq!(damage.map(|(at, _)| at), Some(info as u64), "{filler:02X?}");
    }
}

/// The film with `runs` laid ahead of the parts they name, in a Segment of the size that takes.
fn laid(film: &[u8], starts: &[usize], runs: &[(usize, &[u8])]) -> Vec<u8> {
    let mut body = film[starts[1]..].to_vec();
    for (which, run) in runs.iter().rev() {
        let at = starts[*which] - starts[1];
        body.splice(at..at, run.iter().copied());
    }
    let mut more = film[..starts[0] + 4].to_vec();
    ebml::write_size_fixed(&mut more, body.len() as u64, 8);
    [more, body].concat()
}

/// A Void of more than the walk skips at its word, anywhere in the head and behind filler or an
/// element not known too, is no damage when the next element starts at its end.
#[test]
fn a_large_void_in_the_head_is_no_damage() {
    let (film, starts) = headed_film(true, &[]);
    let want = three_ways(&film)[0].0.clone();
    let small = binary(id::VOID, &[0; 90]);
    let unknown = binary(&[0x55, 0x44], &[7; 9]);
    let large = binary(id::VOID, &vec![0; 100 << 10]);
    let many = binary(id::VOID, &vec![0; 60 << 10]).repeat(3);
    let (filled, behind) = ([&small[..], &large].concat(), [&unknown[..], &large].concat());
    // the scan behind a refused one looks for a master, ahead of a second Void it finds none there
    let mut cases = vec![vec![(5, &many[..])], vec![(4, &unknown[..]), (5, &large)]];
    // the last of three is refused, then small from the Info on
    let (middle, last) = (binary(id::VOID, &vec![0; 60 << 10]), binary(id::VOID, &[0; 20 << 10]));
    let two = [&middle[..], &last].concat();
    let ahead = [&unknown[..], &middle].concat();
    cases.push(vec![(3, &ahead), (4, &two)]);
    for which in [1, 3, 4, 5] {
        cases.extend([&large, &filled, &behind].map(|run| vec![(which, &run[..])]));
    }
    for (nth, runs) in cases.iter().enumerate() {
        let more = laid(&film, &starts, runs);
        for (got, told) in three_ways(&more) {
            assert_eq!((got, told), (want.clone(), false), "case {nth}");
        }
        let parsed = opened(&more).unwrap();
        assert_eq!((parsed.damage, parsed.segment_end), (None, Some(more.len() as u64)), "{nth}");
        assert_eq!(read_by(&more, 512).damage, None, "case {nth}");
    }
}

/// One of a wrong size is told where it starts. Behind the Tracks it may hold anything.
#[test]
fn a_large_void_of_a_wrong_size_ahead_of_the_tracks_is_told() {
    let (film, starts) = headed_film(false, &[]);
    let want = three_ways(&film)[0].0.clone();
    let mut claim = id::VOID.to_vec();
    ebml::write_size(&mut claim, 100 << 10);
    let film = [&film[..], &binary(id::VOID, &vec![0; 200 << 10])].concat();
    for at in &starts[1..5] {
        let broken = [&film[..*at], &claim, &film[*at..]].concat();
        for (got, told) in three_ways(&broken) {
            assert_eq!((got, told), (want.clone(), true), "at {at}");
        }
        assert_eq!(opened(&broken).unwrap().damage.map(|(at, _)| at), Some(*at as u64));
        for piece in [61, 512, broken.len()] {
            let damage = read_by(&broken, piece).damage;
            assert_eq!(damage.map(|(at, _)| at), Some(*at as u64), "cut by {piece}");
        }
    }
}

/// A CRC-32 is of 4 octets. One of more is damage, by its size it would skip the first Cluster.
#[test]
fn a_crc_of_a_wrong_size_skips_no_cluster() {
    let (film, starts) = headed_film(false, &[]);
    let want = three_ways(&film)[0].0.clone();
    let (cluster, next) = (starts[5], cluster_offsets(&film)[1]);
    let mut claim = id::CRC_32.to_vec();
    ebml::write_size(&mut claim, (next - cluster) as u64);
    let broken = [&film[..cluster], &claim, &film[cluster..]].concat();
    for (got, told) in three_ways(&broken) {
        assert_eq!((got, told), (want.clone(), true));
    }
}

/// An element not known that ends where the second Cluster starts was damage when the first one
/// lies in it. That is played, and told.
#[test]
fn an_element_that_hides_the_first_cluster_is_told() {
    let (film, starts) = headed_film(false, &[]);
    let want = three_ways(&film)[0].0.clone();
    let (cluster, next) = (starts[5], cluster_offsets(&film)[1]);
    let mut claim = vec![0x55, 0x44];
    ebml::write_size(&mut claim, (next - cluster) as u64);
    let broken = [&film[..cluster], &claim, &film[cluster..]].concat();
    for (got, told) in three_ways(&broken) {
        assert_eq!((got, told), (want.clone(), true));
    }
}

/// Tags that claim more than a sized Segment holds are damage, what they claim is not skipped.
#[test]
fn metadata_claiming_past_its_segment_skips_nothing() {
    let (film, starts) = headed_film(true, &[]);
    let want = three_ways(&film)[0].0.clone();
    let mut claim = id::TAGS.to_vec();
    ebml::write_size(&mut claim, 1 << 30);
    for at in [starts[3], starts[5]] {
        let broken = [&film[..at], &claim, &film[at..]].concat();
        for (got, told) in three_ways(&broken) {
            assert_eq!((got, told), (want.clone(), true), "at {at}");
        }
    }
}

/// A SeekHead or an Info whose size ends it in the Tracks. The Tracks are looked for from its
/// start on and not from its end.
#[test]
fn a_master_that_ends_in_the_tracks_hides_none_of_them() {
    let (film, starts) = headed_film(false, &[]);
    let want = three_ways(&film)[0].0.clone();
    for which in [1, 3] {
        let size_at = starts[which] + 4;
        let reach = starts[4] + 9 - (size_at + 1);
        assert!(reach < 0x7F);
        let mut broken = film.clone();
        broken[size_at] = 0x80 | reach as u8;
        for (got, _) in three_ways(&broken) {
            assert_eq!(got.len(), want.len(), "element {which}");
        }
    }
}

/// The ID of the Tracks in a damaged SeekHead reads as Tracks of some size. They hold no track,
/// the file is not refused for them and none are taken for read, which would end the head at its
/// Attachments ahead of the real ones.
#[test]
fn a_tracks_id_in_a_damaged_seek_head_is_no_tracks() {
    let (film, starts) = headed_film(false, &[]);
    let want = three_ways(&film)[0].0.clone();
    let fake = [id::TRACKS, id::SEEK_POSITION, &[0x82, 1, 2]].concat();
    let junk = [&[0x55, 0x44, 0x81, 0][..], &fake].concat();
    let attached = binary(id::ATTACHMENTS, &[0; 9000]);
    let (seek, tracks) = (starts[1], starts[4]);
    let broken =
        [&film[..seek], &junk, &film[starts[3]..tracks], &attached, &film[tracks..]].concat();
    for (got, _) in three_ways(&broken) {
        assert_eq!(got, want);
    }
}

/// An Info of no size is read child by child, a Duration that is none is not one there either.
#[test]
fn an_info_of_no_size_states_only_a_duration_that_is_one() {
    for (ticks, want) in [(5000.0, Some(5 * S)), (-1.0, None), (0.0, None), (f64::NAN, None)] {
        let mut film = file(MS, Some(ticks), &[vp8_track()], &vp8_clusters(2000, 2));
        let info = film.windows(4).position(|four| four == id::INFO).unwrap();
        film[info + 4] = 0xFF;
        let mut reader = MatroskaReader::new();
        reader.push(&film).unwrap();
        assert_eq!(reader.duration_ns(), want, "{ticks}");
        assert_eq!(std::iter::from_fn(|| reader.next_frame()).count(), 6, "{ticks}");
    }
}

/// One octet of damage in the Tracks refused the whole file. It costs the track or the child it
/// lies in, the others play and it is told.
#[test]
fn damage_in_one_track_leaves_the_others() {
    let sound = |number: u8| {
        let mut track = audio_track("A_AC3");
        let at = track.windows(3).position(|three| three == [0xD7, 0x81, 1]).unwrap();
        track[at + 2] = number;
        track
    };
    let film = |entries: &[u8]| {
        let mut film = master(id::EBML, &[text(id::DOC_TYPE, "matroska")]);
        ebml::write_id(&mut film, id::SEGMENT);
        ebml::write_unknown_size(&mut film);
        film.extend(master(id::INFO, &[uint(id::TIMESTAMP_SCALE, MS)]));
        film.extend(binary(id::TRACKS, entries));
        let blocks = [1, 2, 3].map(|number| simple_block(number, 0, 0x80, &[number; 8]));
        film.extend(cluster(0, &blocks));
        film
    };
    let three = [sound(1), sound(2), sound(3)];
    let (first, second) = (three[0].len(), three[1].len());
    let sized = |claim: usize| {
        let mut entries = three.concat();
        assert!(claim < 0x7F);
        entries[first + 1] = 0x80 | claim as u8;
        entries
    };
    let mut bad_audio = three.concat();
    let audio = [id::AUDIO, &[0x87, 0x9F]].concat();
    let audio = bad_audio.windows(3).rposition(|three| three == audio).unwrap();
    bad_audio[audio + 3] = 0x8F;
    let mut coded = three[1].clone();
    coded.extend(binary(id::CONTENT_ENCODINGS, &[0x62, 0x40]));
    coded[1] = 0x80 | (coded.len() - 2) as u8;
    let mut hidden = three[1].clone();
    hidden.extend([&[0][..], &binary(id::CONTENT_ENCODINGS, &[])].concat());
    hidden[1] = 0x80 | (hidden.len() - 2) as u8;
    let own = second - 2;
    let cases: [(&str, Vec<u8>, &[u64]); 9] = [
        ("a child of the Audio too long", bad_audio, &[1, 2, 3]),
        ("an entry over the next by four", sized(own + 4), &[1, 2, 3]),
        ("an entry over all of the next", sized(own + three[2].len()), &[1, 2, 3]),
        ("an entry past the Tracks", sized(own + three[2].len() + 9), &[1, 2, 3]),
        ("junk ahead of the second", [&three[0], &[0; 5][..], &three[1], &three[2]].concat(), {
            &[1, 2, 3]
        }),
        ("a number of 0", [sound(1), sound(0), sound(3)].concat(), &[1, 3]),
        ("encodings that do not parse", [&three[0], &coded, &three[2]].map(|e| &e[..]).concat(), {
            &[1, 3]
        }),
        // how to undo its frames lies behind the damage
        ("damage ahead of encodings", [&three[0][..], &hidden, &three[2]].concat(), &[1, 3]),
        ("the last cut", three.concat()[..first + second + 6].to_vec(), &[1, 2]),
    ];
    for (name, entries, want) in cases {
        let film = film(&entries);
        let parsed = opened(&film).unwrap_or_else(|| panic!("{name} opens"));
        let numbers: Vec<u64> = parsed.tracks.iter().map(|track| track.track_number).collect();
        assert_eq!(numbers, want, "{name}");
        assert!(parsed.damage.is_some(), "{name} is told");
        for piece in [1, film.len()] {
            let got = read_by(&film, piece);
            assert!(!got.failed && got.damage.is_some(), "{name}, cut by {piece}");
            assert_eq!(got.frames.len(), 3, "{name}, cut by {piece}");
        }
    }
}

/// A whole Matroska file in the Attachments behind damage is none of what the head states.
#[test]
fn a_file_attached_behind_damage_is_not_taken_for_the_film() {
    let (film, starts) = headed_film(false, &[]);
    let want = three_ways(&film)[0].0.clone();
    let inner = headed_film(false, &[]).0;
    let attached =
        master(id::ATTACHMENTS, &[master(id::ATTACHED_FILE, &[binary(id::FILE_DATA, &inner)])]);
    let broken = [&film[..starts[1]], &[0; 20], &attached, &film[starts[1]..]].concat();
    for (got, _) in three_ways(&broken) {
        assert_eq!(got, want);
    }
}

/// An Info behind damage was found by the children a muxer writes first alone, another one lost
/// the scale and every time with it.
#[test]
fn an_info_behind_damage_keeps_its_scale_whatever_leads_it() {
    let leads: [&[u8]; 5] = [
        &[0x73, 0x84],
        &[0x3C, 0x83, 0xAB],
        &[0x3E, 0x83, 0xBB],
        &[0x3E, 0xB9, 0x23],
        &[0x69, 0x24],
    ];
    for lead in leads {
        let (film, starts) = headed_film(false, &binary(lead, b"film.mkv"));
        let broken = [&film[..starts[3]], &[0; 7], &film[starts[3]..]].concat();
        for (got, _) in three_ways(&broken) {
            assert_eq!(got[3].0, Some(1_000 * MS), "led by {lead:02X?}");
        }
    }
}

/// The SeekHead, the Info and the Tags behind damage were not indexed, so a file had no Cues and
/// no tags.
#[test]
fn what_lies_behind_damage_in_the_head_is_indexed() {
    let head = master(id::EBML, &[text(id::DOC_TYPE, "matroska")]);
    let segment = [id::SEGMENT, &[0xFF]].concat();
    let rest = [
        seek_head(id::CUES, 4000),
        master(id::INFO, &[uint(id::TIMESTAMP_SCALE, MS / 2)]),
        master(id::TAGS, &[master(id::TAG, &[master(id::TARGETS, &[])])]),
        master(id::TRACKS, &[vp8_track()]),
    ]
    .concat();
    let start = head.len() + segment.len();
    for damage in [&[][..], &[0; 9], b"the quick brown fox "] {
        let whole = [&head[..], &segment, damage, &rest].concat();
        let parsed = Parsed::of(&whole).unwrap();
        let seek = parsed.seek_head.unwrap();
        assert_eq!((seek.cues_pos, seek.timestamp_scale), (Some(4000), MS / 2), "{damage:?}");
        assert_eq!(seek.segment_data_start, start as u64);
        let tags = whole.windows(4).position(|four| four == id::TAGS).map(|at| at as u64);
        assert_eq!(parsed.index.unwrap().tags, tags, "{damage:?}");
        assert_eq!(parsed.damage.is_some(), !damage.is_empty());
    }
}

/// A Segment inside another that claims more than that one holds ends with it. A Void of a wrong
/// size at its end then hides nothing of what follows.
#[test]
fn a_segment_claiming_more_than_the_one_around_it_ends_with_it() {
    let clusters = vp8_clusters(2000, 4);
    let mut void = Vec::new();
    ebml::write_id(&mut void, id::VOID);
    ebml::write_size(&mut void, 60);
    void.extend_from_slice(&[0; 9]);
    let film = file(MS, None, &[vp8_track()], &[clusters[..2].concat(), void]);
    let segment = film.windows(4).position(|four| four == id::SEGMENT).unwrap();
    let data = ebml::read_element_header(&film, segment).unwrap().data_start;
    let mut inner = Vec::new();
    ebml::write_id(&mut inner, id::SEGMENT);
    ebml::write_size(&mut inner, 1 << 20);
    inner.extend_from_slice(&film[data..]);
    let mut laid = film[..segment].to_vec();
    el(&mut laid, id::SEGMENT, &inner);
    laid.extend(clusters[2..].concat());
    for (pull, chunk) in MODES {
        let ran = play(&laid, pull, chunk, Seek::None);
        assert!(!ran.failed);
        assert_eq!(clusters_seen(&ran), [0, 1, 2, 3], "pull {pull} chunk {chunk}");
    }
}

/// The same with the Segment behind a Cluster of the one around it, where the head is over, and
/// with a Segment of its own size joined behind one of a size too small.
#[test]
fn a_segment_behind_a_cluster_ends_where_it_or_the_one_around_it_says() {
    let clusters = vp8_clusters(2000, 4);
    let mut void = id::VOID.to_vec();
    ebml::write_size(&mut void, 60);
    void.extend_from_slice(&[0; 9]);
    let mut inner = id::SEGMENT.to_vec();
    ebml::write_size(&mut inner, 1 << 20);
    inner.extend([&clusters[1][..], &void].concat());
    let nested = file(MS, Some(8000.0), &[vp8_track()], &[clusters[0].clone(), inner]);
    let mut short = file(MS, Some(8000.0), &[vp8_track()], &clusters[..1]);
    let size_at = short.windows(4).position(|four| four == id::SEGMENT).unwrap() + 4;
    let header = ebml::read_element_header(&short, size_at - 4).unwrap();
    let (data, claimed) = (header.data_start, header.size.unwrap() - 60);
    short.splice(size_at..data, {
        let mut size = Vec::new();
        ebml::write_size(&mut size, claimed);
        size
    });
    let second = file(MS, Some(8000.0), &[vp8_track()], &[clusters[1].clone(), void]);
    for (name, film) in [("nested", nested), ("joined", [short, second].concat())] {
        let film = [&film[..], &clusters[2..].concat()].concat();
        for (pull, chunk) in MODES {
            let ran = play(&film, pull, chunk, Seek::None);
            assert!(!ran.failed);
            assert_eq!(clusters_seen(&ran), [0, 1, 2, 3], "{name}, pull {pull} chunk {chunk}");
        }
    }
}

/// Each element that claims more than the file holds costs a read at the end and one back at its
/// start. A file made of them is not read over and over.
#[test]
fn a_file_of_elements_claiming_past_its_end_costs_few_reads() {
    // each longer than a read, one that holds the whole file tells its end for nothing
    let picture = |n: u8| cluster(u64::from(n) * 100, &[simple_block(1, 0, 0x80, &[n; 40_000])]);
    let clusters: Vec<Vec<u8>> = (0..200).map(picture).collect();
    let mut void = Vec::new();
    ebml::write_id(&mut void, id::VOID);
    ebml::write_size(&mut void, 1 << 24);
    let laid: Vec<Vec<u8>> =
        clusters.iter().flat_map(|cluster| [cluster.clone(), void.clone()]).collect();
    let film = file(MS, None, &[vp8_track()], &laid);
    let ran = play(&film, true, 0, Seek::None);
    assert!(!ran.failed);
    assert!(clusters_seen(&ran).starts_with(&[0, 1, 2, 3]));
    assert!(ran.asked.len() < 64, "{} reads of {} octets", ran.asked.len(), film.len());
}

/// A film a second a Cluster and a keyframe each 5 s, its Cues ahead of the Clusters. Each
/// Cluster's Timestamp is `ahead` ticks later than its picture.
fn film_cued_in_front(secs: u64, ahead: i16) -> Vec<u8> {
    let mut info = uint(id::TIMESTAMP_SCALE, MS);
    ebml::write_f64(&mut info, id::DURATION, secs as f64 * 1000.0);
    let cues = |from: u64, places: &[u64]| {
        let points: Vec<Vec<u8>> = places
            .iter()
            .zip(0u64..)
            .map(|(at, nth)| {
                let at = binary(id::CUE_CLUSTER_POSITION, &(from + at).to_be_bytes());
                let track = master(id::CUE_TRACK_POSITIONS, &[uint(id::CUE_TRACK, 1), at]);
                master(id::CUE_POINT, &[binary(id::CUE_TIME, &(nth * 5000).to_be_bytes()), track])
            })
            .collect();
        master(id::CUES, &points)
    };
    let (mut clusters, mut places) = (Vec::new(), Vec::new());
    for sec in 0..secs {
        let (key, late) = (sec % 5 == 0, if sec == 0 { 0 } else { ahead });
        if key {
            places.push(clusters.len() as u64);
        }
        let block = simple_block(1, -late, if key { 0x80 } else { 0 }, &[u8::from(!key); 4000]);
        clusters.extend(cluster(sec * 1000 + late as u64, &[block]));
    }
    let head = [master(id::INFO, &[info]), master(id::TRACKS, &[vp8_track()])].concat();
    let at = (seek_head(id::CUES, 0).len() + head.len()) as u64;
    let head = [seek_head(id::CUES, at), head].concat();
    let first = (head.len() + cues(0, &places).len()) as u64;
    let mut film =
        master(id::EBML, &[text(id::DOC_TYPE, "matroska"), uint(id::DOC_TYPE_VERSION, 4)]);
    el(&mut film, id::SEGMENT, &[head, cues(first, &places), clusters].concat());
    film
}

/// Of a download cut short with its Cues in front a seek past the cut has nothing to play. An
/// estimate found pictures of long before the target and read all of them up to the cut.
#[test]
fn a_seek_past_the_cut_of_a_file_cut_short_ends_at_once() {
    let whole = film_cued_in_front(1200, 0);
    let film = &whole[..whole.len() / 2];
    for told in [true, false] {
        for mode in [SeekMode::Keyframe, SeekMode::Accurate] {
            let to = |sec: u64| Seek::Time { to: Timestamp(sec * S), mode };
            let ran = play_as((film, told), (true, 0), 0, to(720), None);
            assert!(!ran.failed);
            let how = format!("told {told}, {mode:?}");
            assert_eq!(ran.pts(), [], "{how}");
            // the start is read until the Cues are in
            let within = (1 << 20)..film.len() as u64;
            assert!(!ran.asked.iter().any(|at| within.contains(at)), "{how}, {:?}", ran.asked);
            let ran = play_as((film, told), (true, 0), 0, to(592), None);
            assert_eq!(ran.pts().first(), Some(&Some(590 * S)), "ahead of the cut, {how}");
        }
    }
}

/// A picture may lie ahead of its Cluster's Timestamp, its cue names the Cluster all the same.
#[test]
fn a_cue_of_a_picture_ahead_of_its_cluster_is_taken_at_its_word() {
    let film = film_cued_in_front(1200, 500);
    let to = Seek::Time { to: Timestamp(722 * S), mode: SeekMode::Accurate };
    let ran = play(&film, true, 0, to);
    assert!(!ran.failed);
    let first = ran.frames.first().expect("a picture");
    assert_eq!((first.pts, first.key), (Some(720 * S), true));
    assert_eq!(ran.pts().len(), 480, "to the end");
    let cued = cluster_offsets(&film)[720] as u64;
    let before = (1 << 20)..cued;
    assert!(!ran.asked.iter().any(|at| before.contains(at)), "{:?}, cued {cued}", ran.asked);
}

/// A film of 600 s with a PGS composition each 10 s, cued with its place by an `app`, the
/// durations of the cue and of the block as given.
fn pgs_film(app: &str, cue_ticks: Option<u8>, block_ticks: Option<u8>) -> Vec<u8> {
    let codec = text(id::CODEC_ID, "S_HDMV/PGS");
    let kids = [uint(id::TRACK_NUMBER, 2), uint(id::TRACK_TYPE, 0x11), codec];
    let mut info = [uint(id::TIMESTAMP_SCALE, MS), text(id::MUXING_APP, app)].concat();
    ebml::write_f64(&mut info, id::DURATION, 600_000.0);
    let head_len = seek_head(id::CUES, 0).len();
    let mut body = vec![0u8; head_len];
    body.extend(master(id::INFO, &[info]));
    body.extend(master(id::TRACKS, &[vp8_track(), master(id::TRACK_ENTRY, &kids)]));
    let mut points = Vec::new();
    for sec in 0..600u64 {
        let (key, at) = (sec % 5 == 0, body.len() as u64);
        let flags = if key { 0x80 } else { 0 };
        let picture = simple_block(1, 0, flags, &[u8::from(!key); 4000]);
        let mut blocks = vec![uint(id::TIMESTAMP, sec * 1000), picture];
        let mut cue = |track: u64, relative: usize, ticks: Option<u8>| {
            let mut place = vec![
                uint(id::CUE_TRACK, track),
                uint(id::CUE_CLUSTER_POSITION, at),
                uint(id::CUE_RELATIVE_POSITION, relative as u64),
            ];
            place.extend(ticks.map(|ticks| binary(id::CUE_DURATION, &[ticks])));
            let place = master(id::CUE_TRACK_POSITIONS, &place);
            points.push(master(id::CUE_POINT, &[uint(id::CUE_TIME, sec * 1000), place]));
        };
        if key {
            cue(1, blocks[0].len(), None);
        }
        if sec % 10 == 0 {
            cue(2, blocks.concat().len(), cue_ticks);
            let mut group = vec![binary(id::BLOCK, &[0x82, 0, 0, 0, 0x16, (sec / 10) as u8])];
            group.extend(block_ticks.map(|ticks| binary(id::BLOCK_DURATION, &[ticks])));
            blocks.push(master(id::BLOCK_GROUP, &group));
        }
        body.extend(master(id::CLUSTER, &blocks));
    }
    let cues_at = body.len() as u64;
    body.extend(master(id::CUES, &points));
    body.splice(..head_len, seek_head(id::CUES, cues_at));
    let mut film =
        master(id::EBML, &[text(id::DOC_TYPE, "matroska"), uint(id::DOC_TYPE_VERSION, 4)]);
    el(&mut film, id::SEGMENT, &body);
    film
}

/// FFmpeg up to 4.4 writes a duration of 0 for one it does not know. The composition is up until
/// the next, a seek between the two shows it, read alone or walked or beside the pictures. The
/// one before it in reach comes too, it may build on that.
#[test]
fn a_composition_of_no_known_duration_is_up_until_the_next() {
    for (app, cue, block) in [
        ("Lavf58.76.100", Some(0), Some(0)),
        ("Lavf62.12.100", None, Some(0)),
        ("another", Some(0), Some(0)),
        ("another", None, None),
    ] {
        let film = pgs_film(app, cue, block);
        for only in [&[1][..], &[0, 1]] {
            let to = Seek::Time { to: Timestamp(515 * S), mode: SeekMode::Accurate };
            let ran = play_as((&film, false), (true, 0), 0, to, Some(only));
            assert!(!ran.failed);
            let sets = ran.frames.iter().filter(|frame| frame.first == 0x16).take(2);
            let shown: Vec<_> = sets.map(|frame| (frame.pts, frame.dur)).collect();
            let how = format!("{app} {cue:?} {block:?}, {only:?}");
            let lasts = [500, 510].map(|sec| (Some(sec * S), Some(10 * S)));
            assert_eq!(shown, lasts, "{how}");
        }
    }
}

/// A duration the block or its cue states is told apart from the time to the next caption, by the
/// Cues or by the block read behind it.
#[test]
fn a_duration_the_file_does_not_state_is_flagged() {
    let ms = |ns: Option<u64>| ns.map(|ns| ns / MS);
    for (cue, block, lasts, filled) in [
        (None, None, 10_000, true),
        (Some(0), Some(0), 10_000, true),
        (None, Some(100), 100, false),
        (Some(100), None, 100, false),
        (Some(100), Some(90), 90, false),
    ] {
        let film = pgs_film("Lavf62.12.100", cue, block);
        for (pull, only) in [(true, &[1][..]), (true, &[0, 1]), (false, &[1])] {
            // a pushed run knows no Cues
            let (lasts, filled) = match (pull, block) {
                (false, None | Some(0)) => (10_000, true),
                _ => (lasts, filled),
            };
            let ran = play_as((&film, false), (pull, 4096), 0, Seek::None, Some(only));
            assert!(!ran.failed);
            let sets: Vec<_> = ran.frames.iter().filter(|frame| frame.first == 0x16).collect();
            let how = format!("{cue:?} {block:?}, pull {pull}, {only:?}");
            assert_eq!(sets.len(), 60, "{how}");
            for set in &sets[..59] {
                assert_eq!((ms(set.dur), set.until_next), (Some(lasts), filled), "{how}");
            }
            assert!(!sets[59].until_next, "{how}, the last has no next");
        }
    }
}

/// Cues of the sound alone place a seek of the pictures near. Where those point past the end of a
/// whole file it goes by the length, it put out nothing.
#[test]
fn a_seek_between_cues_of_another_track_past_the_end_plays() {
    let film = film_cued_by(2, |ticks, at| (ticks, at + 1_000_000));
    for mode in [SeekMode::Keyframe, SeekMode::Accurate] {
        for target in [12, 48, 88] {
            let ran = play(&film, true, 0, Seek::Time { to: Timestamp(target * S), mode });
            assert!(!ran.failed);
            let first = ran.frames.first().expect("a picture");
            let at = first.pts.expect("a time");
            assert!(first.key && at <= target * S, "{mode:?} to {target} s starts at {at}");
            assert_eq!(ran.pts().last(), Some(&Some(89 * S)), "{mode:?} to {target} s");
        }
    }
}

/// Captions alone that played on into a joined file are read by the Cues again behind a seek back
/// into the first.
#[test]
fn a_seek_of_captions_back_into_the_first_of_joined_files_reads_by_its_cues() {
    let film = pgs_film("Lavf62.12.100", None, None);
    let joined = film.repeat(2);
    let to = Seek::Time { to: Timestamp(515 * S), mode: SeekMode::Accurate };
    let ran = play_as((&joined, false), (true, 0), 70, to, Some(&[1]));
    assert!(!ran.failed);
    let back = ran.frames.iter().rposition(|frame| frame.pts == Some(510 * S)).expect("one up");
    let back = &ran.frames[..back].iter().rposition(|frame| frame.pts == Some(510 * S));
    assert!(back.is_some_and(|at| at >= 70), "the seek went back, {back:?}");
    let clusters = cluster_offsets(&film);
    for at in ran.asked.iter().filter(|at| **at < clusters[599] as u64) {
        let sec = clusters.partition_point(|cluster| *cluster as u64 <= *at) - 1;
        assert!(sec % 10 == 0, "a read at {at}, in second {sec}");
    }
}

/// The first three cues are damaged and the Cues begin at 15 s. The pictures before it were left
/// out behind a seek there.
#[test]
fn a_seek_ahead_of_the_first_cue_plays_from_a_keyframe_no_cue_names() {
    let mut film = film_cued_by(1, |ticks, at| (ticks, at));
    let cues = film.windows(4).rposition(|window| window == id::CUES).unwrap();
    let mut at = cues;
    for _ in 0..3 {
        at += film[at..].windows(3).position(|window| window == [0xF7, 0x81, 1]).unwrap();
        film[at] = id::VOID[0];
    }
    // a pushed run reads no Cues and goes by estimate
    let to = Timestamp(12_000 * MS);
    let ran = play(&film, true, 4096, Seek::Time { to, mode: SeekMode::Accurate });
    let first = ran.frames.first().expect("a picture");
    assert!(first.key && first.pts <= Some(to.0), "{:?}", first.pts);
}

/// Attachments that claim 40 MB in a file of 300 KB. A buffer of all they claim was taken.
#[test]
fn attachments_are_read_by_what_the_file_holds_of_them() {
    let clusters = vp8_clusters(100, 20).concat();
    let tracks = master(id::TRACKS, &[vp8_track()]);
    let head_len = seek_head(id::ATTACHMENTS, 0).len();
    let at = (head_len + tracks.len() + clusters.len()) as u64;
    let mut body = [seek_head(id::ATTACHMENTS, at), tracks, clusters].concat();
    ebml::write_id(&mut body, id::ATTACHMENTS);
    ebml::write_size(&mut body, 40 << 20);
    body.extend(master(id::ATTACHED_FILE, &[vec![0; 300_000]]));
    let mut file = master(id::EBML, &[text(id::DOC_TYPE, "matroska")]);
    el(&mut file, id::SEGMENT, &body);
    let ran = play(&file, true, 4096, Seek::None);
    assert_eq!(ran.frames.len(), 60);
    assert!((300_000..=1 << 20).contains(&ran.most), "{} octets in one read", ran.most);
}

/// The first keyframe lies past the target, so the walk starts over once it was read. The lace held
/// for the sound to start with was read a second time and went out twice.
#[test]
fn a_walk_that_starts_over_hands_out_no_sound_twice() {
    let sound = [uint(id::TRACK_NUMBER, 2), uint(id::TRACK_TYPE, 2), text(id::CODEC_ID, "A_AC3")];
    let lace = |rel: i16, first: u8| {
        let frames = (first..first + 4).flat_map(|frame| [frame; 8]);
        simple_block(2, rel, 0x84, &[3].into_iter().chain(frames).collect::<Vec<u8>>())
    };
    let clusters: Vec<Vec<u8>> = (0..10u8)
        .map(|sec| {
            let picture = simple_block(1, 83, 0x80, &[0; 4000]);
            let blocks = [lace(0, 100 + sec * 8), picture, lace(500, 104 + sec * 8)];
            cluster(u64::from(sec) * 1000, &blocks)
        })
        .collect();
    let film = file(MS, Some(10_000.0), &[vp8_track(), master(id::TRACK_ENTRY, &sound)], &clusters);
    for (to, from) in [(82, 100), (1_082, 108)] {
        let to = Timestamp(to * MS);
        let ran = play(&film, true, 4096, Seek::Time { to, mode: SeekMode::Accurate });
        let heard: Vec<u8> = ran.frames.iter().map(|f| f.first).filter(|f| *f >= 100).collect();
        assert_eq!(heard[0], from);
        assert!(heard.windows(2).all(|pair| pair[1] == pair[0] + 1), "{heard:?}");
    }
}
