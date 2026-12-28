//! Seeks to ahead of the first picture of a film whose video starts behind its sound and text.
#![cfg(all(feature = "mkv_demux", feature = "mp4_demux"))]
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // test fixtures and rig

use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use profluens_containers::mkv::MkvDemux;
use profluens_containers::mp4::Mp4Demux;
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
use profluens_core::id::{ElementId, SinkPad, SrcPad};
use profluens_core::log::DebugSpec;
use profluens_core::pipeline::{Index, Pipeline, SeekMode, SeekPlan};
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

/// The bytes read since the last step, as first and past the last.
type Read = Arc<Mutex<Vec<(u64, u64)>>>;

/// Serves the ranges asked, or pushes the file where `pushed` or none are wanted.
struct MemSrc {
    file: Arc<[u8]>,
    read: Read,
    pushed: bool,
    at: usize,
}

impl Element for MemSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        if !self.pushed {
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
            let len = buf.memory.capacity().min(self.file.len() - self.at);
            buf.memory.as_mut_full()[..len].copy_from_slice(&self.file[self.at..self.at + len]);
            buf.memory.set_len(len);
            ctx.out(OUT).push(buf);
            self.read.lock().unwrap().push((self.at as u64, (self.at + len) as u64));
            self.at += len;
            return Ok(Flow::Ok);
        }
        while let Some(Ask { offset, len, tag, mut buf }) = ctx.next_ask(OUT) {
            let from = (offset as usize).min(self.file.len());
            let to = (from + len as usize).min(self.file.len());
            self.read.lock().unwrap().push((from as u64, to as u64));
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

#[derive(Default)]
struct Rec {
    flushes: usize,
    /// The stamps in ms since the last flush, a frame without one is left out.
    frames: Vec<u64>,
}

type Seen = Arc<Mutex<Rec>>;

struct RecSink(Seen);

impl Element for RecSink {
    fn desc(&self) -> &'static ElementDesc {
        &SINK
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(buf) = inputs.pop() {
            if let (false, Some(pts)) = (buf.flags.contains(BufferFlags::HEADER), buf.pts.nanos()) {
                self.0.lock().unwrap().frames.push(pts / MS);
            }
        }
        Ok(Flow::Ok)
    }

    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if matches!(event, Event::FlushStart) {
            let mut rec = self.0.lock().unwrap();
            rec.flushes += 1;
            rec.frames.clear();
        }
        Ok(())
    }
}

const VIDEO: usize = 0;
const SOUND: usize = 1;
const TEXT: usize = 2;

/// What a run does next, once it did the one before.
#[derive(Clone, Copy)]
enum Do {
    /// Plays until so many frames of a stream came since the last seek.
    Till(usize, usize),
    Seek(u64, SeekMode),
    /// Switches a stream on at so many ms with the restart the index names.
    On(usize, u64),
    End,
}

#[derive(Debug)]
struct Ran {
    seen: [Vec<u64>; 3],
    read: Vec<(u64, u64)>,
    index: Arc<Index>,
}

impl Ran {
    /// The first stamp of each stream.
    fn firsts(&self) -> [Option<u64>; 3] {
        self.seen.each_ref().map(|seen| seen.first().copied())
    }

    /// The first byte read and how many since the last seek or switch.
    fn reads(&self) -> (u64, u64) {
        let first = self.read.iter().map(|read| read.0).min().unwrap_or(0);
        (first, self.read.iter().map(|read| read.1 - read.0).sum())
    }
}

struct Film {
    file: Vec<u8>,
    demux: fn(&[u8]) -> Box<dyn Element>,
}

