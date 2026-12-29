#![cfg(all(feature = "mkv_demux", feature = "mp4_demux", feature = "mp4_mux"))]
// Tests own their fixtures and staging Vecs.
#![allow(clippy::disallowed_methods)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use profluens_codec_parsers::config::{NalCodec, ParamSets};
use profluens_containers::mkv::mux_multi::{HELD_BUFS, STALL_NS, WAIT_NS};
use profluens_containers::mkv::{MatroskaReader, MkvMux, MkvMuxN};
use profluens_containers::mp4::Mp4Reader;
use profluens_containers::mp4::mux::{Mode, Mp4Mux, short_free};
use profluens_core::batch::Inputs;
use profluens_core::buffer::{Buffer, BufferFlags};
use profluens_core::clock::{Clock, MockClock};
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::format::{ConstraintDesc, FieldDesc, OfferDesc, ValueDesc};
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::pipeline::Pipeline;
use profluens_core::time::Timestamp;

static FIELDS: [FieldDesc; 5] = [
    FieldDesc { field: "width", allowed: ConstraintDesc::Any, preferred: None },
    FieldDesc { field: "height", allowed: ConstraintDesc::Any, preferred: None },
    FieldDesc { field: "rate", allowed: ConstraintDesc::Any, preferred: None },
    FieldDesc { field: "channels", allowed: ConstraintDesc::Any, preferred: None },
    FieldDesc { field: "delay", allowed: ConstraintDesc::Any, preferred: None },
];
static SRC_OFFERS: [OfferDesc; 3] = [
    OfferDesc { family: "h264/annexb", fields: &FIELDS },
    OfferDesc { family: "aac", fields: &FIELDS },
    OfferDesc::any("subtitle/srt"),
];
static SRC_PADS: [PadDesc; 1] = [PadDesc { name: "src", offers: &SRC_OFFERS }];
static SRC_DESC: ElementDesc = ElementDesc {
    name: "annsrc",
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

/// The slot of a stepped source's pool, a frame past it takes its bytes of the budget.
const SLOT: usize = 8192;

#[derive(Clone)]
struct Frame {
    pts: u64,
    dur: u64,
    key: bool,
    /// Flagged `HEADER`, a codec head sent again mid-stream.
    head: bool,
    bytes: Vec<u8>,
}

/// The sink's count as the watching source waits for it to stand still.
#[derive(Clone, Copy)]
struct Settling {
    since: Instant,
    count: usize,
    moved: Instant,
    rest: Duration,
}

impl Settling {
    /// The sink runs when it is scheduled, so its count says what the mux let go once it rests.
    const REST: Duration = Duration::from_millis(100);
    /// `mkvmuxn` waits up to `STALL_NS` for a stalled pad, from the header on where that came late.
    const REST_PAST_STALL: Duration = Duration::from_millis(STALL_NS / 1_000_000 + 200);
    /// The most a wait takes past its rest.
    const MOST: Duration = Duration::from_millis(600);

    fn over(&self) -> bool {
        self.since.elapsed() > Self::MOST + self.rest
            || self.count > 0 && self.moved.elapsed() > self.rest
    }
}

struct Src {
    family: &'static str,
    fields: Vec<(&'static str, ValueDesc)>,
    head: Vec<u8>,
    frames: Vec<Frame>,
    at: usize,
    head_sent: bool,
    stall: Option<(usize, Arc<AtomicBool>)>,
    done: Option<Arc<AtomicBool>>,
    watch: Option<(usize, Arc<AtomicUsize>, Arc<AtomicUsize>)>,
    settling: Option<Settling>,
    rest: Duration,
    /// Set once frame `.0` is sent.
    signal: Option<(usize, Arc<AtomicBool>)>,
    /// Passes in a row on a dry pool before the source fails, so a stall ends the run.
    give_up: Option<u32>,
    dry: u32,
    /// Working slots taken before each frame and let go once it is out, as an encoder's own.
    keep: usize,
    kept: Vec<Buffer>,
    /// Looks again each ms on a dry pool, else only when a slot comes back.
    poll: bool,
}

#[derive(Debug)]
struct Starved {
    at: usize,
}

impl std::fmt::Display for Starved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "source starved on its pool at frame {}", self.at)
    }
}

impl std::error::Error for Starved {}

impl Src {
    const OUT: SrcPad = SrcPad(0);

    fn new(
        family: &'static str,
        fields: Vec<(&'static str, ValueDesc)>,
        head: Vec<u8>,
        frames: Vec<Frame>,
    ) -> Self {
        Self {
            family,
            fields,
            head,
            frames,
            at: 0,
            head_sent: false,
            stall: None,
            done: None,
            watch: None,
            settling: None,
            rest: Settling::REST,
            signal: None,
            give_up: None,
            dry: 0,
            keep: 0,
            kept: Vec::new(),
            poll: true,
        }
    }

    /// A dry pool, the slot's return wakes the source, a poll looks again besides.
    fn dry(&self, ctx: &mut Ctx) {
        if self.poll {
            ctx.wake_within(Duration::from_millis(1));
        }
    }

    fn emit(ctx: &mut Ctx, bytes: &[u8], f: Option<&Frame>) -> bool {
        let taken = match bytes.len() > SLOT {
            true => ctx.try_alloc_sized(bytes.len()).expect("a frame within the budget"),
            false => ctx.try_alloc(),
        };
        let Some(mut buf) = taken else {
            return false;
        };
        buf.memory.as_mut_full()[..bytes.len()].copy_from_slice(bytes);
        buf.memory.set_len(bytes.len());
        if let Some(f) = f {
            buf.pts = Timestamp::from_nanos(f.pts);
            if f.dur != 0 {
                buf.duration = Timestamp::from_nanos(f.dur);
            }
            buf.flags = if f.key { BufferFlags::KEYFRAME } else { BufferFlags::DELTA };
            if f.head {
                buf.flags |= BufferFlags::HEADER;
            }
        }
        ctx.out(Self::OUT).push(buf);
        true
    }
}

impl Element for Src {
    fn desc(&self) -> &'static ElementDesc {
        &SRC_DESC
    }
    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        ctx.announce_format(Self::OUT, self.family, &self.fields);
        Ok(())
    }
    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        if !self.head_sent {
            if !self.head.is_empty() && !Self::emit(ctx, &self.head.clone(), None) {
                self.dry(ctx);
                return Ok(Flow::Ok);
            }
            self.head_sent = true;
        }
        if self.at >= self.frames.len() {
            self.kept.clear();
            if let Some(d) = &self.done {
                d.store(true, Ordering::Release);
            }
            return Ok(Flow::Eos);
        }
        if let Some((i, flag)) = &self.stall
            && self.at == *i
            && !flag.load(Ordering::Acquire)
        {
            ctx.wake_within(Duration::from_millis(1));
            return Ok(Flow::Ok);
        }
        if let Some((i, sink, seen)) = &self.watch
            && self.at == *i
        {
            let (now, count) = (Instant::now(), sink.load(Ordering::Acquire));
            let rest = self.rest;
            let at = self.settling.get_or_insert(Settling { since: now, count, moved: now, rest });
            if at.count != count {
                (at.count, at.moved) = (count, now);
            }
            if !at.over() {
                ctx.wake_within(Duration::from_millis(1));
                return Ok(Flow::Ok);
            }
            seen.store(count, Ordering::Release);
        }
        while self.kept.len() < self.keep {
            let Some(buf) = ctx.try_alloc() else {
                self.dry(ctx);
                return Ok(Flow::Ok);
            };
            self.kept.push(buf);
        }
        let f = self.frames[self.at].clone();
        if Self::emit(ctx, &f.bytes, Some(&f)) {
            self.kept.clear();
            if let Some((i, flag)) = &self.signal
                && self.at == *i
            {
                flag.store(true, Ordering::Release);
            }
            self.at += 1;
            self.dry = 0;
        } else {
            self.dry += 1;
            if self.give_up.is_some_and(|most| self.dry > most) {
                return Err(Error::element_failed(ctx.element(), Starved { at: self.at }));
            }
            self.dry(ctx);
        }
        Ok(Flow::Ok)
    }
}

