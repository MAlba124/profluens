#![cfg(all(feature = "mkv_demux", feature = "mkv_mux"))]
// Test code and a test rig, not an element.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};

use profluens_codec_parsers::rap::{NalSyntax, length_size, random_access};
use profluens_containers::mkv::ebml::{self, id};
use profluens_containers::mkv::index::PRE_ROLL_BYTES;
use profluens_containers::mkv::{
    Cues, MatroskaReader, MatroskaWriter, MkvDemux, Parsed, TrackConfig, parse_seek_head,
};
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
use profluens_core::pipeline::Index;
use profluens_core::pipeline::{Pipeline, SeekMode};
use profluens_core::sched::Outcome;
use profluens_core::time::Timestamp;
use profluens_sim::prng::Prng;

const S: u64 = 1_000_000_000;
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

/// The source's place in what was seen, its asks and flushes.
const SOURCE: usize = usize::MAX;

/// Serves each ask after up to `delay` passes, drawn by `prng`, in the order asked.
struct MemSrc {
    file: Arc<[u8]>,
    out: Arc<Mutex<Vec<(usize, Seen)>>>,
    delay: u8,
    prng: Prng,
    held: Vec<(profluens_core::pull::Ask, u8)>,
}

impl Element for MemSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        ctx.offer_ranges(OUT);
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(ask) = ctx.next_ask(OUT) {
            self.out.lock().unwrap().push((SOURCE, Seen::Ask { offset: ask.offset, len: ask.len }));
            let wait = self.prng.below(u64::from(self.delay) + 1) as u8;
            self.held.push((ask, wait));
        }
        let mut i = 0;
        while i < self.held.len() {
            if self.held[i].1 > 0 {
                self.held[i].1 -= 1;
                i += 1;
                continue;
            }
            let (profluens_core::pull::Ask { offset, len, tag, mut buf }, _) = self.held.remove(i);
            let from = offset.min(self.file.len() as u64) as usize;
            let n = (len as usize).min(self.file.len() - from).min(buf.memory.capacity());
            buf.memory.as_mut_full()[..n].copy_from_slice(&self.file[from..from + n]);
            buf.memory.set_len(n);
            ctx.serve(OUT, tag, buf);
        }
        if !self.held.is_empty() {
            ctx.wake_within(std::time::Duration::ZERO);
            return Ok(Flow::Ok);
        }
        Ok(if ctx.asks_over(OUT) { Flow::Eos } else { Flow::Ok })
    }

    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if matches!(event, Event::FlushStart) {
            self.held.clear();
            self.out.lock().unwrap().push((SOURCE, Seen::Flush));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Seen {
    Frame { pts: Option<u64>, key: bool, len: usize },
    Flush,
    Eos,
    Ask { offset: u64, len: u32 },
}

struct RecSink {
    pad: usize,
    out: Arc<Mutex<Vec<(usize, Seen)>>>,
}

impl Element for RecSink {
    fn desc(&self) -> &'static ElementDesc {
        &SINK
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(buf) = inputs.pop() {
            if buf.flags.contains(BufferFlags::HEADER) {
                continue;
            }
            let key = buf.flags.contains(BufferFlags::KEYFRAME);
            let seen = Seen::Frame { pts: buf.pts.nanos(), key, len: buf.memory.len() };
            self.out.lock().unwrap().push((self.pad, seen));
        }
        Ok(Flow::Ok)
    }

    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        let seen = match event {
            Event::FlushStart => Seen::Flush,
            Event::Eos => Seen::Eos,
            _ => return Ok(()),
        };
        self.out.lock().unwrap().push((self.pad, seen));
        Ok(())
    }
}

/// Whether to seek, by what the sinks saw so far.
type When = dyn Fn(&[(usize, Seen)]) -> bool;

/// What a run saw, in the order the sinks saw it.
struct Ran {
    seen: Vec<(usize, Seen)>,
    index: Option<Arc<Index>>,
    /// Every group ran to its end.
    ended: bool,
    /// The times the demuxer published its index.
    published: usize,
}

impl Ran {
    /// The stamps a pad put out after the last flush.
    fn after_flush(&self, pad: usize) -> Vec<(u64, bool)> {
        let from = self.seen.iter().rposition(|(p, s)| *p == pad && *s == Seen::Flush);
        self.seen[from.map_or(0, |i| i + 1)..]
            .iter()
            .filter(|(p, _)| *p == pad)
            .filter_map(|(_, s)| match s {
                Seen::Frame { pts: Some(pts), key, .. } => Some((*pts, *key)),
                _ => None,
            })
            .collect()
    }
}

fn head_of(file: &[u8]) -> Vec<u8> {
    let cl = file.windows(4).position(|w| w == id::CLUSTER).unwrap_or(file.len());
    file[..cl].to_vec()
}

/// The head parsed with its Cues as an open hands them over, none when the file has none.
fn parsed(file: &[u8]) -> Parsed {
    let head = head_of(file);
    let mut p = Parsed::of(&head).expect("a head");
    let info = parse_seek_head(&head).expect("a Segment");
    if let Some(at) = info.cues_pos.map(|c| c + info.segment_data_start) {
        let cues = Cues::parse(&file[at as usize..], info.segment_data_start, info.timestamp_scale);
        p.cues = Arc::new(cues);
        p.cued_at = Some(at);
    }
    p
}

/// Plays `file` pulled with only the pads `link` names linked, and once `when` holds of what
/// was seen, seeks to `seek`.
fn play(
    file: &[u8],
    link: &dyn Fn(usize) -> bool,
    seek: Option<(Timestamp, SeekMode)>,
    when: &When,
) -> Ran {
    let seeks: Vec<(Timestamp, SeekMode, &When)> =
        seek.into_iter().map(|(to, mode)| (to, mode, when)).collect();
    play_seeks(file, link, &seeks)
}

/// The demuxer's pool as `(slot, slots, bytes)`, the passes the source holds an ask at most,
/// drawn by `seed`, and the passes the run may take.
#[derive(Clone, Copy, Debug)]
struct Setup {
    pool: (usize, u32, u64),
    delay: u8,
    seed: u64,
    passes: u64,
}

const ROOMY: Setup =
    Setup { pool: (128 << 10, 1024, 64 << 20), delay: 0, seed: 0, passes: 20_000_000 };

/// [`play`] with a seek for each condition in turn.
fn play_seeks(
    file: &[u8],
    link: &dyn Fn(usize) -> bool,
    seeks: &[(Timestamp, SeekMode, &When)],
) -> Ran {
    play_set(file, link, seeks, ROOMY)
}

fn play_set(
    file: &[u8],
    link: &dyn Fn(usize) -> bool,
    seeks: &[(Timestamp, SeekMode, &When)],
    set: Setup,
) -> Ran {
    let clock = MockClock::new();
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let mut p = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
    let out = Arc::new(Mutex::new(Vec::new()));
    let (delay, prng, held) = (set.delay, Prng::new(set.seed), Vec::new());
    let src = p.add(MemSrc { file: Arc::from(file), out: Arc::clone(&out), delay, prng, held });
    let demux = p.add(MkvDemux::with_parsed(Arc::new(parsed(file))).without_extras());
    p.set_element_pool(src, 1 << 20, 8);
    let (slot, slots, bytes) = set.pool;
    p.set_element_pool_bytes(demux, slot, slots, bytes);
    p.link(src.src(OUT), demux.sink(MkvDemux::IN)).unwrap();
    let added = p.preroll().unwrap();
    for (n, a) in added.srcs.iter().enumerate().filter(|(n, _)| link(*n)) {
        let sink = p.add(RecSink { pad: n, out: Arc::clone(&out) });
        p.link(demux.src(a.pad), sink.sink(SinkPad(0))).unwrap();
    }
    let mut run = p.step(Arc::clone(&shared)).unwrap();
    let control = p.control();
    let mut next = 0;
    let mut published = 0;
    // drained each pass, a full bus folds index publishes into one
    let mut drain_bus = |p: &Pipeline| {
        while let Some(m) = p.bus().try_recv() {
            match m {
                BusMessage::Error { error, .. } => panic!("an error on the bus, {error}"),
                BusMessage::IndexPublished { .. } => published += 1,
                _ => {}
            }
        }
    };
    for passes in 0u64.. {
        assert!(passes < set.passes, "the run did not end");
        drain_bus(&p);
        if let Some((to, mode, when)) = seeks.get(next)
            && when(&out.lock().unwrap())
        {
            control.seek(*to, *mode).unwrap();
            next += 1;
        }
        let ready: Vec<usize> = (0..run.groups()).filter(|g| run.ready(*g)).collect();
        if ready.is_empty() {
            match run.next_deadline() {
                Some(at) if at > clock.now() => clock.advance(Timestamp(at.0 - clock.now().0)),
                Some(_) => {}
                None => break,
            }
            continue;
        }
        run.pass(ready[passes as usize % ready.len()]).expect("a pass");
    }
    let ended = (0..run.groups()).all(|g| run.outcome(g) == Some(Outcome::Exit));
    let _ = run.finish();
    let index = p.index(demux);
    drain_bus(&p);
    drop(p);
    let seen = Arc::try_unwrap(out).unwrap().into_inner().unwrap();
    Ran { seen, index, ended, published }
}

/// A film by its name, none when ffmpeg could not make it.
type Made = (String, Option<Arc<[u8]>>);

/// The file ffmpeg makes of `args`, made once a process. The tests of this file run side by
/// side and share their films, and one that read a film while another's ffmpeg wrote it again
/// got a file cut short.
fn ffmpeg(name: &str, args: &[&str]) -> Option<Vec<u8>> {
    static MADE: Mutex<Vec<Made>> = Mutex::new(Vec::new());
    let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, file)) = made.iter().find(|(n, _)| n == name) {
        return file.as_deref().map(<[u8]>::to_vec);
    }
    let file = ffmpeg_file(name, args);
    made.push((name.to_string(), file.clone().map(Arc::from)));
    file
}

/// Written beside its name and moved onto it whole, for another process running these tests.
fn ffmpeg_file(name: &str, args: &[&str]) -> Option<Vec<u8>> {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("mkv_restart");
    std::fs::create_dir_all(&dir).ok()?;
    let (part, path) = (dir.join(format!("{}.{name}", std::process::id())), dir.join(name));
    let ok = Command::new("ffmpeg")
        .env_remove("LD_LIBRARY_PATH")
        .current_dir(&dir)
        .args(["-v", "error", "-y"])
        .args(args)
        .arg(&part)
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        eprintln!("skipped: ffmpeg could not make {name}");
        let _ = std::fs::remove_file(&part);
        return None;
    }
    std::fs::rename(&part, &path).ok()?;
    std::fs::read(&path).ok()
}

/// Every frame of `track` in file order as `(pts, keyframe flag, bytes)`.
fn frames_of(file: &[u8], track: u64) -> Vec<(u64, bool, Vec<u8>)> {
    let mut r = MatroskaReader::new();
    let mut out = Vec::new();
    for piece in file.chunks(64 << 10) {
        r.push(piece).expect("a clean file");
        while let Some(f) = r.next_frame() {
            if f.track_number == track {
                out.push((f.pts_ns, f.keyframe, f.data.clone()));
            }
        }
    }
    out
}

