//! A track moved with a restart after a Key seek, a decoder behind the pictures.
#![cfg(all(feature = "mkv_demux", feature = "mkv_mux"))]
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]
use std::sync::{Arc, Mutex};

use profluens_containers::mkv::ebml::id;
use profluens_containers::mkv::{Cues, MatroskaWriter, MkvDemux, TrackConfig, parse_seek_head};
use profluens_containers::mp4::Mp4Reader;
use profluens_core::batch::Inputs;
use profluens_core::buffer::BufferFlags;
use profluens_core::bus::BusMessage;
use profluens_core::clock::{Clock, MockClock};
use profluens_core::ctx::Ctx;
use profluens_core::element::*;
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::format::OfferDesc;
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::log::DebugSpec;
use profluens_core::pipeline::{Pipeline, SeekMode, Serves};
use profluens_core::pull::Ask;
use profluens_core::sched::Stepped;
use profluens_core::time::Timestamp;
use profluens_core::topology::Leave;
use profluens_libav::LibavH264Dec;

const MS: u64 = 1_000_000;
static BYTES: [OfferDesc; 1] = [OfferDesc::any("bytes")];
static ANY: [OfferDesc; 1] = [OfferDesc::wildcard()];
static OUT: [PadDesc; 1] = [PadDesc { name: "src", offers: &BYTES }];
static AOUT: [PadDesc; 1] = [PadDesc { name: "src", offers: &ANY }];
static IN: [PadDesc; 1] = [PadDesc { name: "sink", offers: &ANY }];
const fn desc(
    name: &'static str,
    sinks: &'static [PadDesc],
    srcs: &'static [PadDesc],
) -> ElementDesc {
    let inputs = if sinks.is_empty() { InputPolicy::None } else { InputPolicy::Any };
    ElementDesc {
        name,
        sinks,
        srcs,
        props: &[],
        sched: SchedHint::Active,
        inputs,
        latency: LatencyDesc::NONE,
        make_default: None,
        io: false,
        couplings: &[],
    }
}
static SRC: ElementDesc = desc("src", &[], &OUT);
static REC: ElementDesc = desc("rec", &IN, &[]);
const _: &[PadDesc; 1] = &AOUT;

struct Src {
    data: Arc<Vec<u8>>,
    pulled: bool,
    at: usize,
}
impl Element for Src {
    fn desc(&self) -> &'static ElementDesc {
        &SRC
    }
    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        if self.pulled {
            ctx.offer_ranges(SrcPad(0));
        }
        ctx.publish_serves(Serves::FILE);
        Ok(())
    }
    fn process(&mut self, ctx: &mut Ctx, _: Inputs<'_>) -> Result<Flow, Error> {
        if self.pulled {
            while let Some(Ask { offset, len, tag, mut buf }) = ctx.next_ask(SrcPad(0)) {
                let from = (offset as usize).min(self.data.len());
                let to = (from + len as usize).min(self.data.len());
                buf.memory.as_mut_full()[..to - from].copy_from_slice(&self.data[from..to]);
                buf.memory.set_len(to - from);
                ctx.serve(SrcPad(0), tag, buf);
            }
            return Ok(if ctx.asks_over(SrcPad(0)) { Flow::Eos } else { Flow::Ok });
        }
        if self.at >= self.data.len() {
            return Ok(Flow::Eos);
        }
        let Some(mut b) = ctx.try_alloc() else { return Ok(Flow::Ok) };
        let n = b.memory.capacity().min(512).min(self.data.len() - self.at);
        b.memory.as_mut_full()[..n].copy_from_slice(&self.data[self.at..self.at + n]);
        b.memory.set_len(n);
        ctx.out(SrcPad(0)).push(b);
        self.at += n;
        Ok(Flow::Ok)
    }
    fn event(&mut self, ctx: &mut Ctx, e: &Event) -> Result<(), Error> {
        if matches!(e, Event::FlushStart) {
            self.at = ctx.seek_target().map_or(0, |t| t.to_byte as usize);
        }
        Ok(())
    }
}

#[derive(Default)]
struct Got {
    rows: Vec<(u64, u64)>,
    still: Vec<bool>,
}
struct Rec(Arc<Mutex<Got>>);
impl Element for Rec {
    fn desc(&self) -> &'static ElementDesc {
        &REC
    }
    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let mut g = self.0.lock().unwrap();
        while let Some(b) = inputs.pop() {
            if b.flags.contains(BufferFlags::HEADER) {
                continue;
            }
            let hash = b.memory.data().iter().fold(0xcbf29ce484222325u64, |h, b| {
                (h ^ u64::from(*b)).wrapping_mul(0x100000001b3)
            });
            g.rows.push((b.pts.0 / MS, hash));
            g.still.push(ctx.still());
        }
        Ok(Flow::Ok)
    }
    fn event(&mut self, _: &mut Ctx, e: &Event) -> Result<(), Error> {
        if matches!(e, Event::FlushStart) {
            *self.0.lock().unwrap() = Got::default();
        }
        Ok(())
    }
}

