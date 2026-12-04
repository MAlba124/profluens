// Tests own their fixtures and staging Vecs.
#![allow(clippy::disallowed_methods)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pf_mkv::config::{NalCodec, ParamSets};
use pf_mkv::{MatroskaReader, MkvMux, MkvMuxN};
use pf_mp4::Mp4Reader;
use pf_mp4::mux::{HELD_BUFS, Mode, Mp4Mux, short_free};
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

#[derive(Clone)]
struct Frame {
    pts: u64,
    dur: u64,
    key: bool,
    /// Flagged `HEADER`, a codec head sent again mid-stream.
    head: bool,
    bytes: Vec<u8>,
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
        let Some(mut buf) = ctx.try_alloc() else {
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
            seen.store(sink.load(Ordering::Acquire), Ordering::Release);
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
    inputs: InputPolicy::Single,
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
    pf_mkv::nal_head_from_config(&rec, false).unwrap().0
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
    let (srcs, count, seen) = sparse_sources(false);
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
    inputs: InputPolicy::Single,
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
        pipeline.set_element_pool(source, 8192, feed.slots);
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
#[test]
fn a_late_first_packet_never_holds_the_other_lanes_pool_before_init() {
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
        Box::new(Mp4Mux::tracks(Mode::Fragmented, 2)),
        Mp4Mux::INS,
        Mp4Mux::OUT,
        Some(SLOTS),
    );
    assert_eq!(&file[4..8], b"ftyp");
    let moov = u32::from_be_bytes(file[0..4].try_into().unwrap()) as usize;
    assert_eq!(&file[moov + 4..moov + 8], b"moov", "the init leads");
    let (r, got) = read(&file, true);
    assert_eq!(r.tracks().len(), 2, "both tracks in the init");
    assert_eq!(got[0].len(), v.len(), "every picture");
    for (i, (g, f)) in got[0].iter().zip(&v).enumerate() {
        assert_eq!(g.0, length_prefixed(&f.bytes), "picture {i} bytes");
    }
    assert_eq!(got[1].len(), a.len(), "every audio frame");
    for (i, (g, f)) in got[1].iter().zip(&a).enumerate() {
        assert_eq!(g.0, f.bytes, "audio {i} bytes");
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