/// The x265 film remuxed with the container's keyframe flags set by `flag` of each picture's
/// index and whether its NAL types make it a random access point, cued at every flagged one.
fn reflagged(
    film: &[u8],
    cues: bool,
    flag: &dyn Fn(usize, bool) -> bool,
) -> (Vec<u8>, Vec<(u64, bool)>) {
    let p = parsed(film);
    let t = &p.tracks[0];
    let len = length_size(NalSyntax::Hevc, &t.codec_private);
    let config = TrackConfig::video(1, "V_MPEGH/ISO/HEVC", t.codec_private.clone(), 96, 64);
    let mut w = MatroskaWriter::new(vec![config]);
    if cues {
        w.enable_cues();
    }
    let mut out = Vec::new();
    w.write_header(&mut out).unwrap();
    let mut pictures = Vec::new();
    for (i, (pts, _, data)) in frames_of(film, t.track_number).into_iter().enumerate() {
        let rap = random_access(NalSyntax::Hevc, len, &data).expect("readable");
        w.write_frame(&mut out, 1, pts, &data, flag(i, rap)).unwrap();
        pictures.push((pts, rap));
    }
    w.finalize(&mut out);
    (sized(out), pictures)
}

fn sized(file: Vec<u8>) -> Vec<u8> {
    let at = file.windows(4).position(|w| w == id::SEGMENT).expect("a Segment") + 4;
    assert_eq!(file[at], 0xFF, "the writer leaves the size unknown");
    let size = (file.len() - at - 1) as u64;
    let mut out = file[..at].to_vec();
    out.push(0x01);
    out.extend_from_slice(&size.to_be_bytes()[1..]);
    out.extend_from_slice(&file[at + 1..]);
    out
}

fn open_gop_film() -> Option<Vec<u8>> {
    ffmpeg(
        "open_gop.mkv",
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=96x64:rate=24:d=6",
            "-c:v",
            "libx265",
            "-preset",
            "ultrafast",
            "-x265-params",
            "open-gop=1:keyint=24:min-keyint=24:scenecut=0:log-level=error",
        ],
    )
}

/// The picture half way between the random access points at 2 s and 3 s carries a false
/// keyframe flag and a cue, the one at 4 s none.
fn false_keyed(cues: bool) -> Option<(Vec<u8>, u64, u64)> {
    let film = open_gop_film()?;
    let probe = reflagged(&film, cues, &|_, rap| rap).1;
    let mut order: Vec<usize> = (0..probe.len()).collect();
    order.sort_by_key(|&i| probe[i].0);
    let trail = order.iter().copied().find(|&i| probe[i].0 >= 2_500 * MS).expect("a picture");
    assert!(!probe[trail].1, "a trailing picture");
    let unflagged = probe.iter().position(|&(pts, rap)| rap && pts == 4 * S);
    let (file, _) = reflagged(&film, cues, &|i, rap| (rap && Some(i) != unflagged) || i == trail);
    Some((file, probe[trail].0, 2 * S))
}

#[test]
fn a_trailing_picture_flagged_key_goes_out_as_a_delta_and_an_unflagged_cra_as_a_key() {
    let Some((file, trail, _)) = false_keyed(true) else { return };
    let ran = play(&file, &|_| true, None, &|_| false);
    let out = ran.after_flush(0);
    let key = |t: u64| out.iter().find(|f| f.0 == t).map(|f| f.1);
    assert_eq!(key(trail), Some(false), "the false keyframe at {trail}");
    assert_eq!(key(4 * S), Some(true), "the unflagged CRA");
    assert_eq!(key(0), Some(true));
    assert_eq!(out.iter().filter(|f| f.1).count(), 6, "a key a second");
}

#[test]
fn an_exact_seek_past_a_false_key_decodes_from_the_random_access_point_before_it() {
    let Some((file, trail, cra)) = false_keyed(true) else { return };
    let cued = parsed(&file).cues.iter().any(|c| c.time_ns == trail);
    assert!(cued, "the false keyframe is cued");
    let target = Timestamp(trail + 100 * MS);
    let ran = play(&file, &|_| true, Some((target, SeekMode::Accurate)), &|_| true);
    let out = ran.after_flush(0);
    assert_eq!(out.first(), Some(&(cra, true)), "the CRA before the false keyframe first");
    assert!(out.iter().any(|f| f.0 == trail && !f.1), "the false keyframe as a delta");
    assert!(ran.index.as_ref().is_some_and(|i| i.entries.iter().all(|e| e.time_ns != trail)));
}

#[test]
fn a_grown_index_takes_random_access_points_by_their_nal_types() {
    let Some((file, trail, _)) = false_keyed(false) else { return };
    assert!(parsed(&file).cues.is_empty());
    let ran = play(&file, &|_| true, None, &|_| false);
    let index = ran.index.expect("a grown index");
    let times: Vec<u64> = index.entries.iter().map(|e| e.time_ns).collect();
    assert!(!times.contains(&trail), "no false keyframe in {times:?}");
    assert!(times.contains(&(3 * S)) && times.contains(&(5 * S)), "the CRAs in {times:?}");
}

/// Pictures 40 ms apart, a flagged and cued key each `per` of them, `rap` of the key's count
/// saying whether it is an IDR or a non-IDR I slice with no recovery point SEI.
fn avc_keyed(keys: u64, per: u64, rap: &dyn Fn(u64) -> bool) -> Vec<u8> {
    avc_beside(keys, per, rap, &[])
}

/// [`avc_keyed`] with a PGS display set of a block for each of `parts` behind picture 22 of every
/// second before 16 s.
fn avc_beside(keys: u64, per: u64, rap: &dyn Fn(u64) -> bool, parts: &[Vec<u8>]) -> Vec<u8> {
    const AVCC: [u8; 21] = [
        1, 0x42, 0xC0, 0x1E, 0xFF, 0xE1, 0, 5, 0x67, 0x42, 0xC0, 0x1E, 0xD9, 1, 0, 5, 0x68, 0xCB,
        0x83, 0xCB, 0x20,
    ];
    let mut tracks = vec![TrackConfig::video(1, "V_MPEG4/ISO/AVC", AVCC.to_vec(), 96, 64)];
    if !parts.is_empty() {
        tracks.push(TrackConfig::audio(2, "S_HDMV/PGS", Vec::new(), 0.0, 0, 0));
    }
    let mut w = MatroskaWriter::new(tracks);
    w.enable_cues();
    let mut out = Vec::new();
    w.write_header(&mut out).unwrap();
    // 2 KB pictures, a lead read holds a dozen cues and not the file
    let unit = |header: u8| {
        let mut unit = vec![0, 0, 0x07, 0xD0, header];
        unit.resize(2004, 0x5A);
        unit
    };
    for n in 0..keys * per {
        let key = n % per == 0;
        let header = if key && rap(n / per) { 0x65 } else { 0x41 };
        w.write_frame(&mut out, 1, n * 40 * MS, &unit(header), key).unwrap();
        for part in parts.iter().filter(|_| n % 25 == 22 && n < 400) {
            w.write_frame(&mut out, 2, n * 40 * MS, part, true).unwrap();
        }
    }
    w.finalize(&mut out);
    sized(out)
}

/// Each false key between IDRs judged once, the index told of them a logarithmic number of
/// times. Each used to rebuild the Cues and the entries and publish them.
#[test]
fn false_keys_between_idrs_publish_the_index_a_bounded_number_of_times() {
    let (keys, per) = (400, 5);
    let file = avc_keyed(keys, per, &|k| k % 2 == 0);
    let ran = play(&file, &|_| true, None, &|_| false);
    let out = ran.after_flush(0);
    let time = |k: u64| k * per * 40 * MS;
    let key = |t: u64| out.iter().find(|f| f.0 == t).map(|f| f.1);
    assert_eq!(key(time(1)), Some(false), "a false key as a delta");
    assert_eq!(key(time(2)), Some(true));
    assert!(ran.published <= 16, "published {} times for {} false keys", ran.published, keys / 2);
    let index = ran.index.expect("an index");
    let times: Vec<u64> = index.entries.iter().map(|e| e.time_ns).collect();
    assert_eq!(times, (0..keys).step_by(2).map(time).collect::<Vec<_>>(), "only the IDRs");
}

/// Every picture of a GNOME screencast is a BlockGroup without a ReferenceBlock, so a keyframe to
/// the container. The frame tag says which are.
#[test]
fn vp8_pictures_all_flagged_key_are_judged_by_their_frame_tags() {
    let mut w = MatroskaWriter::new(vec![TrackConfig::vp8(1, 320, 240)]);
    let mut out = Vec::new();
    w.write_header(&mut out).unwrap();
    for n in 0..100u64 {
        let mut picture = vec![if n % 25 == 0 { 0x10 } else { 0x11 }];
        picture.resize(2000, 0x5A);
        w.write_frame(&mut out, 1, n * 40 * MS, &picture, true).unwrap();
    }
    w.finalize(&mut out);
    let file = sized(out);
    let keys: Vec<u64> = (0..4).map(|n| n * S).collect();
    let ran = play(&file, &|_| true, None, &|_| false);
    let out = ran.after_flush(0);
    assert_eq!(out.len(), 100);
    assert_eq!(out.iter().filter(|f| f.1).map(|f| f.0).collect::<Vec<_>>(), keys);
    let index = ran.index.expect("a grown index");
    assert_eq!(index.entries.iter().map(|e| e.time_ns).collect::<Vec<_>>(), keys);
}

/// Where the source was asked to read after the last flush.
fn asks_after_flush(ran: &Ran) -> Vec<u64> {
    let from = ran.seen.iter().rposition(|(p, s)| *p == SOURCE && *s == Seen::Flush);
    ran.seen[from.map_or(0, |i| i + 1)..]
        .iter()
        .filter_map(|(_, s)| match s {
            Seen::Ask { offset, .. } => Some(*offset),
            _ => None,
        })
        .collect()
}

/// [`play`] with an accurate seek to `target` once a picture went out, in few enough passes
/// that a walk back to the file start per cue fails fast.
fn play_capped(file: &[u8], target: u64) -> Ran {
    let playing: &When = &|s| s.iter().any(|(p, s)| *p == 0 && matches!(s, Seen::Frame { .. }));
    let seek = [(Timestamp(target), SeekMode::Accurate, playing)];
    play_set(file, &|_| true, &seek, Setup { passes: 100_000, ..ROOMY })
}

/// Every key a non-IDR I slice without a recovery point, as a broadcast capture remuxed. The
/// seek walks back a bounded number of cues, then opens the video on the container's flag, as
/// ffmpeg does. It used to walk back a cue at a time to the file start and never open.
#[test]
fn a_seek_where_every_cued_key_is_false_opens_the_video_within_the_steps_back() {
    let (keys, per) = (100, 5);
    let file = avc_keyed(keys, per, &|_| false);
    let cues = parsed(&file).cues;
    let v = cues.track(1).expect("cued");
    assert_eq!(v.len() as u64, keys);
    let target = v.times()[80] + 100 * MS;
    let ran = play_capped(&file, target);
    let out = ran.after_flush(0);
    let back = 80 - profluens_containers::mkv::element::MAX_KEY_BACKS;
    let first = *out.first().expect("the video opened");
    assert!(first.1, "opens on a flagged key");
    assert!((v.times()[back]..=v.times()[80]).contains(&first.0), "opened at {}", first.0);
    let lowest = asks_after_flush(&ran).into_iter().min().expect("read again");
    assert!(lowest >= v.clusters()[back], "read from {lowest}, cue {}", v.clusters()[back]);
    assert!(out.last().is_some_and(|f| f.0 >= time_of_last(keys, per)), "played to the end");
}