static SINK_OFFERS: [OfferDesc; 1] = [OfferDesc::any("bytes")];
static SINK_PADS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &SINK_OFFERS }];
static SINK_DESC: ElementDesc = ElementDesc {
    name: "collect",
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

struct Collect {
    bytes: Arc<Mutex<Vec<u8>>>,
    count: Arc<AtomicUsize>,
}

impl Collect {
    const IN: SinkPad = SinkPad(0);
}

impl Element for Collect {
    fn desc(&self) -> &'static ElementDesc {
        &SINK_DESC
    }
    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let mut b = self.bytes.lock().unwrap();
        while let Some(buf) = inputs.pop() {
            b.extend_from_slice(buf.memory.data());
        }
        self.count.store(b.len(), Ordering::Release);
        Ok(Flow::Ok)
    }
    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if let Event::Patch { offset, data } = event {
            let mut b = self.bytes.lock().unwrap();
            let at = *offset as usize;
            b[at..at + data.len()].copy_from_slice(data.data());
        }
        Ok(())
    }
}

fn hex(s: &str) -> Vec<u8> {
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}

fn sets() -> Vec<u8> {
    let rec = hex("0142c00affe100176742c00ad9020db0110000030001000003001e0f12264801000568cb83cb20");
    profluens_codec_parsers::record::nal_head_from_config(&rec, false).unwrap().0
}

fn picture(k: usize, key: bool) -> Vec<u8> {
    let mut b = vec![0, 0, 0, 1, if key { 0x65 } else { 0x41 }];
    b.extend((0..60 + k % 40).map(|i| (i * 7 + k) as u8 | 1));
    b
}

fn length_prefixed(p: &[u8]) -> Vec<u8> {
    let mut out = ((p.len() - 4) as u32).to_be_bytes().to_vec();
    out.extend_from_slice(&p[4..]);
    out
}

fn video(n: usize) -> Vec<Frame> {
    let order = |k: usize| -> usize {
        match k % 3 {
            0 => k,
            1 => k + 2,
            _ => k - 1,
        }
    };
    (0..n)
        .map(|k| {
            let shown = if k + 2 >= n { k } else { order(k) };
            let key = k % 25 == 0;
            Frame {
                pts: shown as u64 * 40_000_000,
                dur: 0,
                key,
                head: false,
                bytes: picture(k, key),
            }
        })
        .collect()
}

fn audio(n: usize) -> Vec<Frame> {
    (0..n)
        .map(|k| {
            let ms = ((k * 1024) as f64 / 48.0).round() as u64;
            Frame {
                pts: ms * 1_000_000,
                dur: 0,
                key: true,
                head: false,
                bytes: vec![0x21, k as u8, 0x5A, 0xA5, (k >> 8) as u8],
            }
        })
        .collect()
}

fn cue(pts_ms: u64, dur_ms: u64, text: &str) -> Frame {
    Frame {
        pts: pts_ms * 1_000_000,
        dur: dur_ms * 1_000_000,
        key: true,
        head: false,
        bytes: text.as_bytes().to_vec(),
    }
}

fn video_src(frames: Vec<Frame>) -> Src {
    Src::new(
        "h264/annexb",
        vec![("width", ValueDesc::Int(128)), ("height", ValueDesc::Int(96))],
        sets(),
        frames,
    )
}

fn audio_src(frames: Vec<Frame>) -> Src {
    let fields = vec![
        ("rate", ValueDesc::Int(48_000)),
        ("channels", ValueDesc::Int(2)),
        ("delay", ValueDesc::Int(21_333_333)),
    ];
    Src::new("aac", fields, vec![0x11, 0x90], frames)
}

fn text_src(frames: Vec<Frame>) -> Src {
    Src::new("subtitle/srt", Vec::new(), Vec::new(), frames)
}

fn run(
    srcs: Vec<Src>,
    mux: Box<dyn Element>,
    ins: [SinkPad; 8],
    out: SrcPad,
    pool: Option<u32>,
) -> (Vec<u8>, Arc<AtomicUsize>) {
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let count = Arc::new(AtomicUsize::new(0));
    let mut p = Pipeline::new();
    let m = p.add_boxed(mux);
    let sink = p.add(Collect { bytes: Arc::clone(&bytes), count: Arc::clone(&count) });
    for (i, s) in srcs.into_iter().enumerate() {
        let video = s.family == "h264/annexb";
        let e = p.add(s);
        if video && let Some(slots) = pool {
            p.set_element_pool(e, 4096, slots);
        }
        p.link(e.src(Src::OUT), m.sink(ins[i])).expect("src -> mux");
    }
    p.link(m.src(out), sink.sink(Collect::IN)).expect("mux -> sink");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(p.run().map(|_| ()).map_err(|e| format!("{e:?}")));
    });
    match rx.recv_timeout(Duration::from_secs(60)) {
        Ok(r) => r.expect("the mux runs"),
        Err(_) => panic!("the mux did not finish in a minute"),
    }
    let b = bytes.lock().unwrap().clone();
    (b, count)
}

type Got = (Vec<u8>, u64, bool);

fn read(file: &[u8], fragmented: bool) -> (Mp4Reader, Vec<Vec<Got>>) {
    let head = match fragmented {
        true => {
            let moof = file.windows(4).position(|w| w == b"moof").expect("a fragment") - 4;
            &file[..moof]
        }
        false => file,
    };
    let mut r = Mp4Reader::new(head).expect("the moov resolves");
    r.push_bytes(file);
    let mut got = vec![Vec::new(); r.tracks().len()];
    while let Some(s) = r.next_sample() {
        let ns = r.tracks()[s.track_index].stamp_ns(s.pts);
        got[s.track_index].push((s.payload.data().to_vec(), ns, s.sync));
    }
    (r, got)
}

