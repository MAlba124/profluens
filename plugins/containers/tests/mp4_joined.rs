//! A pulled `mp4demux` asks a source that reads in order for few long ranges and one that reads
//! at once for a range a reframed sample, and puts out what a pushed one does either way.

#![cfg(feature = "mp4_demux")]
// Tests own their fixtures and their recordings.
#![allow(clippy::disallowed_methods)]

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use profluens_containers::mp4::{Mp4Demux, Mp4Reader};
use profluens_core::batch::Inputs;
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::format::OfferDesc;
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::memory::Memory;
use profluens_core::pipeline::Pipeline;
use profluens_core::pull::Ask;

/// 30 s of H.264 beside AAC as ffmpeg writes it with the `moov` in front, None without ffmpeg.
fn movie() -> Option<Arc<Vec<u8>>> {
    static CACHED: OnceLock<Option<Arc<Vec<u8>>>> = OnceLock::new();
    CACHED
        .get_or_init(|| {
            let path =
                std::env::temp_dir().join(format!("pf_mp4_joined_{}.mp4", std::process::id()));
            let ok = std::process::Command::new("ffmpeg")
                .env_remove("LD_LIBRARY_PATH")
                .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=d=30:s=320x240:r=24"])
                .args(["-f", "lavfi", "-i", "sine=d=30:r=48000", "-map", "0:v", "-map", "1:a"])
                .args(["-pix_fmt", "yuv420p", "-c:v", "libx264", "-c:a", "aac"])
                .args(["-movflags", "+faststart"])
                .arg(&path)
                .status()
                .is_ok_and(|s| s.success());
            let file = ok.then(|| std::fs::read(&path).ok()).flatten();
            let _ = std::fs::remove_file(&path);
            if file.is_none() {
                eprintln!("ffmpeg could not make the movie, skipped");
            }
            file.map(Arc::new)
        })
        .clone()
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

static SRC: ElementDesc = desc("src", &[], &SRC_PADS);
static REC: ElementDesc = desc("rec", &SINK_PADS, &[]);

/// Pushes the file, or serves the demuxer's asks and counts them, saying it reads them in order
/// or not.
struct Src {
    data: Arc<Vec<u8>>,
    at: usize,
    asks: Option<(Arc<AtomicU32>, bool)>,
    /// The most bytes asked by one pass.
    most: Arc<AtomicU64>,
}

impl Element for Src {
    fn desc(&self) -> &'static ElementDesc {
        &SRC
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        if let Some((_, in_order)) = &self.asks {
            ctx.offer_ranges(SrcPad(0));
            ctx.serve_in_order(SrcPad(0), *in_order);
        }
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        let Some((asks, _)) = &self.asks else {
            if self.at >= self.data.len() {
                return Ok(Flow::Eos);
            }
            let Some(mut buf) = ctx.try_alloc() else {
                return Ok(Flow::Ok);
            };
            let n = buf.memory.capacity().min(self.data.len() - self.at).min(1000);
            buf.memory.as_mut_full()[..n].copy_from_slice(&self.data[self.at..self.at + n]);
            buf.memory.set_len(n);
            ctx.out(SrcPad(0)).push(buf);
            self.at += n;
            return Ok(Flow::Ok);
        };
        let mut waiting = 0;
        while let Some(Ask { offset, len, tag, mut buf }) = ctx.next_ask(SrcPad(0)) {
            waiting += u64::from(len);
            self.most.fetch_max(waiting, Ordering::Relaxed);
            asks.fetch_add(1, Ordering::Relaxed);
            let from = (offset as usize).min(self.data.len());
            let to = (from + len as usize).min(self.data.len());
            buf.memory.as_mut_full()[..to - from].copy_from_slice(&self.data[from..to]);
            buf.memory.set_len(to - from);
            ctx.serve(SrcPad(0), tag, buf);
        }
        Ok(if ctx.asks_over(SrcPad(0)) { Flow::Eos } else { Flow::Ok })
    }
}

type Out = (Option<u64>, u32, Vec<u8>);

/// What came out, and the buffers themselves.
struct Rec(Arc<Mutex<Vec<Out>>>, Arc<Mutex<Vec<Memory>>>);