fn time_of_last(keys: u64, per: u64) -> u64 {
    (keys * per - 1) * 40 * MS
}

/// An IDR every third key, a fresh seek past two false ones still walks back to it.
#[test]
fn a_seek_past_false_keys_walks_back_to_the_idr_within_the_steps_back() {
    let (keys, per) = (100, 5);
    let file = avc_keyed(keys, per, &|k| k % 3 == 0);
    let cues = parsed(&file).cues;
    let v = cues.track(1).expect("cued");
    let target = v.times()[80] + 100 * MS;
    let ran = play_capped(&file, target);
    let out = ran.after_flush(0);
    assert_eq!(out.first(), Some(&(v.times()[78], true)), "the IDR two cues back first");
    let at = |t: u64| out.iter().find(|f| f.0 == t).map(|f| f.1);
    assert_eq!((at(v.times()[79]), at(v.times()[80])), (Some(false), Some(false)));
}

/// The walk back reads the set ahead of the false key again, which waits for one behind it, as the
/// last cued.
#[test]
fn a_walk_back_past_a_false_key_puts_out_a_set_of_several_blocks_once() {
    let segment = |kind: u8, len: u8| [&[kind, 0, len][..], &vec![kind; len as usize]].concat();
    let parts = [segment(0x16, 19), segment(0x17, 10), segment(0x15, 90), segment(0x80, 0)];
    let file = avc_beside(100, 5, &|k| k % 3 == 0, &parts);
    let ran = play_capped(&file, 16_100 * MS);
    assert_eq!(ran.after_flush(0).first(), Some(&(15_600 * MS, true)), "the IDR two cues back");
    let from = ran.seen.iter().rposition(|(pad, seen)| *pad == 1 && *seen == Seen::Flush).unwrap();
    let sets: Vec<(u64, usize)> = ran.seen[from..]
        .iter()
        .filter_map(|(pad, seen)| match seen {
            Seen::Frame { pts: Some(pts), len, .. } if *pad == 1 => Some((pts / MS, *len)),
            _ => None,
        })
        .collect();
    let want: Vec<_> = (8..16).map(|sec| (sec * 1_000 + 880, parts.concat().len())).collect();
    assert_eq!(sets, want);
}

/// 10 s of pictures, a keyframe each 2 s, beside 120 s of sound.
fn short_video() -> Option<Vec<u8>> {
    ffmpeg(
        "short_video.mkv",
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=96x64:rate=25:d=10",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:d=120",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-g",
            "50",
            "-c:a",
            "aac",
            "-b:a",
            "64k",
            // else the encoder's last delayed pictures go 10 s before the end of the file
            "-max_interleave_delta",
            "0",
        ],
    )
}

/// Where in what the sinks saw pad `pad` ended, and the first frame of `of` stamped `at` or
/// later.
fn eos_at(ran: &Ran, pad: usize) -> Option<usize> {
    ran.seen.iter().rposition(|(p, s)| *p == pad && *s == Seen::Eos)
}

fn first_from(ran: &Ran, pad: usize, at: u64) -> Option<usize> {
    ran.seen.iter().position(|(p, s)| {
        *p == pad && matches!(s, Seen::Frame { pts: Some(pts), .. } if *pts >= at)
    })
}

#[test]
fn a_track_that_ends_early_ends_its_pad_while_the_others_play_on() {
    let Some(file) = short_video() else { return };
    let ran = play(&file, &|_| true, None, &|_| false);
    let video_end = eos_at(&ran, 0).expect("the video ended");
    // ended 30 s of stream past its last picture, the sinks see it some passes later
    let sound = first_from(&ran, 1, 90 * S).expect("sound at 90 s");
    assert!(video_end < sound, "the video ended long before the end of the file");
    let video = ran.after_flush(0);
    assert!(video.last().is_some_and(|f| f.0 >= 9_900 * MS), "every picture went out");
    let last = ran.after_flush(1).last().map(|f| f.0).unwrap_or(0);
    assert!(last >= 119 * S, "the sound played on to {last}");
}

/// The last picture of a track timed by decode order waits for the next, which never comes.
#[test]
fn a_track_that_ends_early_puts_out_the_pictures_that_wait_for_their_order() {
    const OPUS_HEAD: &[u8; 19] = b"OpusHead\x01\x02\x38\x01\x80\xbb\x00\x00\x00\x00\x00";
    let mut bitmap = [40u32, 64, 48, 0x18_0001].map(u32::to_le_bytes).concat();
    bitmap.extend(b"MPG2");
    bitmap.extend([0; 20]);
    let opus = TrackConfig::audio(2, "A_OPUS", OPUS_HEAD.to_vec(), 48_000.0, 2, 0);
    let video = TrackConfig::video(1, "V_MS/VFW/FOURCC", bitmap, 64, 48);
    let mut writer = MatroskaWriter::new(vec![video, opus]);
    writer.enable_cues();
    let mut file = Vec::new();
    writer.write_header(&mut file).unwrap();
    for ms in (0..60_000).step_by(20) {
        if ms < 2_000 && ms % 40 == 0 {
            let kind = if ms % 400 == 0 { 1 } else { 2 };
            let picture = [0, 0, 1, 0, 0, kind << 3, 0xFF];
            writer.write_frame(&mut file, 1, ms * MS, &picture, kind == 1).unwrap();
        }
        writer.write_frame(&mut file, 2, ms * MS, &[0xFC, 0], true).unwrap();
    }
    writer.finalize(&mut file);
    let ran = play(&file, &|_| true, None, &|_| false);
    let video: Vec<u64> = ran.after_flush(0).iter().map(|frame| frame.0).collect();
    assert_eq!(video, (0..50).map(|at| at * 40 * MS).collect::<Vec<_>>());
    let end = eos_at(&ran, 0).expect("the video ended");
    assert!(end < first_from(&ran, 1, 50 * S).expect("sound at 50 s"));
}

#[test]
fn a_seek_past_a_tracks_end_ends_its_pad_before_the_target() {
    let Some(file) = short_video() else { return };
    let ran = play(&file, &|_| true, Some((Timestamp(60 * S), SeekMode::Accurate)), &|_| true);
    let video_end = eos_at(&ran, 0).expect("the video ended");
    let sound = first_from(&ran, 1, 60 * S).expect("sound from the target");
    assert!(video_end < sound, "the video ended before the sound at the target went out");
    assert!(ran.after_flush(1).len() > 1000, "the sound flows");
}

#[test]
fn a_seek_back_after_a_track_ended_plays_it_again() {
    let Some(file) = short_video() else { return };
    let ended: &When = &|seen| seen.iter().any(|(p, s)| *p == 0 && *s == Seen::Eos);
    let ran = play_seeks(&file, &|_| true, &[(Timestamp(5 * S), SeekMode::Accurate, ended)]);
    let video = ran.after_flush(0);
    assert_eq!(video.first(), Some(&(4 * S, true)), "the video again from its keyframe");
    assert!(video.last().is_some_and(|f| f.0 >= 9_900 * MS), "to its end");
    assert!(ran.after_flush(1).last().is_some_and(|f| f.0 >= 119 * S));
}

/// 4 s of pictures each 40 ms and Opus packets each 20 ms, the clock at `from_ms` on the first,
/// the sound's blocks `lead_ms` ahead of the pictures'.
fn clock_from(from_ms: u64, lead_ms: u64, cued: bool) -> Vec<u8> {
    const OPUS_HEAD: &[u8; 19] = b"OpusHead\x01\x02\x38\x01\x80\xbb\x00\x00\x00\x00\x00";
    let opus = TrackConfig::audio(2, "A_OPUS", OPUS_HEAD.to_vec(), 48_000.0, 2, 0);
    let mut w = MatroskaWriter::new(vec![TrackConfig::vp8(1, 320, 240), opus]);
    if cued {
        w.enable_cues();
    }
    let mut out = Vec::new();
    w.write_header(&mut out).unwrap();
    for ms in (0..4_000 + lead_ms).step_by(20) {
        if ms < 4_000 {
            w.write_frame(&mut out, 2, (from_ms + ms) * MS, &[0xFC, (ms / 20) as u8], true)
                .unwrap();
        }
        if let Some(ms) = ms.checked_sub(lead_ms).filter(|ms| ms % 40 == 0) {
            let picture = [0x5A; 64];
            w.write_frame(&mut out, 1, (from_ms + ms) * MS, &picture, ms % 2_000 == 0).unwrap();
        }
    }
    w.finalize(&mut out);
    out
}

/// A recording that keeps a running clock, or a later part of a split film.
#[test]
fn a_clock_that_starts_late_ends_no_track() {
    for from_ms in [0, 29_000, 31_000, 61_000, 36_000_000] {
        for (lead_ms, cued) in [(0, true), (0, false), (200, true), (200, false)] {
            let file = clock_from(from_ms, lead_ms, cued);
            let ran = play(&file, &|_| true, None, &|_| false);
            let frames = [0, 1].map(|pad| ran.after_flush(pad).len());
            let sound = ran.after_flush(1).last().map(|f| f.0);
            assert_eq!(frames, [100, 200], "from {from_ms} ms, lead {lead_ms}, cued {cued}");
            assert_eq!(sound, Some((from_ms + 3_980) * MS));
        }
    }
}

/// 10 s of 32 KiB pictures, a keyframe each 2 s, beside 20 ms Opus packets, so a group is far
/// over what a long pre-roll may step back.
fn wide_groups() -> Vec<u8> {
    const OPUS_HEAD: &[u8; 19] = b"OpusHead\x01\x02\x38\x01\x80\xbb\x00\x00\x00\x00\x00";
    let mut opus = TrackConfig::audio(2, "A_OPUS", OPUS_HEAD.to_vec(), 48_000.0, 2, 0);
    opus.seek_pre_roll_ns = 80 * MS;
    let mut w = MatroskaWriter::new(vec![TrackConfig::vp8(1, 320, 240), opus]);
    w.enable_cues();
    let mut out = Vec::new();
    w.write_header(&mut out).unwrap();
    let picture = vec![0x5A; 32 << 10];
    for ms in (0..10_000u64).step_by(20) {
        if ms % 40 == 0 {
            w.write_frame(&mut out, 1, ms * MS, &picture, ms % 2_000 == 0).unwrap();
        }
        w.write_frame(&mut out, 2, ms * MS, &[0xFC, (ms / 20) as u8], true).unwrap();
    }
    w.finalize(&mut out);
    out
}