#[test]
fn annex_b_aac_and_cues_round_trip_both_ways() {
    let (v, a) = (video(50), audio(94));
    let cues = vec![cue(200, 500, "one"), cue(1000, 300, "two"), cue(1300, 400, "three")];
    let mut want_rec = ParamSets::new(NalCodec::H264);
    want_rec.absorb(&sets()).unwrap();
    let want_rec = want_rec.record().unwrap();
    for mode in [Mode::Progressive, Mode::Fragmented] {
        let srcs = vec![video_src(v.clone()), audio_src(a.clone()), text_src(cues.clone())];
        let (file, _) =
            run(srcs, Box::new(Mp4Mux::tracks(mode, 3)), Mp4Mux::INS, Mp4Mux::OUT, None);
        let (r, got) = read(&file, mode == Mode::Fragmented);
        assert_eq!(r.tracks().len(), 3, "{mode:?}");
        assert_eq!(r.tracks()[0].entry.config_record, want_rec, "the avcC of the in-band sets");
        assert_eq!(r.tracks()[1].entry.config_record, vec![0x11, 0x90]);
        assert_eq!(r.tracks()[1].media_time, 1024, "the declared delay is the audio edit");
        assert_eq!(r.tracks()[2].family(), "subtitle/srt");

        assert_eq!(got[0].len(), v.len(), "{mode:?} pictures");
        for (i, (g, f)) in got[0].iter().zip(&v).enumerate() {
            assert_eq!(g.0, length_prefixed(&f.bytes), "{mode:?} picture {i} bytes");
            assert!(
                g.1.abs_diff(f.pts) <= 12_000,
                "{mode:?} picture {i} at {} ns, sent at {} ns",
                g.1,
                f.pts
            );
            assert_eq!(g.2, f.key, "{mode:?} picture {i} sync");
        }
        assert_eq!(got[1].len(), a.len(), "{mode:?} audio frames");
        for (i, (g, f)) in got[1].iter().zip(&a).enumerate() {
            assert_eq!(g.0, f.bytes, "{mode:?} audio {i}");
            assert_eq!(
                g.1,
                (i as u64 * 1024) * 1_000_000_000 / 48_000,
                "{mode:?} audio {i} on the frame grid"
            );
        }
        let text: Vec<(Vec<u8>, u64)> =
            got[2].iter().map(|g| (g.0.clone(), g.1 / 1_000_000)).collect();
        let sample = |s: &str| {
            let mut b = (s.len() as u16).to_be_bytes().to_vec();
            b.extend_from_slice(s.as_bytes());
            b
        };
        let want = vec![
            (sample("one"), 200),
            (vec![0, 0], 700),
            (sample("two"), 1000),
            (sample("three"), 1300),
        ];
        assert_eq!(text, want, "{mode:?} cues");
    }
}

fn sparse_sources(cue_late: bool) -> (Vec<Src>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let sink_seen = Arc::new(AtomicUsize::new(0));
    let sink_count = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(AtomicBool::new(false));
    let mut v = video_src(video(250));
    v.done = Some(Arc::clone(&done));
    v.watch = Some((240, Arc::clone(&sink_count), Arc::clone(&sink_seen)));
    let a = audio_src(audio(94));
    let mut t = match cue_late {
        true => text_src(vec![cue(1000, 1000, "early"), cue(9500, 400, "late")]),
        false => audio_src(audio(400)),
    };
    t.stall = Some((1, Arc::clone(&done)));
    (vec![v, a, t], sink_count, sink_seen)
}

#[test]
fn a_sparse_input_and_an_early_end_hold_mp4mux_back_by_a_bound() {
    for mode in [Mode::Progressive, Mode::Fragmented] {
        let (srcs, count, seen) = sparse_sources(true);
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let mut p = Pipeline::new();
        let m = p.add(Mp4Mux::tracks(mode, 3));
        let sink = p.add(Collect { bytes: Arc::clone(&bytes), count: Arc::clone(&count) });
        for (i, s) in srcs.into_iter().enumerate() {
            let video = s.family == "h264/annexb";
            let e = p.add(s);
            if video {
                p.set_element_pool(e, 4096, 56);
            }
            p.link(e.src(Src::OUT), m.sink(Mp4Mux::INS[i])).expect("src -> mux");
        }
        p.link(m.src(Mp4Mux::OUT), sink.sink(Collect::IN)).expect("mux -> sink");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(p.run().map(|_| ()).map_err(|e| format!("{e:?}")));
        });
        match rx.recv_timeout(Duration::from_secs(60)) {
            Ok(r) => r.expect("the mux runs"),
            Err(_) => panic!("{mode:?}: the mux stalled on the sparse input"),
        }
        let file = bytes.lock().unwrap().clone();
        let early = seen.load(Ordering::Acquire);
        assert!(
            early > file.len() / 2,
            "{mode:?}: {early} of {} bytes out before the video ended",
            file.len()
        );
        let (_, got) = read(&file, mode == Mode::Fragmented);
        assert_eq!(got[0].len(), 250, "{mode:?} every picture");
        assert_eq!(got[1].len(), 94, "{mode:?} the audio that ended early");
        let cues: Vec<u64> =
            got[2].iter().filter(|g| g.0.len() > 2).map(|g| g.1 / 1_000_000).collect();
        assert_eq!(cues, vec![1000, 9500], "{mode:?} the late cue keeps its stamp");
    }
}

#[test]
fn a_stalled_input_holds_mkvmuxn_back_by_a_bound() {
    let (mut srcs, count, seen) = sparse_sources(false);
    srcs[0].rest = Settling::REST_PAST_STALL;
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let mut p = Pipeline::new();
    let m = p.add(MkvMux::multi(3));
    let sink = p.add(Collect { bytes: Arc::clone(&bytes), count: Arc::clone(&count) });
    for (i, s) in srcs.into_iter().enumerate() {
        let video = s.family == "h264/annexb";
        let e = p.add(s);
        if video {
            p.set_element_pool(e, 4096, 56);
        }
        p.link(e.src(Src::OUT), m.sink(MkvMuxN::INS[i])).expect("src -> mux");
    }
    p.link(m.src(MkvMuxN::OUT), sink.sink(Collect::IN)).expect("mux -> sink");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(p.run().map(|_| ()).map_err(|e| format!("{e:?}")));
    });
    match rx.recv_timeout(Duration::from_secs(60)) {
        Ok(r) => r.expect("the mux runs"),
        Err(_) => panic!("mkvmuxn stalled on the stalled input"),
    }
    let file = bytes.lock().unwrap().clone();
    let early = seen.load(Ordering::Acquire);
    assert!(early > file.len() / 2, "{early} of {} bytes out before the video ended", file.len());
    let mut r = MatroskaReader::new();
    r.push(&file).expect("the output parses");
    let mut per = [0usize; 3];
    while let Some(f) = r.next_frame() {
        per[f.track_number as usize - 1] += 1;
    }
    assert_eq!(per, [250, 94, 400], "every frame of every track");
    assert_eq!(r.tracks()[0].codec_id, "V_MPEG4/ISO/AVC");
    let mut want = ParamSets::new(NalCodec::H264);
    want.absorb(&sets()).unwrap();
    assert_eq!(r.tracks()[0].codec_private, want.record().unwrap(), "the avcC of the in-band sets");
}