/// Four groups of the fixture's 15 pictures, 40 ms each, and an audio frame a picture.
fn film() -> Vec<u8> {
    let tiny =
        std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/mp4/tiny_h264.mp4"))
            .unwrap();
    let at = tiny.windows(4).position(|w| w == b"avcC").unwrap();
    let size = u32::from_be_bytes(tiny[at - 4..at].try_into().unwrap()) as usize;
    let avcc = tiny[at + 4..at - 4 + size].to_vec();
    let reader = Mp4Reader::new(&tiny).unwrap();
    let units: Vec<(Vec<u8>, bool)> = reader
        .samples()
        .map(|s| (tiny[s.offset() as usize..][..s.size() as usize].to_vec(), s.sync()))
        .collect();
    assert_eq!(units.iter().filter(|u| u.1).count(), 1, "one key");
    let mut w = MatroskaWriter::new(vec![
        TrackConfig::video(1, "V_MPEG4/ISO/AVC", avcc, 128, 96),
        TrackConfig::audio(2, "A_AAC", vec![0x11, 0x90], 48_000.0, 2, 0),
    ]);
    w.enable_cues();
    w.set_duration_ns(600 * 40 * MS);
    let mut out = Vec::new();
    w.write_header(&mut out).unwrap();
    for n in 0..600u64 {
        let u = &units[n as usize % 15];
        w.write_frame(&mut out, 1, n * 40 * MS, &u.0, u.1).unwrap();
        w.write_frame(&mut out, 2, n * 40 * MS, &[2; 200], true).unwrap();
    }
    w.finalize(&mut out);
    out
}

fn drive(run: &mut Stepped, clock: &MockClock) {
    for turn in 0..400_000usize {
        run.service();
        let n = run.groups();
        if let Some(g) = (0..n).map(|s| (turn + s) % n).find(|g| run.ready(*g)) {
            run.pass(g).expect("pass");
            continue;
        }
        let Some(to) = run.next_deadline() else { return };
        clock.advance(Timestamp(to.0.saturating_sub(clock.now().0).max(1)));
    }
}

struct Went {
    still: Vec<(u64, u64)>,
    video: Got,
    audio: Vec<(u64, u64)>,
    warned: Vec<String>,
}

/// With `seek` a seek of that mode to 600 ms, then the audio moves to another sink with a restart.
fn moved(seek: Option<SeekMode>, pulled: bool, decode: bool) -> Went {
    moved_of(seek, pulled, decode, false)
}
/// With `video` the pictures move to a decoder and sink of their own, not the audio.
fn moved_of(seek: Option<SeekMode>, pulled: bool, decode: bool, video_moves: bool) -> Went {
    queued(seek, pulled, decode, video_moves, (false, None))
}
/// `order.0` commits the move with the seek not applied yet, `order.1` seeks right behind the
/// commit.
fn queued(
    seek: Option<SeekMode>,
    pulled: bool,
    decode: bool,
    video_moves: bool,
    order: (bool, Option<(u64, SeekMode)>),
) -> Went {
    let file = Arc::new(film());
    let clock = MockClock::starting_at(Timestamp::from_secs(1));
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let mut p = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
    p.set_select_all(false);
    let src = p.add(Src { data: Arc::clone(&file), pulled, at: 0 });
    let cl = file.windows(4).position(|w| w == id::CLUSTER).unwrap();
    let demux = p.add({
        let info = parse_seek_head(&file[..cl]).unwrap();
        let at = info.segment_data_start + info.cues_pos.unwrap();
        let cues = Cues::parse(&file[at as usize..], info.segment_data_start, info.timestamp_scale);
        MkvDemux::new(file[..cl].to_vec()).with_cues(cues, Some(at))
    });
    p.set_element_pool_bytes(demux, 128 << 10, 512, 64 << 20);
    p.link(src.src(SrcPad(0)), demux.sink(MkvDemux::IN)).unwrap();
    p.preroll().unwrap();
    let outs: [Arc<Mutex<Got>>; 3] = Default::default();
    let video = p.select(demux, 0).unwrap();
    let audio = p.select(demux, 1).unwrap();
    let vsink = p.add(Rec(Arc::clone(&outs[0])));
    let mut gone = vec![vsink];
    if decode {
        let dec = p.add(LibavH264Dec::new());
        p.link(demux.src(video), dec.sink(LibavH264Dec::IN)).unwrap();
        p.link(dec.src(LibavH264Dec::OUT), vsink.sink(SinkPad(0))).unwrap();
        gone.insert(0, dec);
    } else {
        p.link(demux.src(video), vsink.sink(SinkPad(0))).unwrap();
    }
    let old = p.add(Rec(Arc::clone(&outs[1])));
    p.link(demux.src(audio), old.sink(SinkPad(0))).unwrap();
    let mut run = p.step(Arc::clone(&shared)).unwrap();
    let mut still = Vec::new();
    if let Some(mode) = seek {
        let at = Timestamp(600 * MS);
        let cluster = file
            .windows(4)
            .enumerate()
            .filter(|(_, w)| *w == id::CLUSTER)
            .map(|(i, _)| i as u64)
            .nth(1)
            .unwrap();
        run.control().seek(at, mode).unwrap();
        if !order.0 {
            drive_until_quiet(&mut run, &clock, mode == SeekMode::Key);
        }
        still = outs[0].lock().unwrap().rows.clone();
        let sink = p.add(Rec(Arc::clone(&outs[2])));
        if video_moves {
            for el in gone {
                p.remove(el, Leave::Cut).unwrap();
            }
            let dec = p.add(LibavH264Dec::new());
            p.link(demux.src(video), dec.sink(LibavH264Dec::IN)).unwrap();
            p.link(dec.src(LibavH264Dec::OUT), sink.sink(SinkPad(0))).unwrap();
        } else {
            p.remove(old, Leave::Cut).unwrap();
            p.link(demux.src(audio), sink.sink(SinkPad(0))).unwrap();
        }
        p.commit_at(at, &[(src, cluster, at), (demux, cluster, at)]).unwrap();
        if let Some((ms, mode)) = order.1 {
            run.control().seek(Timestamp(ms * MS), mode).unwrap();
        }
    }
    drive(&mut run, &clock);
    let mut warned = Vec::new();
    while let Some(m) = p.bus().try_recv() {
        match m {
            BusMessage::Warning { error, .. } | BusMessage::Error { error, .. } => {
                warned.push(error.to_string())
            }
            _ => {}
        }
    }
    run.control().stop();
    let video = std::mem::take(&mut *outs[0].lock().unwrap());
    let audio = std::mem::take(&mut outs[2].lock().unwrap().rows);
    Went { still, video, audio, warned }
}
fn drive_until_quiet(run: &mut Stepped, clock: &MockClock, all: bool) {
    if all {
        return drive(run, clock);
    }
    for _ in 0..3 {
        run.service();
        for g in 0..run.groups() {
            if run.ready(g) {
                run.pass(g).unwrap();
            }
        }
    }
}

