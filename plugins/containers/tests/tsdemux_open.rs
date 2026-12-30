//! Which transport streams `tsdemux` opens and which of their programs it plays.

#![cfg(feature = "ts_demux")]
#![allow(clippy::disallowed_methods)] // test streams

mod common {
    pub mod mpegts;
}

use std::sync::{Arc, Mutex};

use common::mpegts::{Ts, pat_section, pes_bytes, pmt_section};
use profluens_containers::tsdemux::TsDemux;
use profluens_containers::tsdemux::pick::program_of;
use profluens_core::batch::Inputs;
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::format::OfferDesc;
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::pipeline::Pipeline;

const UNITS: usize = 40;
const MPEG_AUDIO: u8 = 0x03;
const PRIVATE: u8 = 0xC1;

const fn desc(
    name: &'static str,
    sinks: &'static [PadDesc],
    srcs: &'static [PadDesc],
    inputs: InputPolicy,
) -> ElementDesc {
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

static BYTES: [OfferDesc; 1] = [OfferDesc::any("bytes")];
static SOUND: [OfferDesc; 2] = [OfferDesc::any("mp3"), OfferDesc::any("bytes")];
static SRC_PADS: [PadDesc; 1] = [PadDesc { name: "src", offers: &BYTES }];
static SINK_PADS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &SOUND }];
static SRC: ElementDesc = desc("filesrc", &[], &SRC_PADS, InputPolicy::None);
static SINK: ElementDesc = desc("countsink", &SINK_PADS, &[], InputPolicy::Any);

struct FileSrc {
    data: Vec<u8>,
    at: usize,
}

impl Element for FileSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        if self.at == self.data.len() {
            return Ok(Flow::Eos);
        }
        let Some(mut buf) = ctx.try_alloc() else { return Ok(Flow::Ok) };
        let len = buf.memory.capacity().min(4096).min(self.data.len() - self.at);
        buf.memory.as_mut_full()[..len].copy_from_slice(&self.data[self.at..self.at + len]);
        buf.memory.set_len(len);
        self.at += len;
        ctx.out(SrcPad(0)).push(buf);
        Ok(Flow::Ok)
    }
}

struct CountSink {
    units: Arc<Mutex<usize>>,
}

impl Element for CountSink {
    fn desc(&self) -> &'static ElementDesc {
        &SINK
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while inputs.pop().is_some() {
            *self.units.lock().unwrap() += 1;
        }
        Ok(Flow::Ok)
    }
}

/// The pads of `data` read whole as the head, each with the units it put out.
fn play(data: &[u8], program: Option<u16>) -> Result<Vec<(String, usize)>, String> {
    let mut pipe = Pipeline::new();
    let src = pipe.add(FileSrc { data: data.to_vec(), at: 0 });
    let demux = TsDemux::new(data.to_vec());
    let demux = pipe.add(match program {
        Some(number) => demux.program(number),
        None => demux,
    });
    pipe.link(src.src(SrcPad(0)), demux.sink(TsDemux::IN)).expect("src to demux");
    let added = pipe.preroll().map_err(|error| error.to_string())?.srcs;
    let mut out = Vec::new();
    for at in added {
        let units = Arc::new(Mutex::new(0));
        let sink = pipe.add(CountSink { units: Arc::clone(&units) });
        pipe.link(at.element.src(at.pad), sink.sink(SinkPad(0))).expect("pad to sink");
        out.push((at.name.to_string(), units));
    }
    pipe.run().expect("the run ends");
    Ok(out.into_iter().map(|(name, units)| (name, *units.lock().unwrap())).collect())
}

/// One program of a stream made here, its one elementary stream on `pid`.
#[derive(Clone, Copy)]
struct Prog {
    number: u16,
    pid: u16,
    stream_type: u8,
    /// Whether its map and its units are sent at all.
    mapped: bool,
    sent: bool,
    scrambled: bool,
}

const fn sound(number: u16, pid: u16) -> Prog {
    Prog { number, pid, stream_type: MPEG_AUDIO, mapped: true, sent: true, scrambled: false }
}