impl Film {
    fn play(&self, pushed: bool, streams: &[usize], steps: &[Do]) -> Ran {
        let clock = MockClock::new();
        let shared: Arc<dyn Clock> = Arc::new(clock.clone());
        let mut pipeline = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
        pipeline.set_select_all(false);
        let read = Read::default();
        let file = Arc::from(&self.file[..]);
        let src = pipeline.add(MemSrc { file, read: Arc::clone(&read), pushed, at: 0 });
        let demux = pipeline.add_boxed((self.demux)(&self.file));
        pipeline.set_element_pool(src, 1 << 10, 8);
        pipeline.set_element_pool_bytes(demux, 16 << 10, 64, 64 << 10);
        pipeline.link(src.src(OUT), demux.sink(SinkPad(0))).unwrap();
        pipeline.preroll().unwrap();
        let seen = <[Seen; 3]>::default();
        streams.iter().for_each(|stream| link(&mut pipeline, demux, *stream, &seen));
        let mut run = pipeline.step(shared).unwrap();
        let mut seeks = 0;
        for step in steps {
            match *step {
                Do::Till(stream, count) => {
                    drive(&mut run, &clock, &|| {
                        let rec = seen[stream].lock().unwrap();
                        rec.flushes == seeks && rec.frames.len() >= count
                    });
                }
                Do::End => drive(&mut run, &clock, &|| false),
                Do::Seek(ms, mode) => {
                    read.lock().unwrap().clear();
                    let plan = pipeline.control().seek(Timestamp(ms * MS), mode);
                    match plan.unwrap() {
                        SeekPlan::Seek { .. } => seeks += 1,
                        plan => assert!(matches!(plan, SeekPlan::Skip { .. }), "{plan:?}"),
                    }
                }
                Do::On(stream, ms) => {
                    let at = Timestamp(ms * MS);
                    let index = pipeline.index(demux).unwrap();
                    let (byte, from) = index.restart_for(stream as u32, at).unwrap();
                    read.lock().unwrap().clear();
                    link(&mut pipeline, demux, stream, &seen);
                    pipeline.commit_at(at, &[(src, byte, from), (demux, byte, from)]).unwrap();
                }
            }
        }
        let index = pipeline.index(demux).unwrap();
        let _ = run.finish();
        let seen = seen.map(|frames| std::mem::take(&mut frames.lock().unwrap().frames));
        let read = std::mem::take(&mut *read.lock().unwrap());
        Ran { seen, read, index }
    }

    /// Every stream to the end behind an exact seek back to `ms`.
    fn sought(&self, pushed: bool, ms: u64) -> Ran {
        let exact = |ms: u64| Do::Seek(ms, SeekMode::Accurate);
        let steps = [Do::Till(VIDEO, 40), exact(3_500), Do::Till(VIDEO, 10), exact(ms), Do::End];
        self.play(pushed, &[VIDEO, SOUND, TEXT], &steps)
    }

    /// Every stream from the start, without a seek.
    fn opened(&self) -> Ran {
        self.play(false, &[VIDEO, SOUND, TEXT], &[Do::End])
    }
}

fn link(pipeline: &mut Pipeline, demux: ElementId, stream: usize, seen: &[Seen; 3]) {
    let pad = pipeline.select(demux, stream as u32).unwrap();
    let sink = pipeline.add(RecSink(Arc::clone(&seen[stream])));
    pipeline.link(demux.src(pad), sink.sink(SinkPad(0))).unwrap();
}

/// Runs until `over` or the end.
fn drive(run: &mut Stepped, clock: &MockClock, over: &dyn Fn() -> bool) {
    for _ in 0..5_000_000u64 {
        if over() {
            return;
        }
        run.service();
        let Some(group) = (0..run.groups()).rev().find(|group| run.ready(*group)) else {
            let Some(to) = run.next_deadline() else { return };
            clock.advance(Timestamp(to.0.saturating_sub(clock.now().0).max(1)));
            continue;
        };
        run.pass(group).expect("a pass");
    }
    panic!("the run did not end");
}