#[test]
fn entries_name_the_tracks() {
    let srcs = vec![video_src(video(5)), audio_src(audio(5))];
    let (file, _) = run(
        srcs,
        Box::new(Mp4Mux::tracks(Mode::Progressive, 2)),
        Mp4Mux::INS,
        Mp4Mux::OUT,
        Some(64),
    );
    let (r, _) = read(&file, false);
    assert!(matches!(r.tracks()[0].entry.kind, [b'a', b'v', b'c', b'1']));
    assert!(matches!(r.tracks()[1].entry.kind, [b'm', b'p', b'4', b'a']));
}

/// A sample stamped the maximum once held every sample behind it for good, starving the source.
#[test]
fn a_sample_at_the_end_of_time_holds_none_behind_it() {
    for mode in [Mode::Progressive, Mode::Fragmented] {
        let mut frames = audio(2);
        frames[1].pts = Timestamp::MAX.0;
        // `u64::MAX` is `Timestamp::NONE`, an unstamped sample.
        frames.extend(audio(200).into_iter().map(|f| Frame { pts: u64::MAX, ..f }));
        let (file, _) = run(
            vec![audio_src(frames)],
            Box::new(Mp4Mux::tracks(mode, 1)),
            Mp4Mux::INS,
            Mp4Mux::OUT,
            None,
        );
        let (_, got) = read(&file, mode == Mode::Fragmented);
        assert_eq!(got[0].len(), 202, "{mode:?}: every sample written");
    }
}

#[test]
fn a_head_sent_again_on_a_ready_lane_is_not_a_sample() {
    let a = audio(12);
    let mut frames = a.clone();
    let again = Frame { pts: a[4].pts, dur: 0, key: true, head: true, bytes: vec![0x11, 0x90] };
    frames.insert(4, again);
    let srcs = vec![audio_src(frames)];
    let (file, _) =
        run(srcs, Box::new(Mp4Mux::tracks(Mode::Progressive, 1)), Mp4Mux::INS, Mp4Mux::OUT, None);
    let (_, got) = read(&file, false);
    assert_eq!(got[0].len(), a.len(), "the head again is dropped");
    for (g, f) in got[0].iter().zip(&a) {
        assert_eq!(g.0, f.bytes);
    }
}

static HOLD_OFFERS: [OfferDesc; 1] = [OfferDesc::wildcard()];
static HOLD_SINKS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &HOLD_OFFERS }];
static HOLD_SRCS: [PadDesc; 1] = [PadDesc { name: "src", offers: &HOLD_OFFERS }];
static HOLD_DESC: ElementDesc = ElementDesc {
    name: "hold",
    sinks: &HOLD_SINKS,
    srcs: &HOLD_SRCS,
    props: &[],
    sched: SchedHint::Active,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: None,
    io: false,
    couplings: &[],
};

/// A queue between source and mux that sends in batches of `depth`, so slots of the source's
/// pool go out where the mux cannot see them and without a pass of the mux.
struct Hold {
    depth: usize,
    held: std::collections::VecDeque<Buffer>,
}

impl Hold {
    const IN: SinkPad = SinkPad(0);
    const OUT: SrcPad = SrcPad(0);
}

impl Element for Hold {
    fn desc(&self) -> &'static ElementDesc {
        &HOLD_DESC
    }
    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(buf) = inputs.pop() {
            self.held.push_back(buf);
        }
        if self.held.len() >= self.depth {
            while let Some(buf) = self.held.pop_front() {
                ctx.out(Self::OUT).push(buf);
            }
        }
        Ok(Flow::Ok)
    }
    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        match event {
            Event::FormatChange(format) => ctx.forward_format(Self::OUT, format.clone()),
            Event::Eos => {
                while let Some(buf) = self.held.pop_front() {
                    ctx.out(Self::OUT).push(buf);
                }
            }
            Event::Gap { .. } => ctx.push_event(Self::OUT, event.clone()),
            _ => {}
        }
        Ok(())
    }
}

/// A sink whose writes end one a ms in order, with up to `depth` in flight on the slots they
/// came in, as filesink on slow storage.
struct SlowSink {
    bytes: Arc<Mutex<Vec<u8>>>,
    depth: usize,
    writes: std::collections::VecDeque<Buffer>,
    /// Mock clock ns the oldest write ends at.
    next_done: u64,
}

impl Element for SlowSink {
    fn desc(&self) -> &'static ElementDesc {
        &SINK_DESC
    }
    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        const MS: u64 = 1_000_000;
        let now = ctx.steady();
        while !self.writes.is_empty() && self.next_done <= now {
            self.writes.pop_front();
            self.next_done += MS;
        }
        if self.writes.is_empty() {
            self.next_done = now + MS;
        }
        let mut file = self.bytes.lock().unwrap();
        while let Some(buf) = inputs.pop() {
            file.extend_from_slice(buf.memory.data());
            self.writes.push_back(buf);
            if self.writes.len() > self.depth {
                self.writes.pop_front();
            }
        }
        if !self.writes.is_empty() {
            ctx.wake_within(Duration::from_nanos(self.next_done.saturating_sub(now).max(1)));
        }
        Ok(Flow::Ok)
    }
    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        match event {
            Event::Patch { offset, data } => {
                let mut file = self.bytes.lock().unwrap();
                let at = *offset as usize;
                file[at..at + data.len()].copy_from_slice(data.data());
            }
            Event::Eos => self.writes.clear(),
            _ => {}
        }
        Ok(())
    }
}

/// One source of a stepped run, its pool's slots and the depth of a [`Hold`] behind it, 0 for
/// none.
struct Feed {
    src: Src,
    slots: u32,
    hold: usize,
}

/// What a stepped run gave. `ended` is false when the pass budget ran out first.
struct Stepped {
    file: Vec<u8>,
    ended: bool,
    passes: usize,
    /// Mock clock ns from start to end, what any timed wait shows in.
    elapsed: u64,
    /// The most buffers out of each source's pool at once.
    peak: Vec<u64>,
}