const fn map_pid(at: usize) -> u16 {
    0x1000 + at as u16
}

fn pat(ts: &mut Ts, progs: &[Prog]) {
    let rows: Vec<(u16, u16)> =
        progs.iter().enumerate().map(|(at, prog)| (prog.number, map_pid(at))).collect();
    ts.section(0, &pat_section(1, 0, &rows));
}

fn maps(ts: &mut Ts, progs: &[Prog]) {
    for (at, prog) in progs.iter().enumerate().filter(|(_, prog)| prog.mapped) {
        let rows = [(prog.stream_type, prog.pid, &[][..])];
        ts.section(map_pid(at), &pmt_section(prog.number, 0, prog.pid, &[], &rows));
    }
}

/// `count` units of each program from unit `from` on, 24 ms each.
fn units(ts: &mut Ts, progs: &[Prog], from: usize, count: usize) {
    for unit in from..from + count {
        for prog in progs.iter().filter(|prog| prog.sent) {
            let pts = 900_000 + unit as u64 * 2160;
            let at =
                ts.pes(prog.pid, 0, &pes_bytes(0xC0, Some(pts), None, &[unit as u8; 90], true));
            if prog.scrambled {
                ts.out[at + 3] |= 0x80;
            }
        }
    }
}

fn mux(progs: &[Prog]) -> Vec<u8> {
    let mut ts = Ts::new();
    pat(&mut ts, progs);
    maps(&mut ts, progs);
    units(&mut ts, progs, 0, UNITS);
    ts.out
}

fn pad(pid: u16) -> Vec<(String, usize)> {
    vec![(format!("src_{pid}"), UNITS)]
}

/// A satellite or DVB-T multiplex lists more than 16 programs, a recording of one keeps the list
/// and drops the other maps. 253 is all that one PAT section holds.
#[test]
fn a_program_anywhere_in_a_full_pat_is_found() {
    for listed in [17u16, 64, 65, 253] {
        let mut progs: Vec<Prog> = (0..listed)
            .map(|at| Prog { mapped: false, sent: false, ..sound(100 + at, 0x100 + at) })
            .collect();
        let last = sound(99 + listed, 0xFF + listed);
        *progs.last_mut().unwrap() = last;
        let data = mux(&progs);
        assert_eq!(play(&data, None), Ok(pad(last.pid)), "{listed} listed");
        assert_eq!(play(&data, Some(last.number)), Ok(pad(last.pid)), "{listed} listed, asked");
    }
}

/// Every program mapped and sent, so the ones ahead of the one asked for take no slot from it.
#[test]
fn a_program_asked_for_is_played_wherever_it_is_listed() {
    let progs: Vec<Prog> = (0..40).map(|at| sound(1 + at, 0x100 + at)).collect();
    let data = mux(&progs);
    assert_eq!(play(&data, None), Ok(pad(0x100)), "the first mapped");
    for asked in [1u16, 16, 17, 40] {
        assert_eq!(play(&data, Some(asked)), Ok(pad(0xFF + asked)), "program {asked}");
    }
    let refused = play(&data, Some(41)).expect_err("not listed");
    assert!(refused.contains("no program map for program 41"), "{refused}");
}

fn refused(data: &[u8]) -> String {
    play(data, None).expect_err("refused")
}

/// Private data mapped ahead of sound, and scrambled sound ahead of clear, as in a pay TV
/// multiplex.
#[test]
fn a_program_that_can_be_played_goes_ahead_of_ones_that_can_not() {
    let clear = sound(4, 0x104);
    let data = Prog { stream_type: PRIVATE, ..sound(1, 0x101) };
    let scrambled = Prog { scrambled: true, ..sound(2, 0x102) };
    let unmapped = Prog { mapped: false, ..sound(3, 0x103) };
    let silent = Prog { sent: false, ..sound(5, 0x105) };
    for ahead in [data, scrambled, unmapped, silent] {
        let mux = mux(&[ahead, clear]);
        assert_eq!(play(&mux, None), Ok(pad(clear.pid)), "behind program {}", ahead.number);
    }
    assert_eq!(play(&mux(&[data, scrambled, unmapped, silent, clear]), None), Ok(pad(clear.pid)));
    // Among those that play the first mapped stays, though the other is heard first.
    let first = sound(1, 0x101);
    let mut late = Ts::new();
    let both = [first, clear];
    pat(&mut late, &both);
    maps(&mut late, &both);
    units(&mut late, &both[1..], 0, UNITS);
    units(&mut late, &both[..1], 0, UNITS);
    assert_eq!(play(&late.out, None), Ok(pad(first.pid)));
}