/// What ffmpeg makes of 3 s of pictures at 25 a second, a keyframe each, `late.0` ms behind the
/// start, sound `late.1` ms behind it to a second past the last picture and captions at 0, 1 and
/// 4 s, None without ffmpeg.
fn made(name: &str, late: (u64, u64), args: &[&str]) -> Option<Vec<u8>> {
    static MADE: AtomicU64 = AtomicU64::new(0);
    let own = format!("{}_{}", std::process::id(), MADE.fetch_add(1, Ordering::Relaxed));
    let dir = std::env::temp_dir().join(format!("pf_late_picture_{own}"));
    std::fs::create_dir_all(&dir).ok()?;
    let cue = |at: u64| format!("{at}\n00:00:0{at},000 --> 00:00:0{at},900\ncue {at}\n\n");
    std::fs::write(dir.join("text.srt"), [0, 1, 4].map(cue).concat()).ok()?;
    let sound = format!("sine=d={}:r=48000", 4 + (late.0 - late.1.min(late.0)) / 1_000);
    let offsets = [late.0, late.1].map(|ms| format!("{}", ms as f64 / 1_000.0));
    let ok = Command::new("ffmpeg")
        .env_remove("LD_LIBRARY_PATH")
        .current_dir(&dir)
        .args(["-v", "error", "-y", "-itsoffset", &offsets[0]])
        .args(["-f", "lavfi", "-i", "testsrc2=d=3:s=160x96:r=25"])
        .args(["-itsoffset", &offsets[1], "-f", "lavfi", "-i", &sound])
        .args(["-i", "text.srt", "-map", "0:v", "-map", "1:a", "-map", "2:s"])
        .args(["-c:v", "libx264", "-g", "25", "-bf", "0"])
        .args(args)
        .arg(name)
        .status()
        .is_ok_and(|status| status.success());
    let file = ok.then(|| std::fs::read(dir.join(name)).ok()).flatten();
    let _ = std::fs::remove_dir_all(&dir);
    if file.is_none() {
        eprintln!("ffmpeg could not make {name}, skipped");
    }
    file
}

const MP4: [&str; 4] = ["-c:a", "aac", "-c:s", "mov_text"];

fn mp4(late: (u64, u64), more: &[&str]) -> Option<Film> {
    let file = made("film.mp4", late, &[&MP4[..], more].concat())?;
    Some(Film { file, demux: |file| Box::new(Mp4Demux::new(file.to_vec())) })
}

/// Fragments of half a second, the first four of sound and text alone. ffmpeg states the first
/// picture at 0 where the `moov` is written ahead of it, it is put back to 2 s.
fn fragmented() -> Option<Film> {
    let mut film = mp4(
        (2_000, 0),
        &[
            &["-c:a", "flac", "-frame_size", "4608", "-strict", "-2"][..],
            &["-frag_duration", "500000"],
            &["-movflags", "empty_moov+default_base_moof+frag_discont"],
        ]
        .concat(),
    )?;
    let of_video = [&b"tfhd"[..], &[0, 2, 0, 0x38, 0, 0, 0, 1]].concat();
    let traf = film.file.windows(12).position(|word| word == of_video).expect("a video traf");
    let tfdt = traf + film.file[traf..].windows(4).position(|word| word == b"tfdt").unwrap();
    let time = tfdt + 8..tfdt + 16;
    assert_eq!(film.file[time.clone()], [0; 8]);
    film.file[time].copy_from_slice(&(2 * 12_800u64).to_be_bytes());
    Some(film)
}

fn mkv(late: (u64, u64), more: &[&str]) -> Option<Film> {
    let file = made("film.mkv", late, &[&["-c:a", "ac3", "-c:s", "srt"], more].concat())?;
    Some(Film {
        file,
        demux: |file| {
            let cluster = file.windows(4).position(|id| id == [0x1F, 0x43, 0xB6, 0x75]);
            Box::new(MkvDemux::new(file[..cluster.unwrap()].to_vec()))
        },
    })
}

/// The film plays from the start as without a seek, and from a second on the frames up there.
fn plays_from_its_target(film: &Film, second: [Option<u64>; 3]) {
    let opened = film.opened();
    assert_eq!(opened.firsts(), [Some(2_000), Some(0), Some(0)]);
    for pushed in [false, true] {
        assert_eq!(film.sought(pushed, 0).seen, opened.seen, "pushed {pushed}");
    }
    let ran = film.sought(false, 1_000);
    assert_eq!(ran.firsts(), second);
    assert_eq!(ran.seen[VIDEO], opened.seen[VIDEO]);
    let from = opened.seen[SOUND].iter().position(|at| Some(*at) == second[SOUND]).unwrap();
    assert_eq!(ran.seen[SOUND], opened.seen[SOUND][from..]);
}