/// Runs `feeds` into `mux` one pass at a time on a mock clock, for at most `budget` passes.
/// `downstream_first` passes the last ready group, so the mux looks after each buffer and before
/// its source runs on, else the first, so a source runs until it blocks. `writes` above 0 puts
/// a [`SlowSink`] of that depth behind the mux.
fn run_stepped(
    feeds: Vec<Feed>,
    mux: Mp4Mux,
    budget: usize,
    downstream_first: bool,
    writes: usize,
) -> Stepped {
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let count = Arc::new(AtomicUsize::new(0));
    let mut pipeline = Pipeline::new();
    let muxer = pipeline.add(mux);
    let sink = match writes {
        0 => pipeline.add(Collect { bytes: Arc::clone(&bytes), count }),
        depth => pipeline.add(SlowSink {
            bytes: Arc::clone(&bytes),
            depth,
            writes: Default::default(),
            next_done: 0,
        }),
    };
    let mut sources = Vec::new();
    for (lane, feed) in feeds.into_iter().enumerate() {
        let source = pipeline.add(feed.src);
        pipeline.set_element_pool(source, SLOT, feed.slots);
        let into = muxer.sink(Mp4Mux::INS[lane]);
        if feed.hold == 0 {
            pipeline.link(source.src(Src::OUT), into).expect("src -> mux");
        } else {
            let hold = pipeline.add(Hold { depth: feed.hold, held: Default::default() });
            pipeline.link(source.src(Src::OUT), hold.sink(Hold::IN)).expect("src -> hold");
            pipeline.link(hold.src(Hold::OUT), into).expect("hold -> mux");
        }
        sources.push(source);
    }
    pipeline.link(muxer.src(Mp4Mux::OUT), sink.sink(Collect::IN)).expect("mux -> sink");
    let clock = MockClock::new();
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let tap = pipeline.tap_handle();
    let mut run = pipeline.step(shared).expect("step");
    let (mut peak, mut passes) = (vec![0u64; sources.len()], 0usize);
    while passes < budget && !run.running().is_empty() {
        run.service();
        let mut ready = (0..run.groups()).filter(|group| run.ready(*group));
        let next = if downstream_first { ready.next_back() } else { ready.next() };
        if let Some(group) = next {
            run.pass(group).expect("pass");
            passes += 1;
            for (most, source) in peak.iter_mut().zip(&sources) {
                let out = tap.pool_of(*source).map_or(0, |stats| stats.outstanding);
                *most = (*most).max(out);
            }
            continue;
        }
        let Some(due) = run.next_deadline() else { break };
        clock.advance(Timestamp(due.0.saturating_sub(clock.now().0).max(1)));
    }
    let ended = run.running().is_empty();
    if ended {
        run.finish().expect("the run ends clean");
    }
    let file = bytes.lock().unwrap().clone();
    Stepped { file, ended, passes, elapsed: clock.now().0, peak }
}

#[derive(Clone, Copy, Debug)]
enum Lanes {
    Audio,
    VideoAudio,
    /// Cues that stop after the first until the pictures end, as a live subtitle track.
    VideoSparse,
    /// Pictures alone, every keyframe and every third behind a 3 byte start code, which the mux
    /// copies, the rest behind 4 byte codes it rewrites in place, as x264 sends. No other lane
    /// moves the mux on while the pictures' pool is dry.
    AnnexB,
}

/// What sits between each source's pool and the mux, past the mux's own hold.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Between {
    Nothing,
    /// The source takes a quarter of its pool to make each frame.
    Keeps,
    /// A queue sends in batches of a quarter of the pool.
    Queue,
}

/// Each track's sample bytes in order.
type Samples = Vec<Vec<Vec<u8>>>;

/// The feeds of `lanes` on pools of `slots`, and the samples each track must give back.
fn lane_feeds(lanes: Lanes, slots: u32, between: Between) -> (Vec<Feed>, Samples) {
    let quarter = slots as usize / 4;
    let feed = |mut src: Src| {
        // Woken by the slots that come back, so no clock step passes the mux for nothing.
        src.poll = false;
        let hold = if between == Between::Queue { quarter } else { 0 };
        if between == Between::Keeps {
            src.keep = quarter;
        }
        Feed { src, slots, hold }
    };
    let pictures = video(125);
    let want_pictures: Vec<Vec<u8>> =
        pictures.iter().map(|frame| length_prefixed(&frame.bytes)).collect();
    let sound = audio(188);
    let want_sound: Vec<Vec<u8>> = sound.iter().map(|frame| frame.bytes.clone()).collect();
    match lanes {
        Lanes::Audio => (vec![feed(audio_src(sound))], vec![want_sound]),
        Lanes::VideoAudio => (
            vec![feed(video_src(pictures)), feed(audio_src(sound))],
            vec![want_pictures, want_sound],
        ),
        Lanes::AnnexB => {
            let coded = pictures.into_iter().enumerate().map(|(index, frame)| {
                let copied = frame.key || index % 3 == 0;
                let bytes = if copied { frame.bytes[1..].to_vec() } else { frame.bytes.clone() };
                Frame { bytes, ..frame }
            });
            (vec![feed(video_src(coded.collect()))], vec![want_pictures])
        }
        Lanes::VideoSparse => {
            let done = Arc::new(AtomicBool::new(false));
            let mut video = video_src(pictures);
            video.done = Some(Arc::clone(&done));
            let mut cues = text_src(vec![cue(1000, 500, "one"), cue(4800, 100, "two")]);
            cues.stall = Some((1, done));
            let text =
                |line: &str| [&(line.len() as u16).to_be_bytes()[..], line.as_bytes()].concat();
            (vec![feed(video), feed(cues)], vec![want_pictures, vec![text("one"), text("two")]])
        }
    }
}

fn assert_samples(at: &str, file: &[u8], mode: Mode, lanes: Lanes, want: &Samples) {
    let (_, got) = read(file, mode == Mode::Fragmented);
    assert_eq!(got.len(), want.len(), "{at}: tracks");
    for (track, (samples, expected)) in got.iter().zip(want).enumerate() {
        let samples: Vec<&Vec<u8>> = samples
            .iter()
            .map(|sample| &sample.0)
            .filter(|bytes| !matches!(lanes, Lanes::VideoSparse) || track == 0 || bytes.len() > 2)
            .collect();
        assert_eq!(samples.len(), expected.len(), "{at}: track {track} samples");
        for (index, (sample, bytes)) in samples.iter().zip(expected).enumerate() {
            assert_eq!(*sample, bytes, "{at}: track {track} sample {index}");
        }
    }
}