/// A seek beside Opus reads from the keyframe's Cluster, not the group before it, and the
/// sound starts at the picture.
#[test]
fn a_seek_beside_opus_reads_from_the_keyframes_cluster() {
    let file = wide_groups();
    let playing: &When = &|seen| seen.iter().any(|(p, s)| *p == 0 && *s != Seen::Flush);
    let ran = play(&file, &|_| true, Some((Timestamp(5_300 * MS), SeekMode::Keyframe)), playing);
    let &(key, flagged) = ran.after_flush(0).first().expect("pictures after the seek");
    assert!(flagged, "a keyframe first");
    let index = ran.index.as_ref().expect("an index");
    let at = index.entries.iter().position(|e| e.time_ns == key).expect("the keyframe's entry");
    let (e, before) = (index.entries[at], index.entries[at.checked_sub(1).expect("one before")]);
    assert!(e.byte - before.byte > PRE_ROLL_BYTES, "a group over the cap");
    assert_eq!((e.restart, e.restart_ns), (e.byte, e.time_ns), "no step back");

    let last = |pad: usize| ran.seen.iter().rposition(|(p, s)| *p == pad && *s == Seen::Flush);
    let flushed = last(SOURCE).expect("the source flushed");
    let video = last(0).expect("the video flushed");
    let picture = video
        + ran.seen[video..]
            .iter()
            .position(|(p, s)| *p == 0 && matches!(s, Seen::Frame { .. }))
            .expect("a picture");
    let asks: Vec<(u64, u32)> = ran.seen[flushed..picture]
        .iter()
        .filter_map(|(_, s)| match s {
            Seen::Ask { offset, len } => Some((*offset, *len)),
            _ => None,
        })
        .collect();
    assert!(!asks.is_empty(), "the seek read");
    assert!(asks.iter().all(|a| a.0 >= e.byte), "nothing of the group before, {asks:?}");

    let sound = ran.after_flush(1).first().expect("sound after the seek").0;
    assert!((key..=key + 20 * MS).contains(&sound), "sound at {sound}, the picture at {key}");
}

/// `secs` of `picture` octet pictures each 40 ms, a keyframe each 2 s, beside 20 ms Opus
/// packets, with no Cues.
fn paced(secs: u64, picture: usize) -> Vec<u8> {
    const OPUS_HEAD: &[u8; 19] = b"OpusHead\x01\x02\x38\x01\x80\xbb\x00\x00\x00\x00\x00";
    let opus = TrackConfig::audio(2, "A_OPUS", OPUS_HEAD.to_vec(), 48_000.0, 2, 0);
    let mut w = MatroskaWriter::new(vec![TrackConfig::vp8(1, 320, 240), opus]);
    let mut out = Vec::new();
    w.write_header(&mut out).unwrap();
    let mut packet = [0u8; 160];
    packet[0] = 0xFC;
    for ms in (0..secs * 1_000).step_by(20) {
        if ms % 40 == 0 {
            w.write_frame(&mut out, 1, ms * MS, &vec![0x10; picture], ms % 2_000 == 0).unwrap();
        }
        w.write_frame(&mut out, 2, ms * MS, &packet, true).unwrap();
    }
    w.finalize(&mut out);
    sized(out)
}

/// The fuzz rig's smallest pool, six 4 KiB slots and 128 KiB.
const TIGHT: (usize, u32, u64) = (4096, 6, 128 << 10);

/// The walk read a window and the chain behind it in one pass and stopped for room its frames
/// held, with nothing asked. Only a drain of those frames frees it, and the demuxer had drained
/// before the walk, so the run sat idle.
#[test]
fn a_walk_stopped_for_room_its_frames_hold_drains_them_and_reads_on() {
    let file = paced(2, 6_000);
    let ran = play_set(&file, &|_| true, &[], Setup { pool: TIGHT, ..ROOMY });
    assert!(ran.ended, "the run ended");
    assert_eq!(ran.after_flush(0).len(), 50, "every picture");
    assert_eq!(ran.after_flush(1).len(), 100, "every packet");
}

/// Answers held back left the walk a window, the chain, a frame joined from them and a window
/// read again for an element across their seam, every slot of the pool. The copy of the next
/// frame out then waited on a slot only it would give back.
#[test]
fn the_walks_reads_leave_the_pool_room_for_its_frames_copies() {
    let file = paced(4, 2_000);
    for seed in [1, 3] {
        let ran = play_set(&file, &|n| n == 0, &[], Setup { pool: TIGHT, delay: 7, seed, ..ROOMY });
        assert!(ran.ended, "seed {seed}, the run ended");
        assert_eq!(ran.after_flush(0).len(), 100, "seed {seed}, every picture");
    }
}

/// The fuzz rig's pools, the second four 1 KiB slots and 64 KiB.
const RIG: [(usize, u32, u64); 4] =
    [TIGHT, (1024, 4, 64 << 10), (64 << 10, 16, 2 << 20), (256 << 10, 24, 32 << 20)];

/// Plays `file` with every pad linked in each of the rig's pools, asserting the run ended.
fn play_rig(file: &[u8]) -> Vec<((usize, u32, u64), Ran)> {
    let ran = |pool| (pool, play_set(file, &|_| true, &[], Setup { pool, ..ROOMY }));
    let runs: Vec<_> = RIG.into_iter().map(ran).collect();
    runs.iter().for_each(|(pool, ran)| assert!(ran.ended, "{pool:?}, the run ended"));
    runs
}

/// The walk joined a frame from the window walked and the next past the caps while the window
/// after them stayed asked, the pool's every slot. The Opus head then waited on a slot that
/// only the frames behind it would give back.
#[test]
fn a_join_past_the_caps_gives_back_the_window_ahead_it_does_not_need() {
    for (pool, ran) in play_rig(&paced(1, 1_000)) {
        assert_eq!(ran.after_flush(0).len(), 25, "{pool:?}, every picture");
        assert_eq!(ran.after_flush(1).len(), 50, "{pool:?}, every packet");
    }
}

/// Pictures past the window's cap span the window walked and the chain, and their copy does not
/// fit beside those in 64 KiB. Each is read whole on its own instead, its buffer the whole pool
/// once the windows and the chain past it go back.
#[test]
fn a_frame_that_does_not_fit_beside_its_windows_is_read_whole() {
    for (pool, ran) in play_rig(&paced(1, 60_000)) {
        assert_eq!(ran.after_flush(0).len(), 25, "{pool:?}, every picture");
        assert_eq!(ran.after_flush(1).len(), 50, "{pool:?}, every packet");
    }
}

fn bits(out: &mut Vec<u8>, acc: &mut (u64, u32), value: u32, len: u32) {
    acc.0 |= u64::from(value) << acc.1;
    acc.1 += len;
    while acc.1 >= 8 {
        out.push(acc.0 as u8);
        (acc.0, acc.1) = (acc.0 >> 8, acc.1 - 8);
    }
}

/// A Huffman code goes out most significant bit first (RFC 1951 section 3.1.1).
fn code(out: &mut Vec<u8>, acc: &mut (u64, u32), value: u32, len: u32) {
    bits(out, acc, value.reverse_bits() >> (32 - len), len);
}

/// zlib of `1 + 258 k` zeros in one fixed Huffman block, a literal then `k` matches of 258 at
/// distance 1 (RFC 1951 section 3.2.6).
fn zlib_zeros(k: usize) -> Vec<u8> {
    let (mut out, mut acc) = (vec![0x78, 0x01], (0u64, 0u32));
    bits(&mut out, &mut acc, 0b011, 3);
    code(&mut out, &mut acc, 0x30, 8);
    for _ in 0..k {
        code(&mut out, &mut acc, 0b1100_0101, 8);
        code(&mut out, &mut acc, 0, 5);
    }
    code(&mut out, &mut acc, 0, 7);
    if acc.1 > 0 {
        out.push(acc.0 as u8);
    }
    out.extend_from_slice(
        &profluens_containers::inflate::adler32(&vec![0; 1 + 258 * k]).to_be_bytes(),
    );
    out
}

/// A zlib text track of frames inflating to `1 + 258 k` zeros for each `k`, four a Cluster, with
/// `pad` octets of Void after the first Cluster.
fn inflating(ks: &[usize], pad: usize) -> Vec<u8> {
    let el = |out: &mut Vec<u8>, i: &[u8], body: &[u8]| ebml::write_binary(out, i, body);
    let mut comp = Vec::new();
    ebml::write_uint(&mut comp, id::CONTENT_COMP_ALGO, 0);
    let mut enc = Vec::new();
    ebml::write_uint(&mut enc, id::CONTENT_ENCODING_SCOPE, 1);
    el(&mut enc, id::CONTENT_COMPRESSION, &comp);
    let mut encs = Vec::new();
    el(&mut encs, id::CONTENT_ENCODING, &enc);
    let mut te = Vec::new();
    ebml::write_uint(&mut te, id::TRACK_NUMBER, 1);
    ebml::write_uint(&mut te, id::TRACK_TYPE, 0x11);
    ebml::write_string(&mut te, id::CODEC_ID, "S_TEXT/UTF8");
    el(&mut te, id::CONTENT_ENCODINGS, &encs);
    let mut tracks = Vec::new();
    el(&mut tracks, id::TRACK_ENTRY, &te);
    let mut info = Vec::new();
    ebml::write_uint(&mut info, id::TIMESTAMP_SCALE, 1_000_000);
    let mut file = Vec::new();
    let mut head = Vec::new();
    ebml::write_string(&mut head, id::DOC_TYPE, "matroska");
    el(&mut file, id::EBML, &head);
    ebml::write_id(&mut file, id::SEGMENT);
    ebml::write_unknown_size(&mut file);
    el(&mut file, id::INFO, &info);
    el(&mut file, id::TRACKS, &tracks);
    for (c, run) in ks.chunks(4).enumerate() {
        let mut cluster = Vec::new();
        ebml::write_uint(&mut cluster, id::TIMESTAMP, c as u64 * 1_000);
        for (n, k) in run.iter().enumerate() {
            let mut block = vec![0x81, 0, n as u8 * 50, 0x80];
            block.extend_from_slice(&zlib_zeros(*k));
            el(&mut cluster, id::SIMPLE_BLOCK, &block);
        }
        el(&mut file, id::CLUSTER, &cluster);
        if c == 0 && pad > 0 {
            el(&mut file, id::VOID, &vec![0; pad]);
        }
    }
    file
}

/// The octets of each frame a pad put out.
fn lens(ran: &Ran, pad: usize) -> Vec<usize> {
    let of = |(p, s): &(usize, Seen)| match s {
        Seen::Frame { len, .. } if *p == pad => Some(*len),
        _ => None,
    };
    ran.seen.iter().filter_map(of).collect()
}

/// A caption inflating past the quarter of 64 KiB the walk leaves for the frames put out waited
/// on the windows of the chain asked past the file's end, which nothing would walk.
#[test]
fn the_chain_past_the_end_goes_back_for_a_frame_put_out() {
    let ks = [0, 0, 0, 64, 0, 0, 0, 64];
    let want: Vec<usize> = ks.iter().map(|k| 1 + 258 * k).collect();
    for (pool, ran) in play_rig(&inflating(&ks, 0)) {
        assert_eq!(lens(&ran, 0), want, "{pool:?}, every caption whole");
    }
}

/// The same caption out while the chain holds the file past it. Its windows go back for the
/// caption and are read again after it.
#[test]
fn the_chain_ahead_goes_back_for_a_frame_put_out_that_needs_its_room() {
    let ks = [0, 64, 0, 0, 0, 0, 0, 0];
    let want: Vec<usize> = ks.iter().map(|k| 1 + 258 * k).collect();
    for (pool, ran) in play_rig(&inflating(&ks, 100 << 10)) {
        assert_eq!(lens(&ran, 0), want, "{pool:?}, every caption whole");
    }
}