#[test]
fn an_mp4_plays_its_sound_and_text_from_a_seek_ahead_of_the_first_picture() {
    let Some(film) = mp4((2_000, 0), &[]) else { return };
    plays_from_its_target(&film, [Some(2_000), Some(960), Some(1_000)]);
    let ran = film.sought(true, 1_000);
    assert_eq!(ran.firsts(), [Some(2_000), Some(960), Some(1_000)]);
    let sound = ran.index.lead[1];
    assert_eq!((sound.0, ran.reads().0), (1_000 * MS, sound.1), "pushed from the sound there");
}

#[test]
fn an_mp4_in_fragments_plays_its_sound_and_text_from_a_seek_ahead_of_the_first_picture() {
    let Some(film) = fragmented() else { return };
    plays_from_its_target(&film, [Some(2_000), Some(960), Some(0)]);
}

#[test]
fn a_matroska_plays_its_sound_and_text_from_a_seek_ahead_of_the_first_picture() {
    let Some(film) = mkv((2_000, 0), &[]) else { return };
    plays_from_its_target(&film, [Some(2_000), Some(992), Some(0)]);
}

#[test]
fn a_seek_to_the_start_of_a_film_whose_picture_comes_80_ms_late_loses_no_sound() {
    for film in [mp4((80, 0), &[]), mkv((80, 0), &[])] {
        let Some(film) = film else { return };
        let opened = film.opened();
        assert_eq!(opened.firsts(), [Some(80), Some(0), Some(0)]);
        assert_eq!(film.sought(false, 0).seen, opened.seen);
    }
}

#[test]
fn a_seek_to_the_start_plays_whole_a_film_whose_sound_starts_late_too() {
    // the first packet of the aac is priming, up to 22 ms ahead
    for late in [(2_000, 1_000), (1_000, 2_000)] {
        for (film, priming) in [(mp4(late, &[]), 22), (mkv(late, &[]), 0)] {
            let Some(film) = film else { return };
            let opened = film.opened();
            assert_eq!(opened.firsts(), [Some(late.0), Some(late.1 - priming), Some(0)]);
            assert_eq!(film.sought(false, 0).seen, opened.seen);
        }
    }
}

#[test]
fn a_seek_to_the_first_picture_reads_from_it_as_before() {
    for (film, sound) in [(mp4((2_000, 0), &[]), 1_962), (mkv((2_000, 0), &[]), 1_984)] {
        let Some(film) = film else { return };
        let ran = film.sought(false, 2_000);
        assert_eq!(ran.firsts(), [Some(2_000), Some(sound), Some(4_000)]);
        assert_eq!(ran.reads().0, ran.index.entries[0].restart);
    }
}

#[test]
fn a_seek_to_a_key_ahead_of_the_first_picture_lands_on_it() {
    for (film, sound) in [(mp4((2_000, 0), &[]), 1_962), (mkv((2_000, 0), &[]), 1_984)] {
        let Some(film) = film else { return };
        let to = |mode| [Do::Till(VIDEO, 40), Do::Seek(0, mode), Do::End];
        let snapped = film.play(false, &[VIDEO, SOUND], &to(SeekMode::Keyframe));
        assert_eq!(snapped.firsts(), [Some(2_000), Some(sound), None]);
        let still = film.play(false, &[VIDEO, SOUND], &to(SeekMode::Key));
        assert_eq!(still.seen, [vec![2_000], vec![], vec![]]);
        assert_eq!(still.reads().0, still.index.entries[0].byte);
    }
}

#[test]
fn a_seek_minutes_ahead_of_the_first_picture_of_an_mp4_reads_only_the_sound_from_its_target() {
    let Some(film) = mp4((300_000, 0), &[]) else { return };
    let ran = film.sought(false, 290_000);
    assert_eq!(ran.firsts(), [Some(300_000), Some(289_962), None]);
    assert_eq!(ran.index.lead.len(), 256, "a place each 1.17 s");
    assert!(ran.reads().0 >= ran.index.lead[247].1, "{:?}", ran.reads());
}