impl Element for Rec {
    fn desc(&self) -> &'static ElementDesc {
        &REC
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let mut out = self.0.lock().unwrap();
        while let Some(buf) = inputs.pop() {
            out.push((buf.pts.nanos(), buf.flags.0, buf.memory.data().to_vec()));
            let mut kept = self.1.lock().unwrap();
            if kept.len() < kept.capacity() {
                kept.push(buf.memory);
            }
        }
        Ok(Flow::Ok)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Read {
    Pushed,
    AtOnce,
    InOrder,
}

/// What each pad puts out and the ranges asked, none for a pushed file.
fn pads(file: &Arc<Vec<u8>>, read: Read, remux: bool) -> (Vec<Vec<Out>>, u32) {
    let run = run(file, read, remux, 0);
    (run.pads, run.asks)
}

struct Run {
    pads: Vec<Vec<Out>>,
    asks: u32,
    /// The first buffers of every pad, as many as told.
    kept: Vec<Memory>,
    most: u64,
}

fn run(file: &Arc<Vec<u8>>, read: Read, remux: bool, keep: usize) -> Run {
    let kept = Arc::new(Mutex::new(Vec::with_capacity(keep)));
    let most = Arc::new(AtomicU64::new(0));
    let asks = Arc::new(AtomicU32::new(0));
    let mut p = Pipeline::new();
    let pulled = (read != Read::Pushed).then(|| (Arc::clone(&asks), read == Read::InOrder));
    let src = p.add(Src { data: Arc::clone(file), at: 0, asks: pulled, most: Arc::clone(&most) });
    let demux = match remux {
        true => p.add(Mp4Demux::passthrough(file.to_vec())),
        false => p.add(Mp4Demux::new(file.to_vec())),
    };
    p.link(src.src(SrcPad(0)), demux.sink(Mp4Demux::IN)).expect("link");
    let added = p.preroll().expect("preroll").srcs;
    let recs: Vec<Arc<Mutex<Vec<Out>>>> = added.iter().map(|_| Arc::default()).collect();
    for (pad, rec) in added.iter().zip(&recs) {
        let sink = p.add(Rec(Arc::clone(rec), Arc::clone(&kept)));
        p.link(pad.element.src(pad.pad), sink.sink(SinkPad(0))).expect("link");
    }
    p.run().expect("run");
    let pads = recs.iter().map(|rec| std::mem::take(&mut *rec.lock().unwrap())).collect();
    let kept = std::mem::take(&mut *kept.lock().unwrap());
    Run { pads, asks: asks.load(Ordering::Relaxed), kept, most: most.load(Ordering::Relaxed) }
}

fn assert_same(pushed: &[Vec<Out>], pulled: &[Vec<Out>], what: &str) {
    let counts: Vec<usize> = pushed.iter().map(Vec::len).collect();
    assert!(counts.len() == 2 && counts.iter().all(|n| *n > 700), "{what} {counts:?}");
    for (n, (a, b)) in pushed.iter().zip(pulled).enumerate() {
        assert_eq!(a.len(), b.len(), "{what} pad {n}");
        for (k, (a, b)) in a.iter().zip(b).enumerate() {
            assert_eq!(a, b, "{what} pad {n} buffer {k}");
        }
    }
}

/// The video is reframed to Annex B. Read in order its samples share ranges with the audio's
/// and each is a copy of its bytes there, the ranges growing with what was read. Read at once
/// each has the range it is rewritten in, as many ranges as pictures at least.
#[test]
fn samples_read_in_shared_ranges_or_alone_come_out_as_pushed() {
    let Some(file) = movie() else { return };
    let (pushed, _) = pads(&file, Read::Pushed, false);
    let samples = Mp4Reader::new(&file).expect("resolves").tables().sample_count() as u64;
    let pictures = pushed.iter().map(Vec::len).min().unwrap_or(0) as u64 - 1;

    let (pulled, asks) = pads(&file, Read::InOrder, false);
    assert_same(&pushed, &pulled, "in order");
    assert!(u64::from(asks) * 3 < samples, "{asks} ranges in order, {samples} samples");

    let (pulled, asks) = pads(&file, Read::AtOnce, false);
    assert_same(&pushed, &pulled, "at once");
    assert!(u64::from(asks) >= pictures, "{asks} ranges at once, {pictures} pictures");
}

fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = ((8 + body.len()) as u32).to_be_bytes().to_vec();
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    out
}

fn full(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    boxed(kind, &[&[0u8; 4], body].concat())
}

fn be32(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_be_bytes()).collect()
}