/// A caption inflating to 50 KiB never fits in 64 KiB beside the window its block lies in,
/// which only the captions after it give back. It goes out in a buffer of its own.
#[test]
fn a_frame_put_out_that_never_fits_beside_the_walks_window_goes_out_unpooled() {
    let ks = [0, 194, 0, 0, 0, 0, 0, 0];
    let want: Vec<usize> = ks.iter().map(|k| 1 + 258 * k).collect();
    for (pool, ran) in play_rig(&inflating(&ks, 100 << 10)) {
        assert_eq!(lens(&ran, 0), want, "{pool:?}, every caption whole");
    }
}

/// `secs` of 2 KiB pictures each 40 ms, a keyframe and a Cluster each 2 s, no Cues, as a muxer
/// writing to a pipe leaves it.
fn cueless(secs: u64) -> Vec<u8> {
    let mut w = MatroskaWriter::new(vec![TrackConfig::vp8(1, 320, 240)]);
    w.set_duration_ns(secs * S);
    let mut out = Vec::new();
    w.write_header(&mut out).unwrap();
    let picture = vec![0x10; 2 << 10];
    for ms in (0..secs * 1_000).step_by(40) {
        w.write_frame(&mut out, 1, ms * MS, &picture, ms % 2_000 == 0).unwrap();
    }
    w.finalize(&mut out);
    sized(out)
}

/// Seeks once pad 0 saw `flushes` flushes and `n` pictures after the last.
fn after_pictures(flushes: usize, n: usize) -> impl Fn(&[(usize, Seen)]) -> bool {
    move |seen| {
        let of = |s: &&(usize, Seen)| s.0 == 0;
        let at = seen.iter().filter(of).filter(|s| s.1 == Seen::Flush).count();
        let from =
            seen.iter().rposition(|(p, s)| *p == 0 && *s == Seen::Flush).map_or(0, |i| i + 1);
        let shown = seen[from..].iter().filter(of).filter(|s| matches!(s.1, Seen::Frame { .. }));
        at == flushes && shown.count() >= n
    }
}

/// The first picture pad 0 put out after each flush.
fn firsts(ran: &Ran) -> Vec<(u64, bool)> {
    let (mut out, mut want) = (Vec::new(), false);
    for (_, s) in ran.seen.iter().filter(|(p, _)| *p == 0) {
        match s {
            Seen::Flush => want = true,
            Seen::Frame { pts: Some(pts), key, .. } if want => {
                out.push((*pts, *key));
                want = false;
            }
            _ => {}
        }
    }
    out
}

/// A cue-less file grows its index from the keyframes read, so seeks far apart leave stretches
/// not read between its entries. A seek into one lands on a keyframe shortly before the target,
/// not on the last one read before the stretch, and one into a stretch read lands on its
/// keyframe as before.
#[test]
fn a_seek_into_a_stretch_of_a_cueless_file_not_read_lands_shortly_before_the_target() {
    let file = cueless(240);
    let targets = [40, 200, 180, 110, 150, 43];
    for mode in [SeekMode::Keyframe, SeekMode::Accurate] {
        let whens: Vec<Box<When>> =
            (0..targets.len()).map(|k| Box::new(after_pictures(k, 25)) as Box<When>).collect();
        let seeks: Vec<(Timestamp, SeekMode, &When)> =
            targets.iter().zip(&whens).map(|(t, w)| (Timestamp(t * S), mode, &**w)).collect();
        let ran = play_seeks(&file, &|_| true, &seeks);
        let index = ran.index.as_ref().expect("an index");
        assert!(!index.unread.is_empty(), "{mode:?}, stretches not read");
        let got = firsts(&ran);
        assert_eq!(got.len(), targets.len(), "{mode:?}, a picture after each seek, {got:?}");
        for (&target, &(pts, key)) in targets.iter().zip(&got) {
            let early = (target * S).checked_sub(pts);
            assert!(key, "{mode:?}, a keyframe first at {pts}");
            assert!(early.is_some_and(|e| e <= 6 * S), "{mode:?}, {target} s landed at {pts}");
        }
        assert_eq!(got[5].0, 42 * S, "{mode:?}, a stretch read seeks to its keyframe");
    }
}

#[test]
fn still_seek_emits_one_video_keyframe_and_stops_reading_ahead() {
    let mut writer = MatroskaWriter::new(vec![
        TrackConfig::video(1, "V_VP9", Vec::new(), 64, 48),
        TrackConfig::audio(2, "A_OPUS", Vec::new(), 48_000.0, 2, 16),
        TrackConfig::audio(3, "S_TEXT/UTF8", Vec::new(), 0.0, 0, 0),
    ]);
    writer.enable_cues();
    let mut file = Vec::new();
    writer.write_header(&mut file).expect("header");
    let big_video = vec![0x11u8; 32 << 10];
    let audio_pkt = vec![0x22u8; 4 << 10];
    for sec in 0..20u64 {
        let base = sec * S;
        writer.write_frame(&mut file, 1, base, &big_video, true).expect("video key");
        writer.write_frame(&mut file, 2, base, &audio_pkt, true).expect("audio");
        if sec % 5 == 0 {
            writer.write_frame(&mut file, 3, base, b"caption", true).expect("caption");
        }
        for step in 1..4u64 {
            let pts = base + step * 250 * MS;
            writer.write_frame(&mut file, 1, pts, &big_video, false).expect("video delta");
            writer.write_frame(&mut file, 2, pts, &audio_pkt, true).expect("audio");
        }
    }
    writer.finalize(&mut file);
    let file = sized(file);

    let clock = MockClock::new();
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let mut pipeline = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
    let out = Arc::new(Mutex::new(Vec::new()));
    let src = pipeline.add(MemSrc {
        file: Arc::from(file.as_slice()),
        out: Arc::clone(&out),
        delay: 0,
        prng: Prng::new(0),
        held: Vec::new(),
    });
    let demux = pipeline
        .add(MkvDemux::with_parsed(Arc::new(parsed(&file))).without_extras().with_held_start());
    pipeline.set_element_pool(src, 1 << 20, 8);
    pipeline.set_element_pool_bytes(demux, 128 << 10, 256, 32 << 20);
    pipeline.link(src.src(OUT), demux.sink(MkvDemux::IN)).expect("src -> demux");
    let added = pipeline.preroll().expect("preroll");
    assert_eq!(added.srcs.len(), 3);
    for (pad_idx, src_added) in added.srcs.iter().enumerate() {
        let sink = pipeline.add(RecSink { pad: pad_idx, out: Arc::clone(&out) });
        pipeline.link(demux.src(src_added.pad), sink.sink(SinkPad(0))).expect("demux -> sink");
    }
    let mut run = pipeline.step(Arc::clone(&shared)).expect("step");
    let control = pipeline.control();

    let drive = |run: &mut profluens_core::sched::Stepped| {
        for pass_idx in 0u64..10_000 {
            let ready: Vec<usize> = (0..run.groups()).filter(|g| run.ready(*g)).collect();
            if ready.is_empty() {
                return;
            }
            run.pass(ready[pass_idx as usize % ready.len()]).expect("pass");
        }
        panic!("pipeline did not go idle");
    };

    drive(&mut run);
    assert!(out.lock().unwrap().is_empty(), "held start reads nothing");

    control.seek(Timestamp(10 * S), SeekMode::Key).expect("still seek");
    drive(&mut run);
    let after_still = out.lock().unwrap().clone();
    let still_asks: Vec<(u64, u32)> = after_still
        .iter()
        .filter_map(|(pad, ev)| match (*pad, ev) {
            (SOURCE, Seen::Ask { offset, len }) => Some((*offset, *len)),
            _ => None,
        })
        .collect();
    let video_frames: Vec<(Option<u64>, bool)> = after_still
        .iter()
        .filter_map(|(pad, ev)| match (*pad, ev) {
            (0, Seen::Frame { pts, key, .. }) => Some((*pts, *key)),
            _ => None,
        })
        .collect();
    let audio_frames = after_still
        .iter()
        .filter(|(pad, ev)| *pad == 1 && matches!(ev, Seen::Frame { .. }))
        .count();
    let text_frames = after_still
        .iter()
        .filter(|(pad, ev)| *pad == 2 && matches!(ev, Seen::Frame { .. }))
        .count();
    assert_eq!(
        still_asks.len(),
        1,
        "expected single read without ahead windows, got {still_asks:?}"
    );
    assert_eq!(video_frames, vec![(Some(10 * S), true)], "expected single video keyframe");
    assert_eq!(audio_frames, 0, "still seek must skip audio");
    assert_eq!(text_frames, 0, "still seek must skip subtitles");

    // Resume normal playback from 12s and verify all tracks flow to EOS.
    let mark = after_still.len();
    control.seek(Timestamp(12 * S), SeekMode::Keyframe).expect("normal seek");
    drive(&mut run);
    let resumed = &out.lock().unwrap()[mark..];
    let resumed_video =
        resumed.iter().filter(|(pad, ev)| *pad == 0 && matches!(ev, Seen::Frame { .. })).count();
    let resumed_audio =
        resumed.iter().filter(|(pad, ev)| *pad == 1 && matches!(ev, Seen::Frame { .. })).count();
    let resumed_text =
        resumed.iter().filter(|(pad, ev)| *pad == 2 && matches!(ev, Seen::Frame { .. })).count();
    assert!(resumed_video > 10, "video must resume normally, got {resumed_video}");
    assert!(resumed_audio > 10, "audio must resume normally, got {resumed_audio}");
    assert!(resumed_text >= 1, "subtitles must resume normally, got {resumed_text}");
    let _ = run.finish();
}

struct PushAllSrc {
    file: Vec<u8>,
    pos: usize,
}

impl Element for PushAllSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        if self.pos >= self.file.len() {
            return Ok(Flow::Eos);
        }
        let chunk = &self.file[self.pos..];
        let Some(mut buf) = ctx.alloc_exact(chunk.len()) else {
            return Ok(Flow::Ok);
        };
        buf.memory.as_mut_full()[..chunk.len()].copy_from_slice(chunk);
        buf.memory.set_len(chunk.len());
        self.pos = self.file.len();
        ctx.out(OUT).push(buf);
        Ok(Flow::Eos)
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if matches!(event, Event::FlushStart) {
            self.pos = ctx.seek_target().map_or(0, |target| target.to_byte as usize);
        }
        Ok(())
    }
}