#[test]
fn a_track_that_joins_ahead_of_the_first_picture_starts_where_it_joins() {
    // the walk of a Matroska from its start puts out the captions on the way
    let films = [(mp4((2_000, 0), &[]), 960, 1_000), (mkv((2_000, 0), &[]), 992, 0)];
    for (film, sound, text) in films {
        let Some(film) = film else { return };
        let opened = film.opened();
        for (stream, first) in [(SOUND, sound), (TEXT, text)] {
            let steps = [Do::Till(VIDEO, 5), Do::On(stream, 1_000), Do::End];
            let ran = film.play(false, &[VIDEO], &steps);
            assert_eq!(ran.seen[VIDEO], opened.seen[VIDEO]);
            let from = opened.seen[stream].iter().position(|at| *at == first).unwrap();
            assert_eq!(ran.seen[stream], opened.seen[stream][from..]);
        }
    }
}

#[test]
fn a_video_that_joins_ahead_of_its_first_picture_leaves_no_hole_in_the_sound() {
    for film in [mp4((2_000, 0), &[]), mkv((2_000, 0), &[])] {
        let Some(film) = film else { return };
        let opened = film.opened();
        for pushed in [false, true] {
            // the seek away and back leaves an index of the keyframes in both
            let away = [Do::Till(SOUND, 150), Do::Seek(3_000, SeekMode::Accurate)];
            let back = [Do::Till(SOUND, 5), Do::Seek(0, SeekMode::Accurate), Do::Till(SOUND, 10)];
            let steps = [&away[..], &back, &[Do::On(VIDEO, 300), Do::End]].concat();
            let ran = film.play(pushed, &[SOUND], &steps);
            assert_eq!(ran.seen[SOUND], opened.seen[SOUND], "pushed {pushed}");
            assert_eq!(ran.seen[VIDEO], opened.seen[VIDEO], "pushed {pushed}");
        }
    }
}

#[cfg(feature = "flv_demux")]
#[test]
fn an_flv_plays_its_sound_from_a_seek_ahead_of_the_first_picture() {
    let args = ["-sn", "-c:a", "aac", "-flvflags", "add_keyframe_index"];
    let Some(file) = made("film.flv", (2_000, 0), &args) else { return };
    let demux =
        |file: &[u8]| Box::new(profluens_containers::flv::FlvDemux::new(file.to_vec())) as _;
    sounds_from_the_start(&Film { file, demux });
}

#[cfg(feature = "ts_demux")]
#[test]
fn a_transport_stream_plays_its_sound_from_a_seek_ahead_of_the_first_picture() {
    let args = ["-sn", "-c:a", "mp2"];
    let Some(file) = made("film.ts", (2_000, 0), &args) else { return };
    let demux = |file: &[u8]| {
        let demux = profluens_containers::tsdemux::TsDemux::new(file.to_vec());
        Box::new(demux.with_len(file.len() as u64).with_duration(6_000 * MS)) as _
    };
    sounds_from_the_start(&Film { file, demux });
}

#[cfg(feature = "ps_demux")]
#[test]
fn a_program_stream_plays_its_sound_from_a_seek_ahead_of_the_first_picture() {
    let args = ["-sn", "-c:v", "mpeg2video", "-c:a", "mp2", "-fps_mode", "passthrough"];
    let Some(file) = made("film.vob", (2_000, 0), &args) else { return };
    let demux = |file: &[u8]| {
        let demux = profluens_containers::ps::PsDemux::new(file.to_vec());
        Box::new(demux.with_duration(file.len() as u64, 6_000 * MS)) as _
    };
    sounds_from_the_start(&Film { file, demux });
}