/// One track of raw samples a millisecond apart, every one in a single chunk behind the `moov`.
fn raw_movie(samples: &[Vec<u8>]) -> Vec<u8> {
    let n = samples.len() as u32;
    let moov = |offset: u32| {
        let mut tkhd = vec![0u8; 8];
        tkhd.extend(be32(&[1, 0, 0]));
        tkhd.extend([0u8; 60]);
        let mut hdlr = vec![0u8; 4];
        hdlr.extend_from_slice(b"vide");
        hdlr.extend([0u8; 13]);
        let stsd = [be32(&[1]), boxed(b"raw ", &[0u8; 8])].concat();
        let stsz = [be32(&[0, n]), samples.iter().flat_map(|s| be32(&[s.len() as u32])).collect()];
        let stbl = [
            full(b"stsd", &stsd),
            full(b"stts", &be32(&[1, n, 1])),
            full(b"stsz", &stsz.concat()),
            full(b"stsc", &be32(&[1, 1, n, 1])),
            full(b"stco", &be32(&[1, offset])),
        ]
        .concat();
        let mut mdhd = vec![0u8; 8];
        mdhd.extend(be32(&[1000, n, 0]));
        let mdia =
            [full(b"mdhd", &mdhd), full(b"hdlr", &hdlr), boxed(b"minf", &boxed(b"stbl", &stbl))]
                .concat();
        let trak = boxed(b"trak", &[full(b"tkhd", &tkhd), boxed(b"mdia", &mdia)].concat());
        let mut mvhd = vec![0u8; 8];
        mvhd.extend(be32(&[1000, n]));
        mvhd.extend([0u8; 80]);
        boxed(b"moov", &[full(b"mvhd", &mvhd), trak].concat())
    };
    let ftyp = boxed(b"ftyp", b"isom\0\0\0\0isom");
    let head_len = (ftyp.len() + moov(0).len()) as u32;
    [ftyp, moov(head_len + 8), boxed(b"mdat", &samples.concat())].concat()
}

/// Runs of samples of no bytes and of one byte, each longer than a plan holds at once, are
/// walked in full and in order. Those of no bytes put nothing out, the samples between them
/// come out at their own times as pushed.
#[test]
fn long_runs_of_samples_of_few_or_no_bytes_come_out_whole_and_in_order() {
    const RUN_LEN: usize = 40_000;
    let mut samples = Vec::new();
    for k in 0..4u8 {
        samples.extend(std::iter::repeat_n(Vec::new(), RUN_LEN));
        samples.push(vec![k; 100 + usize::from(k)]);
    }
    samples.extend((0..RUN_LEN).map(|n| vec![(n % 251) as u8]));
    let want: Vec<(Option<u64>, Vec<u8>)> = samples
        .iter()
        .enumerate()
        .filter(|(_, s)| !s.is_empty())
        .map(|(n, s)| (Some(n as u64 * 1_000_000), s.clone()))
        .collect();
    let file = Arc::new(raw_movie(&samples));
    let times = |out: &[Out]| -> Vec<(Option<u64>, Vec<u8>)> {
        out.iter().map(|(pts, _, data)| (*pts, data.clone())).collect()
    };
    for remux in [false, true] {
        let (pushed, _) = pads(&file, Read::Pushed, remux);
        assert_eq!(pushed.len(), 1);
        assert!(times(&pushed[0]) == want, "pushed, remux {remux}");
        for read in [Read::InOrder, Read::AtOnce] {
            let (pulled, _) = pads(&file, read, remux);
            assert!(pulled == pushed, "remux {remux} in order {}", read == Read::InOrder);
        }
    }
}

/// Of samples that need no rewrite the large ones share the slot of their range, a small one has
/// a slot of its own. A source that reads at once is asked little ahead of the walk.
#[test]
fn large_samples_as_stored_are_views_of_their_range_and_few_are_read_ahead() {
    let samples: Vec<Vec<u8>> =
        (0..600).map(|at| vec![at as u8; if at % 3 == 1 { 300 } else { 20_000 }]).collect();
    let file = Arc::new(raw_movie(&samples));
    let run = run(&file, Read::AtOnce, false, 60);
    assert!(run.pads[0].iter().map(|out| &out.2).eq(&samples), "every sample out as stored");
    assert!(run.most <= (2 << 20) + (256 << 10), "{} bytes asked at once", run.most);
    let slots: Vec<_> = run.kept.iter().map(|memory| memory.slot_id().expect("pooled")).collect();
    let beside = |at: usize| slots.iter().filter(|slot| **slot == slots[at]).count() - 1;
    let shared = (0..slots.len()).filter(|at| beside(*at) > 0).count();
    assert!(shared >= 30, "{shared} of 40 large samples share a range");
    assert!((0..slots.len()).filter(|at| at % 3 == 1).all(|at| beside(at) == 0));
}

/// A remux puts its samples out as views of their ranges, long from the first whatever the
/// source, so few buffers hold many samples.
#[test]
fn a_remux_reads_long_ranges_from_the_first() {
    let Some(file) = movie() else { return };
    let (pushed, _) = pads(&file, Read::Pushed, true);
    for read in [Read::InOrder, Read::AtOnce] {
        let (pulled, asks) = pads(&file, read, true);
        assert_same(&pushed, &pulled, "remux");
        assert!(asks < 40, "{asks} ranges for {} bytes", file.len());
    }
}