/// A progressive mux holds its upstream's slots while it waits for a chunk's span, or by the lead
/// for a sparse lane. A pool too small for that wait sent nothing more and the run hung: below 25
/// slots at the default 500 ms chunk, and below 65 at 2 s, past the default pool. A pool held
/// from that runs short makes the mux write what it holds at once, so every pool size ends with
/// no timed wait, also with slots kept out of the mux's sight, and a pool the hold never makes
/// short gives the same bytes as a large one. Annex B pictures the mux copies, held beside
/// pictures kept in place, hide none of their slots.
#[test]
fn a_pool_smaller_than_the_wait_never_stalls_mp4mux() {
    const SLOTS: [u32; 12] = [1, 2, 4, 8, 16, 24, 32, 47, 48, 64, 128, 256];
    // The link and the source's pass, past what the mux holds.
    const IN_FLIGHT: u64 = 8;
    let mut runs = Vec::new();
    for chunk_ms in [500u64, 1000, 2000] {
        for lanes in [Lanes::Audio, Lanes::VideoAudio, Lanes::VideoSparse, Lanes::AnnexB] {
            runs.push((Mode::Progressive, chunk_ms, lanes));
        }
    }
    runs.push((Mode::Fragmented, 500, Lanes::Audio));
    runs.push((Mode::Fragmented, 500, Lanes::VideoSparse));
    runs.push((Mode::Fragmented, 500, Lanes::AnnexB));
    for (mode, chunk_ms, lanes) in runs {
        let mux = |tracks: usize| Mp4Mux::tracks(mode, tracks).chunk_ns(chunk_ms * 1_000_000);
        let feeds_of = |lanes, slots, between| lane_feeds(lanes, slots, between).0;
        let want = lane_feeds(lanes, 1024, Between::Nothing).1;
        let packets: usize = want.iter().map(Vec::len).sum();
        let budget = 128 * packets;
        // The stalled cues poll each ms, the sources wake on a slot's return.
        let paced = packets as u64 * 1_000_000;
        for downstream_first in [false, true] {
            let reference = run_stepped(
                feeds_of(lanes, 1024, Between::Nothing),
                mux(want.len()),
                budget,
                downstream_first,
                0,
            );
            let reference_peak = reference.peak.iter().copied().max().unwrap_or(0);
            let mut same = 0;
            for between in [Between::Nothing, Between::Keeps, Between::Queue] {
                for slots in SLOTS {
                    let (feeds, want) = lane_feeds(lanes, slots, between);
                    let tracks = feeds.len();
                    let run = run_stepped(feeds, mux(tracks), budget, downstream_first, 0);
                    let at = format!(
                        "{mode:?} {chunk_ms} ms, {lanes:?}, {between:?}, {slots} slots, downstream first {downstream_first}"
                    );
                    assert!(
                        run.ended,
                        "{at}: stalled after {} passes, {:?} out",
                        run.passes, run.peak
                    );
                    assert!(
                        run.elapsed <= paced,
                        "{at}: {} ns on the clock, past {paced}",
                        run.elapsed
                    );
                    let scale = chunk_ms / 500;
                    let most = u64::from(slots).min(HELD_BUFS as u64 * scale + IN_FLIGHT);
                    if between == Between::Nothing {
                        assert!(
                            run.peak.iter().all(|&out| out <= most),
                            "{at}: {:?} out, past {most}",
                            run.peak
                        );
                    }
                    assert_samples(&at, &run.file, mode, lanes, &want);
                    let roomy = reference_peak < u64::from(slots) - short_free(u64::from(slots));
                    if between == Between::Nothing && roomy {
                        assert!(run.file == reference.file, "{at}: bytes differ from a large pool");
                        same += 1;
                    }
                }
            }
            assert!(same > 0, "{mode:?} {chunk_ms} ms, {lanes:?}: no pool above the hold");
        }
    }
}

/// A fragmented init waits on a lane whose first packet comes only after the other lane has sent
/// more than its pool holds, as one demuxer feeding a video encoder and a late audio branch. What
/// the mux holds before its init is its own, so the source runs on and the late lane arrives.
/// A progressive file has its tracks at the end, so a short pool ends its wait for the late lane.
#[test]
fn a_late_first_packet_never_holds_the_other_lanes_pool_before_init() {
    for mode in [Mode::Progressive, Mode::Fragmented] {
        late_first_packet(mode);
    }
}

fn late_first_packet(mode: Mode) {
    const SLOTS: u32 = 64;
    const LATE_AT: usize = 100;
    let flag = Arc::new(AtomicBool::new(false));
    let v = video(200);
    let mut video = video_src(v.clone());
    video.signal = Some((LATE_AT, Arc::clone(&flag)));
    // 3000 dry passes of 1 ms each, far past any pause of a mux that takes its input.
    video.give_up = Some(3000);
    let a = audio(376);
    // The codec head is the first frame, so the stall holds the head back too.
    let asc = Frame { pts: 0, dur: 0, key: true, head: true, bytes: vec![0x11, 0x90] };
    let mut frames = vec![asc];
    frames.extend(a.iter().cloned());
    let mut audio = audio_src(frames);
    audio.head = Vec::new();
    audio.stall = Some((0, flag));
    let (file, _) = run(
        vec![video, audio],
        Box::new(Mp4Mux::tracks(mode, 2)),
        Mp4Mux::INS,
        Mp4Mux::OUT,
        Some(SLOTS),
    );
    assert_eq!(&file[4..8], b"ftyp");
    if mode == Mode::Fragmented {
        let moov = u32::from_be_bytes(file[0..4].try_into().unwrap()) as usize;
        assert_eq!(&file[moov + 4..moov + 8], b"moov", "the init leads");
    }
    let (r, got) = read(&file, mode == Mode::Fragmented);
    assert_eq!(r.tracks().len(), 2, "{mode:?}: both tracks");
    assert_eq!(got[0].len(), v.len(), "every picture");
    for (i, (g, f)) in got[0].iter().zip(&v).enumerate() {
        assert_eq!(g.0, length_prefixed(&f.bytes), "picture {i} bytes");
    }
    assert_eq!(got[1].len(), a.len(), "every audio frame");
    for (i, (g, f)) in got[1].iter().zip(&a).enumerate() {
        assert_eq!(g.0, f.bytes, "audio {i} bytes");
    }
}

/// Small pictures held for a chunk or a fragment left the pool looking roomy while the source
/// waited for a frame that fits its budget and not what they left of it, and the run hung. The
/// mux hears the wait and lets go once nothing came back for a while.
#[test]
fn a_large_frame_behind_small_ones_never_stalls_mp4mux() {
    // Under the bytes a chunk is cut at, so the wait alone moves the mux on.
    let sizes = std::iter::repeat_n(100_000, 8).chain([8 << 20]).chain([1000; 5]);
    let mut frames = video(14);
    for (frame, len) in frames.iter_mut().zip(sizes) {
        frame.bytes.resize(len, 0xA5);
    }
    let want = vec![frames.iter().map(|frame| length_prefixed(&frame.bytes)).collect::<Vec<_>>()];
    for mode in [Mode::Progressive, Mode::Fragmented] {
        for downstream_first in [false, true] {
            let mut src = video_src(frames.clone());
            src.poll = false;
            let feeds = vec![Feed { src, slots: 1024, hold: 0 }];
            let run = run_stepped(feeds, Mp4Mux::tracks(mode, 1), 10_000, downstream_first, 0);
            let at = format!("{mode:?}, downstream first {downstream_first}");
            assert!(run.ended, "{at}: stalled after {} passes", run.passes);
            assert!(run.elapsed <= 4 * WAIT_NS, "{at}: {} ns on the clock", run.elapsed);
            assert_samples(&at, &run.file, mode, Lanes::AnnexB, &want);
        }
    }
}

/// How a stamp reaches the mux, rounded from the frame's exact time.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Stamped {
    /// To the ns, an mp4 at the rate's own timescale or AVI with a 1001 scale.
    Ns,
    /// To the ms, Matroska's default `TimestampScale`.
    Ms,
    /// To a 90 kHz tick, MPEG-TS or an mp4 at 90 kHz, then to ns as a demuxer turns it.
    Tick90k,
}