#[test]
fn pushed_still_seek_with_immediate_eos_emits_only_one_video_keyframe() {
    let mut writer = MatroskaWriter::new(vec![
        TrackConfig::video(1, "V_VP9", Vec::new(), 64, 48),
        TrackConfig::audio(2, "A_OPUS", Vec::new(), 48_000.0, 2, 16),
    ]);
    writer.enable_cues();
    let mut file = Vec::new();
    writer.write_header(&mut file).expect("header");
    let frame = vec![0x33u8; 4096];
    for sec in 0..20u64 {
        let base = sec * S;
        writer.write_frame(&mut file, 1, base, &frame, true).expect("video key");
        writer.write_frame(&mut file, 2, base, &frame, true).expect("audio");
        writer.write_frame(&mut file, 1, base + 500 * MS, &frame, false).expect("video delta");
    }
    writer.finalize(&mut file);
    let file = sized(file);

    let clock = MockClock::new();
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let mut pipeline = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
    let out = Arc::new(Mutex::new(Vec::new()));
    let src = pipeline.add(PushAllSrc { file: file.clone(), pos: 0 });
    let demux = pipeline.add(MkvDemux::with_parsed(Arc::new(parsed(&file))).without_extras());
    pipeline.link(src.src(OUT), demux.sink(MkvDemux::IN)).expect("src -> demux");
    let added = pipeline.preroll().expect("preroll");
    for (pad_idx, src_added) in added.srcs.iter().enumerate() {
        let sink = pipeline.add(RecSink { pad: pad_idx, out: Arc::clone(&out) });
        pipeline.link(demux.src(src_added.pad), sink.sink(SinkPad(0))).expect("demux -> sink");
    }
    let mut run = pipeline.step(Arc::clone(&shared)).expect("step");
    let control = pipeline.control();
    control.seek(Timestamp(10 * S), SeekMode::Key).expect("still seek");
    for pass_idx in 0u64..10_000 {
        let ready: Vec<usize> = (0..run.groups()).filter(|g| run.ready(*g)).collect();
        if ready.is_empty() {
            break;
        }
        run.pass(ready[pass_idx as usize % ready.len()]).expect("pass");
    }
    let _ = run.finish();

    let seen = out.lock().unwrap();
    let video_frames: Vec<(Option<u64>, bool)> = seen
        .iter()
        .filter_map(|(pad, ev)| match (*pad, ev) {
            (0, Seen::Frame { pts, key, .. }) => Some((*pts, *key)),
            _ => None,
        })
        .collect();
    let audio_frames =
        seen.iter().filter(|(pad, ev)| *pad == 1 && matches!(ev, Seen::Frame { .. })).count();
    assert_eq!(video_frames, vec![(Some(10 * S), true)]);
    assert_eq!(audio_frames, 0);
}

#[test]
fn still_seek_handles_audio_unlink_empty_keyframe_and_large_attachments() {
    use profluens_core::topology::Leave;

    // Build an MKV with a 0-byte video keyframe at 10s, a non-empty keyframe at 11s,
    // an audio track, and a 600 KiB Attachments element past the head (> SIDE_FIRST = 64 KiB).
    let mut writer = MatroskaWriter::new(vec![
        TrackConfig::video(1, "V_VP9", Vec::new(), 64, 48),
        TrackConfig::audio(2, "A_OPUS", Vec::new(), 48_000.0, 2, 16),
    ]);
    writer.enable_cues();
    let mut file = Vec::new();
    writer.write_header(&mut file).expect("header");
    let frame = vec![0x44u8; 4096];
    for sec in 0..15u64 {
        let base = sec * S;
        let payload: &[u8] = if sec == 10 { &[] } else { &frame };
        writer.write_frame(&mut file, 1, base, payload, true).expect("video key");
        writer.write_frame(&mut file, 2, base, &frame, true).expect("audio");
    }
    writer.finalize(&mut file);

    // Append a 600 KiB Attachments element and patch the parsed SeekHead index so MkvDemux
    // fetches it in three reads (64 KiB, 512 KiB, the whole) while parked on a still.
    let mut attached_file = Vec::new();
    ebml::write_string(&mut attached_file, id::FILE_NAME, "font.ttf");
    ebml::write_string(&mut attached_file, id::FILE_MEDIA_TYPE, "application/octet-stream");
    ebml::write_binary(&mut attached_file, id::FILE_DATA, &vec![0xABu8; 600 << 10]);
    ebml::write_uint(&mut attached_file, id::FILE_UID, 42);
    let mut attachments_body = Vec::new();
    ebml::write_binary(&mut attachments_body, id::ATTACHED_FILE, &attached_file);
    ebml::write_binary(&mut file, id::ATTACHMENTS, &attachments_body);
    let file = sized(file);
    let attachments_offset = file
        .windows(id::ATTACHMENTS.len())
        .rposition(|window| window == id::ATTACHMENTS)
        .expect("attachments element") as u64;

    let mut parsed_head = parsed(&file);
    parsed_head.index.as_mut().expect("parsed seek index").attachments = Some(attachments_offset);

    let clock = MockClock::new();
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let mut pipeline = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
    let out = Arc::new(Mutex::new(Vec::new()));
    let src = pipeline.add(MemSrc {
        file: Arc::from(file.as_slice()),
        out: Arc::clone(&out),
        delay: 0,
        prng: Prng::new(0),
        held: Vec::new(),
    });
    let demux_el = MkvDemux::with_parsed(Arc::new(parsed_head)).with_held_start();
    let extras = demux_el.extras();
    let demux = pipeline.add(demux_el);
    pipeline.set_element_pool(src, 1 << 20, 8);
    pipeline.set_element_pool_bytes(demux, 128 << 10, 256, 32 << 20);
    pipeline.link(src.src(OUT), demux.sink(MkvDemux::IN)).expect("src -> demux");
    let added = pipeline.preroll().expect("preroll");
    let video_sink = pipeline.add(RecSink { pad: 0, out: Arc::clone(&out) });
    let audio_sink = pipeline.add(RecSink { pad: 1, out: Arc::clone(&out) });
    pipeline.link(demux.src(added.srcs[0].pad), video_sink.sink(SinkPad(0))).expect("v link");
    pipeline.link(demux.src(added.srcs[1].pad), audio_sink.sink(SinkPad(0))).expect("a link");

    let mut run = pipeline.step(Arc::clone(&shared)).expect("step");
    let control = pipeline.control();
    let drive = |run: &mut profluens_core::sched::Stepped| {
        for pass_idx in 0u64..10_000 {
            let ready: Vec<usize> = (0..run.groups()).filter(|g| run.ready(*g)).collect();
            if ready.is_empty() {
                return;
            }
            run.pass(ready[pass_idx as usize % ready.len()]).expect("pass");
        }
        panic!("pipeline did not go idle");
    };

    drive(&mut run);
    control.seek(Timestamp(10 * S), SeekMode::Key).expect("still seek");
    drive(&mut run);

    let video_frames_first: Vec<(Option<u64>, bool, usize)> = out
        .lock()
        .unwrap()
        .iter()
        .filter_map(|(pad, ev)| match (*pad, ev) {
            (0, Seen::Frame { pts, key, len }) => Some((*pts, *key, *len)),
            _ => None,
        })
        .collect();
    assert_eq!(
        video_frames_first,
        vec![(Some(11 * S), true, 4096)],
        "empty keyframe at 10s must not finish still seek; must emit non-empty 11s keyframe"
    );
    assert!(extras.settled(), "attachments continuation must settle while parked on still");
    let attachments = extras.attachments();
    assert_eq!(attachments.len(), 1);
    assert_eq!((attachments[0].name.as_str(), attachments[0].data.len()), ("font.ttf", 600 << 10));

    // Unlink audio while parked on the still; displayed video frame must not advance.
    pipeline.remove(audio_sink, Leave::Cut).expect("remove audio");
    pipeline.commit().expect("commit");
    drive(&mut run);
    let video_frames_after_unlink: Vec<(Option<u64>, bool, usize)> = out
        .lock()
        .unwrap()
        .iter()
        .filter_map(|(pad, ev)| match (*pad, ev) {
            (0, Seen::Frame { pts, key, len }) => Some((*pts, *key, *len)),
            _ => None,
        })
        .collect();
    assert_eq!(
        video_frames_after_unlink, video_frames_first,
        "unlinking audio must not emit a second still video frame"
    );
    let _ = run.finish();
}

#[test]
fn still_seek_on_false_cue_emits_fallback_cra_and_unpublishes_false_cue() {
    let Some((file, trail, cra)) = false_keyed(true) else { return };
    let clock = MockClock::new();
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let mut pipeline = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
    let out = Arc::new(Mutex::new(Vec::new()));
    let src = pipeline.add(MemSrc {
        file: Arc::from(file.as_slice()),
        out: Arc::clone(&out),
        delay: 0,
        prng: Prng::new(0),
        held: Vec::new(),
    });
    let demux = pipeline
        .add(MkvDemux::with_parsed(Arc::new(parsed(&file))).without_extras().with_held_start());
    pipeline.set_element_pool(src, 1 << 20, 8);
    pipeline.set_element_pool_bytes(demux, 128 << 10, 256, 32 << 20);
    pipeline.link(src.src(OUT), demux.sink(MkvDemux::IN)).expect("src -> demux");
    let added = pipeline.preroll().expect("preroll");
    for (pad_idx, src_added) in added.srcs.iter().enumerate() {
        let sink = pipeline.add(RecSink { pad: pad_idx, out: Arc::clone(&out) });
        pipeline.link(demux.src(src_added.pad), sink.sink(SinkPad(0))).expect("demux -> sink");
    }
    let mut run = pipeline.step(Arc::clone(&shared)).expect("step");
    let control = pipeline.control();
    let drive = |run: &mut profluens_core::sched::Stepped| {
        for pass_idx in 0u64..10_000 {
            let ready: Vec<usize> = (0..run.groups()).filter(|g| run.ready(*g)).collect();
            if ready.is_empty() {
                return;
            }
            run.pass(ready[pass_idx as usize % ready.len()]).expect("pass");
        }
        panic!("pipeline did not go idle");
    };

    drive(&mut run);
    control.seek(Timestamp(trail + 100 * MS), SeekMode::Key).expect("still seek on false cue");
    drive(&mut run);
    let video_frames: Vec<(Option<u64>, bool)> = out
        .lock()
        .unwrap()
        .iter()
        .filter_map(|(pad, ev)| match (*pad, ev) {
            (0, Seen::Frame { pts, key, .. }) => Some((*pts, *key)),
            _ => None,
        })
        .collect();
    assert_eq!(video_frames, vec![(Some(cra), true)], "fallback CRA emitted");
    let index = pipeline.index(demux).expect("published index");
    assert!(
        index.entries.iter().all(|entry| entry.time_ns != trail),
        "false cue {trail} must be removed from published index after still fallback"
    );
    let _ = run.finish();
}

#[test]
fn pushed_still_seek_past_empty_keyframe_skips_intervening_deltas() {
    let mut writer = MatroskaWriter::new(vec![TrackConfig::video(1, "V_VP9", Vec::new(), 64, 48)]);
    writer.enable_cues();
    let mut file = Vec::new();
    writer.write_header(&mut file).expect("header");
    let frame = vec![0x55u8; 4096];
    for sec in 0..13u64 {
        let base = sec * S;
        let payload: &[u8] = if sec == 10 { &[] } else { &frame };
        writer.write_frame(&mut file, 1, base, payload, true).expect("video key");
        for step in 1..=3u64 {
            writer
                .write_frame(&mut file, 1, base + step * 250 * MS, &frame, false)
                .expect("video delta");
        }
    }
    writer.finalize(&mut file);
    let file = sized(file);

    let clock = MockClock::new();
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let mut pipeline = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
    let out = Arc::new(Mutex::new(Vec::new()));
    let src = pipeline.add(PushAllSrc { file: file.clone(), pos: 0 });
    let demux = pipeline.add(MkvDemux::with_parsed(Arc::new(parsed(&file))).without_extras());
    pipeline.link(src.src(OUT), demux.sink(MkvDemux::IN)).expect("src -> demux");
    let added = pipeline.preroll().expect("preroll");
    let sink = pipeline.add(RecSink { pad: 0, out: Arc::clone(&out) });
    pipeline.link(demux.src(added.srcs[0].pad), sink.sink(SinkPad(0))).expect("demux -> sink");

    let mut run = pipeline.step(Arc::clone(&shared)).expect("step");
    let control = pipeline.control();
    control.seek(Timestamp(10 * S), SeekMode::Key).expect("still seek");
    for pass_idx in 0u64..10_000 {
        let ready: Vec<usize> = (0..run.groups()).filter(|g| run.ready(*g)).collect();
        if ready.is_empty() {
            break;
        }
        run.pass(ready[pass_idx as usize % ready.len()]).expect("pass");
    }
    let _ = run.finish();

    let video_frames: Vec<(Option<u64>, bool)> = out
        .lock()
        .unwrap()
        .iter()
        .filter_map(|(pad, ev)| match (*pad, ev) {
            (0, Seen::Frame { pts, key, .. }) => Some((*pts, *key)),
            _ => None,
        })
        .collect();
    assert_eq!(
        video_frames,
        vec![(Some(11 * S), true)],
        "must skip delta frames after empty keyframe at 10s"
    );
}