#[test]
fn pictures_behind_a_still_a_restart_ended_decode_from_the_next_key_on() {
    let whole = moved(None, true, true);
    assert_eq!(whole.video.rows.len(), 600, "{:?}", whole.warned);
    let went = moved(Some(SeekMode::Key), true, true);
    assert_eq!(went.still.len(), 1, "the still");
    assert_eq!(went.audio.len(), 585, "the moved audio");
    assert_eq!(went.video.rows[0], whole.video.rows[15], "the still");
    assert!(went.video.rows[1..] == whole.video.rows[30..], "the pictures from the next key on");
}

#[test]
fn an_element_behind_the_demuxer_is_told_the_restart_ended_the_still() {
    let went = moved(Some(SeekMode::Key), true, false);
    assert_eq!((went.video.rows.len(), went.audio.len()), (585, 585));
    let told = went.video.still.iter().skip(1).filter(|still| **still).count();
    assert_eq!(told, 0, "of 584 pictures behind the still");
}

#[test]
fn a_track_moved_with_a_restart_ends_the_still_of_a_pushed_matroska_file() {
    let went = moved(Some(SeekMode::Key), false, false);
    assert_eq!(went.still.len(), 1, "the still");
    assert_eq!((went.video.rows.len(), went.audio.len()), (585, 585));
}

#[test]
fn an_accurate_seek_ahead_of_the_move_decodes_every_picture() {
    let whole = moved(None, true, true);
    let went = moved(Some(SeekMode::Accurate), true, true);
    assert!(went.video.rows[..] == whole.video.rows[15..], "{}", went.video.rows.len());
}

#[test]
fn video_moved_to_a_new_decoder_after_a_key_seek_decodes_every_picture() {
    let whole = moved(None, true, true);
    let went = moved_of(Some(SeekMode::Key), true, true, true);
    assert!(went.audio[..] == whole.video.rows[15..], "{}", went.audio.len());
}

#[test]
fn a_restart_committed_with_the_key_seek_not_applied_yet_ends_its_still() {
    let went = queued(Some(SeekMode::Key), true, false, false, (true, None));
    assert_eq!((went.video.rows.len(), went.audio.len()), (585, 585));
}

#[test]
fn a_key_seek_queued_behind_a_restart_shows_its_still() {
    for first in [SeekMode::Key, SeekMode::Accurate] {
        let went = queued(Some(first), true, false, false, (false, Some((1_200, SeekMode::Key))));
        assert_eq!((went.video.rows.len(), went.audio.len()), (1, 0));
        assert_eq!(went.video.rows[0].0, 1_200);
        let went =
            queued(Some(first), true, false, false, (false, Some((1_200, SeekMode::Accurate))));
        assert_eq!(went.video.rows.len(), 570);
        assert!(went.audio.len() >= 570);
    }
}