impl Stamped {
    /// How far a stamp lies from its frame's exact time, at most.
    fn off(self) -> u64 {
        match self {
            Self::Ns => 1,
            Self::Ms => 500_000,
            Self::Tick90k => 5_556,
        }
    }
}

/// Frame `frame` at `num`/`den` a second, stamped as `by` gives it.
fn stamp_of(frame: u64, num: u64, den: u64, by: Stamped) -> u64 {
    let at = |unit: u64| (frame * den * unit + num / 2) / num;
    match by {
        Stamped::Ns => at(1_000_000_000),
        Stamped::Ms => at(1000) * 1_000_000,
        Stamped::Tick90k => at(90_000) * 1_000_000_000 / 90_000,
    }
}

/// `count` pictures at `num`/`den` a second stamped as `by` gives them, a keyframe every 25.
/// With `reorder`, two B-frames in decode order, I0 P3 B1 B2 P6 B4 B5, `count` one past a
/// multiple of 3 so the last group closes.
fn paced_video(num: u64, den: u64, count: usize, reorder: bool, by: Stamped) -> Vec<Frame> {
    assert!(!reorder || count % 3 == 1, "{count} pictures leave a group open");
    let shown = |index: usize| match index % 3 {
        _ if !reorder || index == 0 => index,
        1 => index + 2,
        _ => index - 1,
    };
    (0..count)
        .map(|index| {
            let key = index % 25 == 0;
            Frame {
                pts: stamp_of(shown(index) as u64, num, den, by),
                dur: 0,
                key,
                head: false,
                bytes: picture(index, key),
            }
        })
        .collect()
}

/// The top level box `kind` of `file`.
fn top_box<'a>(file: &'a [u8], kind: &[u8; 4]) -> &'a [u8] {
    let mut at = 0usize;
    while at + 8 <= file.len() {
        let size = u32::from_be_bytes(file[at..at + 4].try_into().unwrap()) as usize;
        let size = match size {
            1 => u64::from_be_bytes(file[at + 8..at + 16].try_into().unwrap()) as usize,
            0 => file.len() - at,
            size => size,
        };
        if &file[at + 4..at + 8] == kind {
            return &file[at..at + size];
        }
        at += size.max(8);
    }
    panic!("no {} box", String::from_utf8_lossy(kind))
}

/// The (count, value) entries of the one `stts` or `ctts` in `moov`, empty for none.
fn time_table(moov: &[u8], kind: &[u8; 4]) -> Vec<(u32, i32)> {
    let Some(at) = moov.windows(4).position(|window| window == kind) else {
        return Vec::new();
    };
    let word = |offset: usize| u32::from_be_bytes(moov[offset..offset + 4].try_into().unwrap());
    let entries = word(at + 8) as usize;
    (0..entries)
        .map(|entry| (word(at + 12 + entry * 8), word(at + 16 + entry * 8) as i32))
        .collect()
}

fn mux_one(sent: &[Frame], mode: Mode) -> Vec<u8> {
    let src = video_src(sent.to_vec());
    run(vec![src], Box::new(Mp4Mux::tracks(mode, 1)), Mp4Mux::INS, Mp4Mux::OUT, None).0
}

/// Each sample's (pts, dts) in ticks and the track, read back from `file`.
fn read_times(file: &[u8], mode: Mode) -> (Mp4Reader, Vec<(i64, i64)>) {
    let head = match mode {
        Mode::Fragmented => {
            let moof = file.windows(4).position(|w| w == b"moof").expect("a fragment") - 4;
            &file[..moof]
        }
        Mode::Progressive => file,
    };
    let mut reader = Mp4Reader::new(head).expect("the moov resolves");
    reader.push_bytes(file);
    let mut read = Vec::new();
    while let Some(sample) = reader.next_sample() {
        read.push((sample.pts, sample.dts));
    }
    (reader, read)
}

/// A 23.976, 29.97 or 59.94 fps stream was timed in 90 kHz ticks, a frame 3753 or 3754 of them at
/// 23.976, so `stts` broke its run every few samples and `ctts` its runs with them, thousands of
/// entries for a few minutes. The track now takes the rate's own timescale with every frame on
/// its grid, also from stamps a Matroska ms or a 90 kHz tick rounded, so each frame lasts the
/// same whole ticks and every stamp reads back within its rounding.
#[test]
fn ntsc_rates_time_every_frame_alike() {
    // 3001 frames so the B-frame groups close, two minutes at 23.976.
    const FRAMES: usize = 3001;
    // Within 1 KiB of the same pictures at 25 fps, timed whole at 90 kHz, which differ in chunks
    // alone. One stts run a sample would be some 16 KiB past.
    let bounds: Vec<usize> = [false, true]
        .iter()
        .map(|&reorder| {
            let even =
                mux_one(&paced_video(25, 1, FRAMES, reorder, Stamped::Ns), Mode::Progressive);
            top_box(&even, b"moov").len() + 1024
        })
        .collect();
    let mut rows = Vec::new();
    for rate in [(24_000u64, 1001u64), (30_000, 1001), (60_000, 1001)] {
        for by in [Stamped::Ns, Stamped::Ms, Stamped::Tick90k] {
            rows.push((rate, by, Mode::Progressive));
        }
        // What a fragmented init holds spans under 2.5 s, so only exact stamps fit there.
        rows.push((rate, Stamped::Ns, Mode::Fragmented));
    }
    for ((num, den), by, mode) in rows {
        for reorder in [false, true] {
            let at = format!("{num}/{den}, {by:?}, reorder {reorder}, {mode:?}");
            let sent = paced_video(num, den, FRAMES, reorder, by);
            let file = mux_one(&sent, mode);
            let frame = den as i64;
            if mode == Mode::Progressive {
                let moov = top_box(&file, b"moov");
                let stts = time_table(moov, b"stts");
                assert_eq!(stts.len(), 1, "{at}: stts runs");
                assert_eq!(stts[0], (FRAMES as u32, frame as i32), "{at}: the one stts run");
                let ctts = time_table(moov, b"ctts");
                assert_eq!(ctts.is_empty(), !reorder, "{at}: a ctts only for B-frames");
                // A P-frame shows 3 frames late, two B-frames on time, 2 runs a group of 3.
                let groups = (FRAMES as u32 - 1) / 3;
                if reorder {
                    assert_eq!(ctts.len() as u32, 1 + 2 * groups, "{at}: ctts runs");
                    let whole = ctts.iter().all(|&(_, offset)| offset % frame as i32 == 0);
                    assert!(whole, "{at}: ctts offsets in whole frames");
                }
                let bound = bounds[usize::from(reorder)];
                assert!(moov.len() <= bound, "{at}: moov of {} bytes, past {bound}", moov.len());
            }
            let (reader, read) = read_times(&file, mode);
            assert_eq!(reader.tracks()[0].timescale, num as u32, "{at}: the rate's timescale");
            assert_eq!(read.len(), FRAMES, "{at}: every picture");
            for (index, pair) in read.windows(2).enumerate() {
                assert_eq!(pair[1].1 - pair[0].1, frame, "{at}: duration of sample {index}");
            }
            for (index, ((pts, _), sent)) in read.iter().zip(&sent).enumerate() {
                assert_eq!(pts % frame, 0, "{at}: sample {index} on the grid");
                let back = reader.tracks()[0].stamp_ns(*pts);
                let off = back.abs_diff(sent.pts);
                assert!(off <= by.off() + 1, "{at}: sample {index} {off} ns from its stamp");
            }
        }
    }
}