#[test]
fn pulled_still_seek_on_false_first_cue_scans_forward_to_unflagged_avc_idr() {
    let sps = [0x67u8, 0x42, 0x00, 0x1E, 0xAB, 0x40, 0x50, 0x1E, 0xD0, 0x80];
    let pps = [0x68u8, 0xCE, 0x38, 0x80];
    let mut avcc = vec![1, 0x42, 0x00, 0x1E, 0xFF, 0xE1];
    avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    avcc.extend_from_slice(&sps);
    avcc.push(1);
    avcc.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    avcc.extend_from_slice(&pps);

    let non_idr = [0u8, 0, 0, 4, 0x41, 0x9A, 0x01, 0x02];
    let idr = [0u8, 0, 0, 4, 0x65, 0x88, 0x84, 0x21];

    let mut writer =
        MatroskaWriter::new(vec![TrackConfig::video(1, "V_MPEG4/ISO/AVC", avcc, 64, 48)]);
    writer.enable_cues();
    let mut file = Vec::new();
    writer.write_header(&mut file).expect("header");
    // False first cue at 0 ms, unflagged AVC IDR at 40 ms, flagged IDR at 80 ms.
    writer.write_frame(&mut file, 1, 0, &non_idr, true).expect("false first cue");
    writer.write_frame(&mut file, 1, 40 * MS, &idr, false).expect("unflagged idr");
    writer.write_frame(&mut file, 1, 80 * MS, &idr, true).expect("later idr");
    writer.finalize(&mut file);
    let file = sized(file);

    let clock = MockClock::new();
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let mut pipeline = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
    let out = Arc::new(Mutex::new(Vec::new()));
    let src = pipeline.add(MemSrc {
        file: Arc::from(file.as_slice()),
        out: Arc::clone(&out),
        delay: 0,
        prng: Prng::new(0),
        held: Vec::new(),
    });
    let demux = pipeline
        .add(MkvDemux::with_parsed(Arc::new(parsed(&file))).without_extras().with_held_start());
    pipeline.set_element_pool(src, 1 << 20, 8);
    pipeline.set_element_pool_bytes(demux, 128 << 10, 256, 32 << 20);
    pipeline.link(src.src(OUT), demux.sink(MkvDemux::IN)).expect("src -> demux");
    let added = pipeline.preroll().expect("preroll");
    let sink = pipeline.add(RecSink { pad: 0, out: Arc::clone(&out) });
    pipeline.link(demux.src(added.srcs[0].pad), sink.sink(SinkPad(0))).expect("demux -> sink");

    let mut run = pipeline.step(Arc::clone(&shared)).expect("step");
    let control = pipeline.control();
    let drive = |run: &mut profluens_core::sched::Stepped| {
        for pass_idx in 0u64..10_000 {
            let ready: Vec<usize> = (0..run.groups()).filter(|g| run.ready(*g)).collect();
            if ready.is_empty() {
                return;
            }
            run.pass(ready[pass_idx as usize % ready.len()]).expect("pass");
        }
        panic!("pipeline did not go idle");
    };

    drive(&mut run);
    control.seek(Timestamp::ZERO, SeekMode::Key).expect("still seek on false first cue");
    drive(&mut run);

    let video_frames: Vec<(Option<u64>, bool)> = out
        .lock()
        .unwrap()
        .iter()
        .filter_map(|(pad, ev)| match (*pad, ev) {
            (0, Seen::Frame { pts, key, .. }) => Some((*pts, *key)),
            _ => None,
        })
        .collect();
    assert_eq!(
        video_frames,
        vec![(Some(40 * MS), true)],
        "must skip known false first cue at 0ms and emit unflagged IDR at 40ms"
    );
    let index = pipeline.index(demux).expect("published index");
    assert!(
        index.entries.iter().all(|entry| entry.time_ns != 0),
        "false first cue at 0ms must be removed from published index"
    );
    let _ = run.finish();
}

#[test]
fn three_consecutive_false_cues_in_still_seek_scan_to_unflagged_idr() {
    let sps = [0x67u8, 0x42, 0x00, 0x1E, 0xAB, 0x40, 0x50, 0x1E, 0xD0, 0x80];
    let pps = [0x68u8, 0xCE, 0x38, 0x80];
    let mut avcc = vec![1, 0x42, 0x00, 0x1E, 0xFF, 0xE1];
    avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    avcc.extend_from_slice(&sps);
    avcc.push(1);
    avcc.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    avcc.extend_from_slice(&pps);

    let non_idr = [0u8, 0, 0, 4, 0x41, 0x9A, 0x01, 0x02];
    let idr = [0u8, 0, 0, 4, 0x65, 0x88, 0x84, 0x21];

    let mut writer =
        MatroskaWriter::new(vec![TrackConfig::video(1, "V_MPEG4/ISO/AVC", avcc, 64, 48)]);
    writer.enable_cues();
    let mut file = Vec::new();
    writer.write_header(&mut file).expect("header");
    // Three consecutive false cues at 0, 40, 80 ms followed by a genuine unflagged IDR at 120 ms.
    writer.write_frame(&mut file, 1, 0, &non_idr, true).expect("false cue 0");
    writer.write_frame(&mut file, 1, 40 * MS, &non_idr, true).expect("false cue 40");
    writer.write_frame(&mut file, 1, 80 * MS, &non_idr, true).expect("false cue 80");
    writer.write_frame(&mut file, 1, 120 * MS, &idr, false).expect("unflagged idr 120");
    writer.finalize(&mut file);
    let file = sized(file);

    let clock = MockClock::new();
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let mut pipeline = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
    let out = Arc::new(Mutex::new(Vec::new()));
    let src = pipeline.add(MemSrc {
        file: Arc::from(file.as_slice()),
        out: Arc::clone(&out),
        delay: 0,
        prng: Prng::new(0),
        held: Vec::new(),
    });
    let demux = pipeline
        .add(MkvDemux::with_parsed(Arc::new(parsed(&file))).without_extras().with_held_start());
    pipeline.set_element_pool(src, 1 << 20, 8);
    pipeline.set_element_pool_bytes(demux, 128 << 10, 256, 32 << 20);
    pipeline.link(src.src(OUT), demux.sink(MkvDemux::IN)).expect("src -> demux");
    let added = pipeline.preroll().expect("preroll");
    let sink = pipeline.add(RecSink { pad: 0, out: Arc::clone(&out) });
    pipeline.link(demux.src(added.srcs[0].pad), sink.sink(SinkPad(0))).expect("demux -> sink");

    let mut run = pipeline.step(Arc::clone(&shared)).expect("step");
    let control = pipeline.control();
    let drive = |run: &mut profluens_core::sched::Stepped| {
        for pass_idx in 0u64..10_000 {
            let ready: Vec<usize> = (0..run.groups()).filter(|g| run.ready(*g)).collect();
            if ready.is_empty() {
                return;
            }
            run.pass(ready[pass_idx as usize % ready.len()]).expect("pass");
        }
        panic!("pipeline did not go idle");
    };

    drive(&mut run);
    control.seek(Timestamp(80 * MS), SeekMode::Key).expect("still seek onto third false cue");
    drive(&mut run);

    let video_frames: Vec<(Option<u64>, bool)> = out
        .lock()
        .unwrap()
        .iter()
        .filter_map(|(pad, ev)| match (*pad, ev) {
            (0, Seen::Frame { pts, key, .. }) => Some((*pts, *key)),
            _ => None,
        })
        .collect();
    assert_eq!(
        video_frames,
        vec![(Some(120 * MS), true)],
        "must not accept false 0ms delta when backtrack budget expires, must emit 120ms IDR"
    );
    let index = pipeline.index(demux).expect("published index");
    for bad_pts in [0, 40 * MS, 80 * MS] {
        assert!(
            index.entries.iter().all(|entry| entry.time_ns != bad_pts),
            "false cue {bad_pts} must be unpublished after still fallback"
        );
    }
    let _ = run.finish();
}