/// Two seeks to the start, the first publishes the pictures read.
#[cfg(any(feature = "flv_demux", feature = "ps_demux", feature = "ts_demux"))]
fn sounds_from_the_start(film: &Film) {
    let opened = film.play(true, &[VIDEO, SOUND], &[Do::End]);
    assert_eq!(opened.seen[SOUND][0], 0);
    let start = Do::Seek(0, SeekMode::Accurate);
    let steps = [Do::Till(VIDEO, 40), start, Do::Till(VIDEO, 40), start, Do::End];
    for pushed in [false, true] {
        let ran = film.play(pushed, &[VIDEO, SOUND], &steps);
        assert_eq!(ran.seen, opened.seen, "pushed {pushed}");
    }
}

/// A film ffmpeg stored in chunks of a second, `join` switched on behind a seek while `base` plays.
/// The runs that lose units, `(pushed, ms, of base, of join)`.
fn holes_of_chunked(base: usize, join: usize) -> Vec<(bool, u64, usize, usize)> {
    let mut bad = Vec::new();
    let Some(film) = mp4((0, 0), &["-g", "13", "-chunk_duration", "1000000"]) else { return bad };
    for (pushed, ms) in [(false, 1_100), (false, 2_100), (true, 1_100), (true, 2_100)] {
        let away = [Do::Till(base, 40), Do::Seek(ms, SeekMode::Accurate)];
        let alone = film.play(pushed, &[base], &[&away[..], &[Do::End]].concat());
        let both = film.play(pushed, &[base, join], &[&away[..], &[Do::End]].concat());
        let ran = film.play(pushed, &[base], &[&away[..], &[Do::On(join, ms), Do::End]].concat());
        let lost = |stream: usize, due: &[u64], from: u64| {
            due.iter().filter(|at| **at >= from && !ran.seen[stream].contains(at)).count()
        };
        let lost = (lost(base, &alone.seen[base], 0), lost(join, &both.seen[join], ms));
        if lost != (0, 0) {
            bad.push((pushed, ms, lost.0, lost.1));
        }
    }
    bad
}

#[test]
fn sound_that_joins_a_chunked_mp4_starts_where_it_joins() {
    assert_eq!(holes_of_chunked(VIDEO, SOUND), [], "pushed, ms, pictures lost, sound lost");
}

#[test]
fn pictures_that_join_a_chunked_mp4_leave_its_sound_no_hole() {
    assert_eq!(holes_of_chunked(SOUND, VIDEO), [], "pushed, ms, sound lost, pictures lost");
}

/// Text that joins a pushed mp4 with all sound stored ahead of the pictures and a caption up from
/// the GOP before. The sound that plays loses nothing, as beside a joining video.
#[cfg(feature = "mp4_mux")]
#[test]
fn text_that_joins_an_mp4_with_its_sound_stored_ahead_leaves_the_sound_no_hole() {
    let film = Film { file: sound_ahead(20), demux: |file| Box::new(Mp4Demux::new(file.to_vec())) };
    let away = [Do::Till(SOUND, 40), Do::Seek(12_500, SeekMode::Accurate)];
    for base in [&[SOUND][..], &[VIDEO, SOUND]] {
        let alone = film.play(true, base, &[&away[..], &[Do::End]].concat());
        for join in [VIDEO, TEXT].into_iter().filter(|join| !base.contains(join)) {
            let steps = [&away[..], &[Do::On(join, 12_500), Do::End]].concat();
            let ran = film.play(true, base, &steps);
            let due = alone.seen[SOUND].iter();
            let lost = due.filter(|at| !ran.seen[SOUND].contains(at)).count();
            assert_eq!(lost, 0, "{base:?} with {join}, of {}", alone.seen[SOUND].len());
        }
    }
}