/// Frames dropped from a 23.976 stream in Matroska ms leave gaps of whole frames on its grid.
#[test]
fn dropped_ntsc_frames_leave_whole_frame_gaps() {
    let mut sent = paced_video(24_000, 1001, 600, false, Stamped::Ms);
    sent.drain(100..104);
    let file = mux_one(&sent, Mode::Progressive);
    let (reader, read) = read_times(&file, Mode::Progressive);
    assert_eq!(reader.tracks()[0].timescale, 24_000);
    let steps: Vec<i64> = read.windows(2).map(|pair| pair[1].1 - pair[0].1).collect();
    assert!(steps.iter().all(|step| step % 1001 == 0), "whole frames");
    let gaps: Vec<i64> = steps.iter().filter(|&&step| step != 1001).copied().collect();
    assert_eq!(gaps, [5 * 1001], "the 4 frames dropped and the one after them");
    assert_eq!(time_table(top_box(&file, b"moov"), b"stts").len(), 3);
}

/// 25 fps, 24, 30 and 60 fps in Matroska ms, and a variable rate keep 90 kHz, which holds the
/// first and does not round the others further. Over 2.5 s an integer rate drifts 2.5 ms off
/// the NTSC grid nearest it, past the ms a fit allows.
#[test]
fn other_rates_keep_the_90_khz_timescale() {
    let mut rows = vec![("25 fps", paced_video(25, 1, 301, true, Stamped::Ns))];
    for (name, num) in [("24 fps in ms", 24), ("30 fps in ms", 30), ("60 fps in ms", 60)] {
        rows.push((name, paced_video(num, 1, 10 * num as usize, false, Stamped::Ms)));
    }
    // A phone's variable rate, frames 30 and 36 ms apart in turn.
    let mut variable = paced_video(30, 1, 300, false, Stamped::Ns);
    for (index, frame) in variable.iter_mut().enumerate() {
        frame.pts = (index as u64 / 2 * 66 + index as u64 % 2 * 30) * 1_000_000;
    }
    rows.push(("variable", variable));
    for (name, sent) in rows {
        let file = mux_one(&sent, Mode::Progressive);
        let (reader, got) = read(&file, false);
        assert_eq!(reader.tracks()[0].timescale, 90_000, "{name}");
        for (index, (got, sent)) in got[0].iter().zip(&sent).enumerate() {
            assert!(got.1.abs_diff(sent.pts) <= 12_000, "{name}: sample {index} at {} ns", got.1);
        }
        if name == "25 fps" {
            assert_eq!(time_table(top_box(&file, b"moov"), b"stts").len(), 1, "{name}");
        }
    }
}

fn which(tool: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|dir| dir.join(tool)).find(|candidate| candidate.is_file())
}

/// ffprobe reads a muxed 23.976 file's frame rate as the exact fraction, from stamps to the ns
/// and from stamps in Matroska ms.
#[test]
fn ffprobe_reads_a_23_976_file_at_24000_over_1001() {
    let Some(ffprobe) = which("ffprobe") else {
        eprintln!("ffprobe not found, skipping the optional oracle");
        return;
    };
    for by in [Stamped::Ns, Stamped::Ms] {
        let file = mux_one(&paced_video(24_000, 1001, 601, true, by), Mode::Progressive);
        let name = format!("pf-mp4-ntsc-{by:?}-{}.mp4", std::process::id());
        let path = std::env::temp_dir().join(name);
        std::fs::write(&path, &file).expect("write the probed file");
        let output = std::process::Command::new(&ffprobe)
            .args(["-v", "error", "-select_streams", "v:0", "-show_entries"])
            .args(["stream=time_base,r_frame_rate,avg_frame_rate", "-of", "compact=p=0"])
            .arg(&path)
            .output()
            .expect("run ffprobe");
        let _ = std::fs::remove_file(&path);
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{by:?} ffprobe: {error}");
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains("r_frame_rate=24000/1001"), "{by:?}: {text}");
        assert!(text.contains("avg_frame_rate=24000/1001"), "{by:?}: {text}");
        assert!(text.contains("time_base=1/24000"), "{by:?}: {text}");
    }
}

/// A sink's writes in flight hold slots of the source's pool that come back on their own, as
/// filesink on slow storage with its 64 credits. Payloads past `COALESCE_MAX` go out on their
/// own slots, so the writes make the pool short with the mux holding little, which once wrote
/// one chunk a pass. The bytes stay those of a large pool.
#[test]
fn writes_in_flight_behind_mp4mux_leave_its_chunks_as_they_are() {
    const PAYLOAD: usize = 5000;
    let big = |lanes: Lanes, slots: u32| {
        let mut feeds = lane_feeds(lanes, slots, Between::Nothing).0;
        let mut want = Vec::new();
        for feed in feeds.iter_mut() {
            let video = feed.src.family == "h264/annexb";
            let mut samples = Vec::new();
            for frame in feed.src.frames.iter_mut() {
                frame.bytes.resize(PAYLOAD, 0xA5);
                samples.push(if video {
                    length_prefixed(&frame.bytes)
                } else {
                    frame.bytes.clone()
                });
            }
            want.push(samples);
        }
        (feeds, want)
    };
    for lanes in [Lanes::Audio, Lanes::VideoAudio] {
        let want = big(lanes, 1024).1;
        let budget = 128 * want.iter().map(Vec::len).sum::<usize>();
        let mux = || Mp4Mux::tracks(Mode::Progressive, want.len());
        for downstream_first in [false, true] {
            let reference = run_stepped(big(lanes, 1024).0, mux(), budget, downstream_first, 0);
            // Two lanes on 64 slots each block their sources at other times than on 1024, so
            // their interleave differs with no early write at all.
            let pools: &[u32] = if matches!(lanes, Lanes::Audio) { &[64, 128] } else { &[128] };
            for &slots in pools {
                let run = run_stepped(
                    big(lanes, slots).0,
                    mux(),
                    budget,
                    downstream_first,
                    slots as usize,
                );
                let at = format!("{lanes:?}, {slots} slots, downstream first {downstream_first}");
                assert!(run.ended, "{at}: stalled after {} passes, {:?} out", run.passes, run.peak);
                assert!(
                    run.peak.iter().any(|&out| out == u64::from(slots)),
                    "{at}: never short, {:?}",
                    run.peak
                );
                assert_samples(&at, &run.file, Mode::Progressive, lanes, &want);
                assert!(run.file == reference.file, "{at}: bytes differ from a large pool");
            }
        }
    }
}