/// Linking a video track after start updates the key track so false keyframes are still dropped
/// from the published seek index.
#[test]
fn a_video_linked_after_start_updates_key_track_for_false_keys() {
    const AVCC: [u8; 21] = [
        1, 0x42, 0xC0, 0x1E, 0xFF, 0xE1, 0, 5, 0x67, 0x42, 0xC0, 0x1E, 0xD9, 1, 0, 5, 0x68, 0xCB,
        0x83, 0xCB, 0x20,
    ];
    const OPUS_HEAD: &[u8; 19] = b"OpusHead\x01\x02\x38\x01\x80\xbb\x00\x00\x00\x00\x00";

    let build_unit = |nal_header: u8| {
        let mut unit = vec![0, 0, 0x07, 0xD0, nal_header];
        unit.resize(2004, 0x5A);
        unit
    };
    let build_block = |track: u8, timecode: i16, flags: u8, payload: &[u8]| {
        let mut block = vec![0x80 | track];
        block.extend_from_slice(&timecode.to_be_bytes());
        block.push(flags);
        block.extend_from_slice(payload);
        block
    };

    let mut doc = Vec::new();
    ebml::write_string(&mut doc, id::DOC_TYPE, "matroska");
    let mut file = Vec::new();
    ebml::write_binary(&mut file, id::EBML, &doc);
    ebml::write_id(&mut file, id::SEGMENT);
    ebml::write_unknown_size(&mut file);
    let segment_data_start = file.len() as u64;

    let mut info = Vec::new();
    ebml::write_uint(&mut info, id::TIMESTAMP_SCALE, 1_000_000);
    ebml::write_binary(&mut file, id::INFO, &info);

    let mut tracks = Vec::new();
    let mut audio = Vec::new();
    ebml::write_uint(&mut audio, id::TRACK_NUMBER, 1);
    ebml::write_uint(&mut audio, id::TRACK_TYPE, 2);
    ebml::write_string(&mut audio, id::CODEC_ID, "A_OPUS");
    ebml::write_binary(&mut audio, id::CODEC_PRIVATE, OPUS_HEAD);
    ebml::write_binary(&mut audio, id::AUDIO, &[]);
    ebml::write_binary(&mut tracks, id::TRACK_ENTRY, &audio);

    let mut video = Vec::new();
    ebml::write_uint(&mut video, id::TRACK_NUMBER, 2);
    ebml::write_uint(&mut video, id::TRACK_TYPE, 1);
    ebml::write_string(&mut video, id::CODEC_ID, "V_MPEG4/ISO/AVC");
    ebml::write_binary(&mut video, id::CODEC_PRIVATE, &AVCC);
    let mut size = Vec::new();
    ebml::write_uint(&mut size, id::PIXEL_WIDTH, 64);
    ebml::write_uint(&mut size, id::PIXEL_HEIGHT, 48);
    ebml::write_binary(&mut video, id::VIDEO, &size);
    ebml::write_binary(&mut tracks, id::TRACK_ENTRY, &video);
    ebml::write_binary(&mut file, id::TRACKS, &tracks);

    let mut cluster = Vec::new();
    ebml::write_uint(&mut cluster, id::TIMESTAMP, 0);
    let mut relative = Vec::new();
    for idx in 0..3u64 {
        let ms = idx * 40;
        relative.push(cluster.len() as u64);
        let nal_header = if idx % 2 == 0 { 0x65 } else { 0x41 };
        let video_block = build_block(2, ms as i16, 0x80, &build_unit(nal_header));
        ebml::write_binary(&mut cluster, id::SIMPLE_BLOCK, &video_block);
        let audio_block = build_block(1, ms as i16, 0, &[0xFC, idx as u8]);
        ebml::write_binary(&mut cluster, id::SIMPLE_BLOCK, &audio_block);
    }

    let cluster_at = file.len() as u64;
    ebml::write_binary(&mut file, id::CLUSTER, &cluster);
    let cues_at = file.len() as u64;

    let mut points = Vec::new();
    for idx in 0..3u64 {
        let mut point = Vec::new();
        ebml::write_uint(&mut point, id::CUE_TIME, idx * 40);
        let mut positions = Vec::new();
        ebml::write_uint(&mut positions, id::CUE_TRACK, 2);
        ebml::write_uint(&mut positions, id::CUE_CLUSTER_POSITION, cluster_at - segment_data_start);
        ebml::write_uint(&mut positions, id::CUE_RELATIVE_POSITION, relative[idx as usize]);
        ebml::write_binary(&mut point, id::CUE_TRACK_POSITIONS, &positions);
        ebml::write_binary(&mut points, id::CUE_POINT, &point);
    }
    ebml::write_binary(&mut file, id::CUES, &points);

    struct GatedPushSrc {
        file: Arc<[u8]>,
        release: Arc<std::sync::atomic::AtomicBool>,
        sent: bool,
    }

    impl Element for GatedPushSrc {
        fn desc(&self) -> &'static ElementDesc {
            &SRC
        }

        fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
            if !self.release.load(std::sync::atomic::Ordering::SeqCst) {
                ctx.wake_within(std::time::Duration::ZERO);
                return Ok(Flow::Ok);
            }
            if self.sent {
                return Ok(Flow::Eos);
            }
            let len = self.file.len();
            let Some(mut buf) = ctx.alloc_exact(len) else {
                return Ok(Flow::Ok);
            };
            buf.memory.as_mut_full()[..len].copy_from_slice(&self.file[..]);
            buf.memory.set_len(len);
            self.sent = true;
            ctx.out(OUT).push(buf);
            Ok(Flow::Eos)
        }
    }

    for link_late in [false, true] {
        let head = head_of(&file);
        let mut parsed = Parsed::of(&head).expect("head");
        let seg_info = parse_seek_head(&head).expect("segment");
        parsed.cues = Arc::new(Cues::parse(
            &file[cues_at as usize..],
            seg_info.segment_data_start,
            seg_info.timestamp_scale,
        ));
        parsed.cued_at = Some(cues_at);

        let clock = MockClock::new();
        let shared: Arc<dyn Clock> = Arc::new(clock.clone());
        let mut pipeline = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
        let out = Arc::new(Mutex::new(Vec::new()));
        let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let src = pipeline.add(GatedPushSrc {
            file: Arc::from(file.as_slice()),
            release: Arc::clone(&release),
            sent: false,
        });
        let demux = pipeline.add(MkvDemux::with_parsed(Arc::new(parsed)).without_extras());
        pipeline.set_element_pool(src, 1 << 20, 8);
        pipeline.set_element_pool_bytes(demux, 128 << 10, 256, 32 << 20);
        pipeline.link(src.src(OUT), demux.sink(MkvDemux::IN)).expect("src -> demux");
        let added = pipeline.preroll().expect("preroll");
        let audio_sink = pipeline.add(RecSink { pad: 0, out: Arc::clone(&out) });
        let video_sink = pipeline.add(RecSink { pad: 1, out: Arc::clone(&out) });
        pipeline.link(demux.src(added.srcs[0].pad), audio_sink.sink(SinkPad(0))).expect("audio");
        if !link_late {
            pipeline
                .link(demux.src(added.srcs[1].pad), video_sink.sink(SinkPad(0)))
                .expect("video");
        }

        let mut run = pipeline.step(Arc::clone(&shared)).expect("step");
        for pass_idx in 0usize..10_000 {
            while let Some(message) = pipeline.bus().try_recv() {
                if let BusMessage::Error { error, .. } = message {
                    panic!("bus error {error}");
                }
            }
            if pass_idx == 200 && link_late {
                pipeline
                    .link(demux.src(added.srcs[1].pad), video_sink.sink(SinkPad(0)))
                    .expect("video");
                pipeline.commit().expect("commit");
            }
            if pass_idx == 400 {
                release.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            let ready: Vec<usize> = (0..run.groups()).filter(|group| run.ready(*group)).collect();
            if ready.is_empty() {
                match run.next_deadline() {
                    Some(at) if at > clock.now() => clock.advance(Timestamp(at.0 - clock.now().0)),
                    Some(_) => {}
                    None if pass_idx > 400 => break,
                    None => {}
                }
                continue;
            }
            run.pass(ready[pass_idx % ready.len()]).expect("pass");
        }
        let _ = run.finish();
        let index = pipeline.index(demux).expect("index");
        let times: Vec<u64> = index.entries.iter().map(|entry| entry.time_ns).collect();
        let frames: Vec<(Option<u64>, bool)> = out
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(pad, event)| match (*pad, event) {
                (1, Seen::Frame { pts, key, .. }) => Some((*pts, *key)),
                _ => None,
            })
            .collect();
        assert_eq!(
            frames,
            [(Some(0), true), (Some(40 * MS), false), (Some(80 * MS), true)],
            "link_late={link_late}"
        );
        assert_eq!(times, [0, 80 * MS], "link_late={link_late}");
    }
}

/// 8-bit FLAC (`sample = s8`) negotiates with MkvMux and remuxes cleanly.
#[test]
fn eight_bit_flac_negotiates_with_mkv_mux() {
    use profluens_containers::mkv::MkvMux;

    let mut streaminfo = [0u8; 34];
    streaminfo[0..2].copy_from_slice(&4096u16.to_be_bytes());
    streaminfo[2..4].copy_from_slice(&4096u16.to_be_bytes());
    let (rate, channels, bits) = (44_100u32, 2u32, 8u32);
    streaminfo[10] = (rate >> 12) as u8;
    streaminfo[11] = (rate >> 4) as u8;
    streaminfo[12] = (((rate & 0x0F) << 4) | ((channels - 1) << 1) | ((bits - 1) >> 4)) as u8;
    streaminfo[13] = (((bits - 1) & 0x0F) << 4) as u8;

    let mut head = b"fLaC".to_vec();
    head.extend_from_slice(&[0x80, 0, 0, 34]);
    head.extend_from_slice(&streaminfo);

    let mut writer =
        MatroskaWriter::new(vec![TrackConfig::audio(1, "A_FLAC", head, 44_100.0, 2, 8)]);
    let mut file = Vec::new();
    writer.write_header(&mut file).expect("FLAC header");
    writer.write_frame(&mut file, 1, 0, &[0xFF, 0xF8, 0x00, 0x00], true).expect("FLAC frame");
    writer.finalize(&mut file);
    let file = sized(file);

    let clock = MockClock::new();
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let mut pipeline = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
    let out = Arc::new(Mutex::new(Vec::new()));

    let src = pipeline.add(PushAllSrc { file: file.clone(), pos: 0 });
    let demux = pipeline.add(MkvDemux::with_parsed(Arc::new(parsed(&file))).without_extras());
    pipeline.link(src.src(OUT), demux.sink(MkvDemux::IN)).expect("src -> demux");
    let added = pipeline.preroll().expect("preroll");
    assert_eq!(added.srcs.len(), 1);

    let mux = pipeline.add(MkvMux::from_caps());
    let sink = pipeline.add(RecSink { pad: 0, out: Arc::clone(&out) });
    pipeline.link(demux.src(added.srcs[0].pad), mux.sink(MkvMux::IN)).expect("demux -> mux");
    pipeline.link(mux.src(MkvMux::OUT), sink.sink(SinkPad(0))).expect("mux -> sink");

    let mut run = pipeline.step(Arc::clone(&shared)).expect("step");
    for pass_idx in 0..1_000u64 {
        while let Some(message) = pipeline.bus().try_recv() {
            if let BusMessage::Error { error, .. } = message {
                panic!("bus error {error}");
            }
        }
        let ready: Vec<usize> = (0..run.groups()).filter(|group| run.ready(*group)).collect();
        if ready.is_empty() {
            match run.next_deadline() {
                Some(at) if at > clock.now() => clock.advance(Timestamp(at.0 - clock.now().0)),
                Some(_) => {}
                None => break,
            }
            continue;
        }
        run.pass(ready[pass_idx as usize % ready.len()]).expect("pass");
    }
    let _ = run.finish();

    let seen = out.lock().unwrap();
    assert!(seen.iter().any(|(pad, event)| *pad == 0 && matches!(event, Seen::Frame { .. })));
}

/// A first frame at PTS 0 sets `read_to` so a long gap to the second frame does not shift
/// `restart_ns` and delay ending a silent track.
#[test]
fn unread_audio_track_ends_after_gap_from_zero() {
    const OPUS_HEAD: &[u8; 19] = b"OpusHead\x01\x02\x38\x01\x80\xbb\x00\x00\x00\x00\x00";
    let mut writer = MatroskaWriter::new(vec![
        TrackConfig::audio(1, "A_OPUS", OPUS_HEAD.to_vec(), 48_000.0, 2, 0),
        TrackConfig::audio(2, "A_OPUS", OPUS_HEAD.to_vec(), 48_000.0, 2, 0),
    ]);
    writer.set_duration_ns(200 * S);
    let mut file = Vec::new();
    writer.write_header(&mut file).expect("header");
    let packet = [0xFC, 0];
    writer.write_frame(&mut file, 1, 0, &packet, true).expect("track 1 at 0");
    writer.write_frame(&mut file, 1, 120 * S, &packet, true).expect("track 1 at 120 s");
    writer.write_frame(&mut file, 2, 180 * S, &packet, true).expect("track 2 at 180 s");
    writer.finalize(&mut file);
    let file = sized(file);

    let ran = play(&file, &|_| true, None, &|_| false);
    assert!(ran.after_flush(0).iter().any(|(pts, _)| *pts == 120 * S));
    assert!(!ran.after_flush(1).iter().any(|(pts, _)| *pts == 180 * S));
}