/// Every AAC frame, then a second of pictures and the caption that starts in it in turn. A key
/// each 2 s, a caption of 5 s each 5 s.
#[cfg(feature = "mp4_mux")]
fn sound_ahead(seconds: i64) -> Vec<u8> {
    use profluens_containers::mp4::writer::{self, Entry, Table, TrackMoov};
    const AVCC: [u8; 39] = [
        0x01, 0x42, 0xC0, 0x0A, 0xFF, 0xE1, 0x00, 0x17, 0x67, 0x42, 0xC0, 0x0A, 0xD9, 0x02, 0x0D,
        0xB0, 0x11, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00, 0x1E, 0x0F, 0x12, 0x26,
        0x48, 0x01, 0x00, 0x05, 0x68, 0xCB, 0x83, 0xCB, 0x20,
    ];
    let text = writer::video_head(3, Entry::Tx3g, 0, 0);
    let heads = [
        writer::video_head(1, Entry::Avc(AVCC.to_vec()), 128, 96),
        writer::audio_head(2, Entry::Aac(vec![0x11, 0x90]), 48_000, 2),
        writer::TrackHead { handler: writer::Handler::Text, timescale: 1000, ..text },
    ];
    let mut tables = [1, 2, 3].map(|track| Table::new(track).unwrap());
    let mut file = Vec::new();
    writer::ftyp(&mut file, false);
    let patch = writer::mdat_head(&mut file);
    let mut order: Vec<(usize, i64)> = (0..seconds * 48_000 / 1024).map(|n| (SOUND, n)).collect();
    for second in 0..seconds {
        order.extend((second * 25..(second + 1) * 25).map(|n| (VIDEO, n)));
        order.extend((second % 5 == 0).then_some((TEXT, second / 5)));
    }
    for (track, n) in order {
        let (size, pts, hint, sync) = match track {
            VIDEO => (300, n * 3_600, 3_600, n % 50 == 0),
            SOUND => (100, n * 1024, 1024, true),
            _ => (7, n * 5_000, 5_000, true),
        };
        let row = writer::Sample { size, pts, hint, sync };
        tables[track].push(track as u32 + 1, row, Some(file.len() as u64)).unwrap();
        let from = file.len();
        file.resize(from + size as usize, 0x21);
        match track {
            VIDEO => {
                file[from..from + 4].copy_from_slice(&(size - 4).to_be_bytes());
                file[from + 4] = if sync { 0x65 } else { 0x41 };
            }
            TEXT => file[from..from + 2].copy_from_slice(&5u16.to_be_bytes()),
            _ => {}
        }
    }
    let len = file.len() as u64 - (patch as u64 - 8);
    file[patch..patch + 8].copy_from_slice(&len.to_be_bytes());
    let mut dts: Vec<Vec<i64>> = tables.iter().map(|table| vec![0; table.len()]).collect();
    let mut edits = Vec::new();
    for ((head, table), dts) in heads.iter().zip(&tables).zip(dts.iter_mut()) {
        let (pts, hints) = (&table.pts, &table.hints);
        writer::decode_times(head.handler, head.timescale, pts, hints, None, None, dts);
        edits.push(writer::progressive_edit(head, table, dts, 0, 0));
    }
    let tracks: Vec<TrackMoov<'_>> = (0..3)
        .map(|track| TrackMoov {
            head: &heads[track],
            edit: edits[track].0,
            table: Some(&tables[track]),
            dts: &dts[track],
            media_duration: edits[track].1,
        })
        .collect();
    writer::moov(&mut file, &tracks, false);
    file
}

/// A pushed mp4 in fragments of a GOP, its index still growing. A video joins where the last
/// entry is the one before it, the caption that plays from the fragment before still shows.
#[test]
fn a_video_that_joins_a_pushed_mp4_in_fragments_leaves_the_text_its_caption() {
    let args = ["-g", "13", "-movflags", "frag_keyframe+empty_moov"];
    let Some(film) = mp4((0, 0), &args) else { return };
    let away = [Do::Till(SOUND, 60), Do::Seek(1_100, SeekMode::Accurate)];
    let base = [SOUND, TEXT];
    let alone = film.play(true, &base, &[&away[..], &[Do::End]].concat());
    let ran = film.play(true, &base, &[&away[..], &[Do::On(VIDEO, 1_100), Do::End]].concat());
    assert_eq!(ran.seen[TEXT], alone.seen[TEXT]);
    assert_eq!(ran.seen[SOUND], alone.seen[SOUND]);
}