/// With nothing to play the first program mapped is opened as before.
#[test]
fn a_stream_with_nothing_to_play_opens_its_first_mapped_program() {
    let data = Prog { stream_type: PRIVATE, ..sound(1, 0x101) };
    let more = Prog { number: 2, pid: 0x102, ..data };
    assert_eq!(play(&mux(&[data, more]), None), Ok(pad(data.pid)));
    let scrambled = Prog { scrambled: true, ..sound(2, 0x102) };
    let opened = play(&mux(&[data, scrambled]), None).expect("opened");
    assert_eq!(opened, [("src_258".to_string(), 0)], "sound, none of it readable");
    let none = Prog { mapped: false, ..sound(1, 0x101) };
    assert!(refused(&mux(&[none])).contains("no program map in the bytes"));
}

/// One whose sound has not come yet may play, one all scrambled can not. The end of the head
/// forgot the scrambled packets and the first mapped was taken.
#[test]
fn a_program_not_heard_yet_goes_ahead_of_a_scrambled_one() {
    let scrambled = Prog { scrambled: true, ..sound(1, 0x101) };
    let silent = Prog { sent: false, ..sound(2, 0x102) };
    for progs in [[scrambled, silent], [silent, scrambled]] {
        assert_eq!(program_of(&mux(&progs)), Some(silent.number));
    }
}

/// A map far into the head, the units ahead of it come too, and a damaged PAT and PMT with a good
/// repeat behind.
#[test]
fn a_late_map_and_one_behind_a_damaged_one_are_read() {
    let progs = [sound(1, 0x101)];
    let mut late = Ts::new();
    units(&mut late, &progs, 0, 5000);
    pat(&mut late, &progs);
    maps(&mut late, &progs);
    units(&mut late, &progs, 5000, UNITS);
    assert_eq!(play(&late.out, None), Ok(vec![("src_257".to_string(), 5000 + UNITS)]));
    for damaged in [0usize, 1] {
        let mut ts = Ts::new();
        for _ in 0..2 {
            pat(&mut ts, &progs);
            maps(&mut ts, &progs);
        }
        ts.out[damaged * 188 + 5 + 9] ^= 0x10;
        units(&mut ts, &progs, 0, UNITS);
        assert_eq!(play(&ts.out, None), Ok(pad(0x101)), "section {damaged} damaged");
    }
}

/// Joined recordings of one channel can number it anew and leave its streams on their PIDs, and a
/// PAT can leave the program out for a while.
#[test]
fn a_program_the_pat_leaves_out_plays_on() {
    let was = [sound(1, 0x101)];
    let rows = [(MPEG_AUDIO, 0x101, &[][..])];
    for (number, pid) in [(2, map_pid(0)), (2, map_pid(5))] {
        let mut ts = Ts::new();
        pat(&mut ts, &was);
        maps(&mut ts, &was);
        units(&mut ts, &was, 0, UNITS / 2);
        ts.section(0, &pat_section(1, 1, &[(number, pid)]));
        ts.section(pid, &pmt_section(number, 1, 0x101, &[], &rows));
        units(&mut ts, &was, UNITS / 2, UNITS / 4);
        ts.section(0, &pat_section(1, 2, &[(1, map_pid(0))]));
        maps(&mut ts, &was);
        units(&mut ts, &was, UNITS * 3 / 4, UNITS / 4);
        assert_eq!(play(&ts.out, None), Ok(pad(0x101)), "map on {pid:#x}");
    }
}
