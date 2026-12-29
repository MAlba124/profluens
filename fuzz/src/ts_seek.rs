//! `tsdemux` over spliced copies of a clip, seeks played against the read from the start. An
//! input is a plan and no file, so every one of them reaches the time bases.

// Test rig, not an element.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::fmt;
use std::sync::{Arc, Mutex, OnceLock};

use profluens_containers::tsdemux::TsDemux;
use profluens_core::batch::Inputs;
use profluens_core::clock::{Clock, MockClock};
use profluens_core::command::ALL;
use profluens_core::ctx::Ctx;
use profluens_core::element::{Element, ElementDesc, Flow};
use profluens_core::error::Error;
use profluens_core::log::DebugSpec;
use profluens_core::pipeline::Pipeline;
use profluens_core::time::Timestamp;

use crate::rig::{MemSrc, OUT, SINK};

static CLIP: &[u8] = include_bytes!("../../plugins/containers/tests/fixtures/mpegts/h264_aac.ts");
const PACKET: usize = 188;
const VIDEO_PID: u16 = 0x100;
/// A tick of the 90 kHz clock, two ways to the same one round apart by less.
const TICK_NS: u64 = 11_111;
/// Video units in the clip and in each of its groups, one keyframe a group.
const CLIP_UNITS: usize = 30;
const GROUP_UNITS: usize = 15;
const TICKS_WRAP: u64 = 1 << 33;

const PARTS_MAX: usize = 5;
const SEEKS_MAX: usize = 4;
const CHUNKS: [usize; 4] = [1880, 1316, 16 << 10, 64 << 10];
/// Null packets behind a part. The last is past the 256 KiB a break is looked for in.
const GAPS: [usize; 4] = [0, 0, 64, 1400];
/// Clock offsets in seconds, the last wraps within the clip.
const SHIFTS: [u64; 8] = [0, 0, 5, 20, 40, 3600, 90_000, 95_442];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Part {
    shift: u64,
    gap: usize,
}

/// A seek to a keyframe once this many video units came since the one before.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Jump {
    after: usize,
    key: usize,
}

#[derive(Clone, Copy, Debug)]
pub struct Plan {
    parts: [Part; PARTS_MAX],
    part_count: usize,
    seeks: [Jump; SEEKS_MAX],
    seek_count: usize,
    chunk: usize,
}

impl Plan {
    /// Bytes missing read as zero.
    pub fn decode(input: &[u8]) -> Plan {
        let mut bytes = input.iter().copied();
        let mut next = || bytes.next().unwrap_or(0);
        let head = next();
        let part_count = 2 + usize::from(head & 3);
        let seek_count = 1 + usize::from((head >> 2) & 3);
        let chunk = CHUNKS[usize::from((head >> 4) & 3)];
        let mut parts = [Part::default(); PARTS_MAX];
        for part in &mut parts[..part_count] {
            let knob = next();
            part.gap = GAPS[usize::from((knob >> 3) & 3)];
            part.shift = if knob & 0x80 == 0 {
                SHIFTS[usize::from(knob & 7)] * 90_000
            } else {
                u64::from(u32::from_le_bytes([next(), next(), next(), next()])) * 2
            };
        }
        let mut seeks = [Jump::default(); SEEKS_MAX];
        for seek in &mut seeks[..seek_count] {
            seek.after = 1 + usize::from(next()) % (3 * CLIP_UNITS);
            seek.key = usize::from(next()) % (part_count * CLIP_UNITS / GROUP_UNITS);
        }
        Plan { parts, part_count, seeks, seek_count, chunk }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Broke {
    Setup(&'static str),
    Stalled,
    /// Video units of the read from the start.
    Linear {
        units: usize,
        want: usize,
    },
    /// The seek, none for the read from the start, and the unit behind it.
    SteppedBack {
        seek: Option<usize>,
        unit: usize,
    },
    Restamped {
        seek: usize,
        unit: usize,
        got: Unit,
        want: Unit,
    },
}

impl fmt::Display for Broke {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Broke::Setup(what) => write!(f, "{what} failed"),
            Broke::Stalled => write!(f, "the run stalled"),
            Broke::Linear { units, want } => write!(f, "{units} units read, {want} in the file"),
            Broke::SteppedBack { seek, unit } => {
                write!(f, "time stepped back at unit {unit} behind seek {seek:?}")
            }
            Broke::Restamped { seek, unit, got, want } => {
                write!(f, "unit {unit} behind seek {seek} is {got:?}, was {want:?}")
            }
        }
    }
}

impl std::error::Error for Broke {}

/// `(presentation ns, bytes)` of a video unit.
pub type Unit = (Option<u64>, usize);

struct UnitSink {
    units: Arc<Mutex<Vec<Unit>>>,
}

impl Element for UnitSink {
    fn desc(&self) -> &'static ElementDesc {
        &SINK
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let mut units = self.units.lock().unwrap_or_else(|held| held.into_inner());
        while let Some(buf) = inputs.pop() {
            units.push((buf.pts.nanos(), buf.memory.len()));
        }
        Ok(Flow::Ok)
    }
}

/// Bytes of the clip that hold its clock, found once.
#[derive(Default)]
struct Stamps {
    pcrs: Vec<usize>,
    pes: Vec<usize>,
    keys: Vec<usize>,
}

fn stamps() -> &'static Stamps {
    static STAMPS: OnceLock<Stamps> = OnceLock::new();
    STAMPS.get_or_init(|| {
        let mut stamps = Stamps::default();
        for (index, packet) in CLIP.as_chunks::<PACKET>().0.iter().enumerate() {
            let at = index * PACKET;
            let pid = u16::from(packet[1] & 0x1F) << 8 | u16::from(packet[2]);
            let (field, start) = ((packet[3] >> 4) & 3, packet[1] & 0x40 != 0);
            let mut payload = 4;
            if field & 2 != 0 {
                payload = 5 + usize::from(packet[4]);
                if packet[4] >= 7 && packet[5] & 0x10 != 0 {
                    stamps.pcrs.push(at);
                }
                if packet[4] >= 1 && packet[5] & 0x40 != 0 && pid == VIDEO_PID && start {
                    stamps.keys.push(at);
                }
            }
            let pes = packet.get(payload..).unwrap_or(&[]);
            if field & 1 == 0 || !start || pes.len() < 19 || pes[..3] != [0, 0, 1] {
                continue;
            }
            if pes[7] & 0x80 != 0 {
                stamps.pes.push(at + payload + 9);
            }
            if pes[7] & 0xC0 == 0xC0 {
                stamps.pes.push(at + payload + 14);
            }
        }
        stamps
    })
}

/// Moves a 33 bit PES stamp on by `ticks`.
fn move_stamp(stamp: &mut [u8], ticks: u64) {
    let old = u64::from(stamp[0] >> 1 & 7) << 30
        | u64::from(stamp[1]) << 22
        | u64::from(stamp[2] >> 1) << 15
        | u64::from(stamp[3]) << 7
        | u64::from(stamp[4] >> 1);
    let new = (old + ticks) % TICKS_WRAP;
    stamp[0] = (stamp[0] & 0xF0) | ((new >> 29) as u8 & 0x0E) | 1;
    stamp[1] = (new >> 22) as u8;
    stamp[2] = ((new >> 14) as u8 & 0xFE) | 1;
    stamp[3] = (new >> 7) as u8;
    stamp[4] = ((new << 1) as u8) | 1;
}

/// The file, and the byte of each keyframe in it.
fn splice(plan: &Plan) -> (Vec<u8>, Vec<u64>) {
    let known = stamps();
    let parts = &plan.parts[..plan.part_count];
    let nulls: usize = parts.iter().map(|part| part.gap).sum();
    let mut file = Vec::with_capacity(parts.len() * CLIP.len() + nulls * PACKET);
    let mut keys = Vec::with_capacity(parts.len() * known.keys.len());
    let mut null = [0xFFu8; PACKET];
    null[..4].copy_from_slice(&[0x47, 0x1F, 0xFF, 0x10]);
    for (index, part) in parts.iter().enumerate() {
        let from = file.len();
        file.extend_from_slice(CLIP);
        let copy = &mut file[from..];
        for &at in &known.pcrs {
            let field = &mut copy[at + 6..at + 11];
            let base = u64::from(u32::from_be_bytes([field[0], field[1], field[2], field[3]])) << 1
                | u64::from(field[4] >> 7);
            let new = (base + part.shift) % TICKS_WRAP;
            field[..4].copy_from_slice(&((new >> 1) as u32).to_be_bytes());
            field[4] = (field[4] & 0x7F) | ((new as u8 & 1) << 7);
        }
        for &at in &known.pes {
            move_stamp(&mut copy[at..at + 5], part.shift);
        }
        if index > 0
            && let Some(&at) = known.pcrs.first()
        {
            copy[at + 5] |= 0x80;
        }
        keys.extend(known.keys.iter().map(|&at| (from + at) as u64));
        for _ in 0..part.gap {
            file.extend_from_slice(&null);
        }
    }
    (file, keys)
}

/// Plays `file` through the seeks, each with the time it lands at, and on to its end. The video
/// units up to each seek and behind the last.
fn drive(
    file: &Arc<[u8]>,
    chunk: usize,
    seeks: &[(usize, u64, u64)],
) -> Result<Vec<Vec<Unit>>, Broke> {
    let clock = MockClock::starting_at(Timestamp::from_secs(1));
    let shared: Arc<dyn Clock> = Arc::new(clock);
    let mut pipe = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
    let src = pipe.add(MemSrc::pushed(Arc::clone(file), chunk));
    let demux = pipe.add(TsDemux::new(CLIP.to_vec()));
    pipe.link(src.src(OUT), demux.sink(TsDemux::IN)).map_err(|_| Broke::Setup("link"))?;
    pipe.set_select_all(false);
    pipe.preroll().map_err(|_| Broke::Setup("preroll"))?;
    let units: Arc<Mutex<Vec<Unit>>> = Arc::default();
    for stream in [0u32, 1] {
        let pad = pipe.select(demux, stream).map_err(|_| Broke::Setup("select"))?;
        let kept = if stream == 0 { Arc::clone(&units) } else { Arc::default() };
        let sink = pipe.add(UnitSink { units: kept });
        pipe.link(demux.src(pad), sink.sink(profluens_core::id::SinkPad(0)))
            .map_err(|_| Broke::Setup("link sink"))?;
    }
    let control = pipe.control();
    let mut run = pipe.step(shared).map_err(|_| Broke::Setup("step"))?;
    let lock = || units.lock().unwrap_or_else(|held| held.into_inner());
    let mut phases = Vec::with_capacity(seeks.len() + 1);
    let mut left = seeks.iter();
    let mut seek = left.next();
    loop {
        run.service();
        if let Some(&(after, byte, time_ns)) = seek
            && lock().len() >= after
        {
            let at = Timestamp(time_ns);
            // Refused once the run is over.
            if control.seek_bytes(at, &[(ALL, byte, at)]).is_err() {
                break;
            }
            phases.push(std::mem::take(&mut *lock()));
            seek = left.next();
            continue;
        }
        let Some(group) = (0..run.groups()).find(|&group| run.ready(group)) else {
            break;
        };
        run.pass(group).map_err(|_| Broke::Setup("pass"))?;
    }
    let over = Some(profluens_core::sched::Outcome::Exit);
    if !(0..run.groups()).all(|group| run.outcome(group) == over) {
        return Err(Broke::Stalled);
    }
    run.finish().map_err(|_| Broke::Setup("finish"))?;
    phases.push(std::mem::take(&mut *lock()));
    Ok(phases)
}

fn stepped_back(units: &[Unit]) -> Option<usize> {
    units.windows(2).position(|pair| pair[1].0 < pair[0].0).map(|at| at + 1)
}

/// Whether two units are the same one at the same tick.
fn alike(unit: &Unit, was: &Unit) -> bool {
    let stamps = match (unit.0, was.0) {
        (Some(stamp), Some(before)) => stamp.abs_diff(before) < TICK_NS,
        (stamp, before) => stamp == before,
    };
    stamps && unit.1 == was.1
}

/// Time never steps back and a seek plays on to the end. What was read on from the start is
/// stamped as then, and what a seek ahead of that stamped right stays right. A seek ahead that
/// lands on a wrong guess leaves its time base behind until one lands in what was read on from the
/// start, so up to there nothing ahead is held to it.
pub fn run(plan: &Plan) -> Result<(), Broke> {
    let (file, keys) = splice(plan);
    let file: Arc<[u8]> = Arc::from(file);
    let linear = drive(&file, plan.chunk, &[])?.pop().unwrap_or_default();
    let want = plan.part_count * CLIP_UNITS;
    if linear.len() != want {
        return Err(Broke::Linear { units: linear.len(), want });
    }
    if let Some(unit) = stepped_back(&linear) {
        return Err(Broke::SteppedBack { seek: None, unit });
    }
    let seeks: Vec<(usize, u64, u64)> = plan.seeks[..plan.seek_count]
        .iter()
        .map(|seek| (seek.after, keys[seek.key], linear[seek.key * GROUP_UNITS].0.unwrap_or(0)))
        .collect();
    let phases = drive(&file, plan.chunk, &seeks)?;
    let mut reached = phases.first().map_or(0, Vec::len);
    let (mut ahead, mut guessed) = (0..0, false);
    for (seek, (units, jump)) in phases.iter().skip(1).zip(&plan.seeks).enumerate() {
        if let Some(unit) = stepped_back(units) {
            return Err(Broke::SteppedBack { seek: Some(seek), unit });
        }
        let start = jump.key * GROUP_UNITS;
        let read = &linear[start..];
        let last = seek + 2 == phases.len();
        if units.len() > read.len() || (last && units.len() != read.len()) {
            return Err(Broke::Linear { units: units.len(), want: read.len() });
        }
        let end = start + units.len();
        let differs = units.iter().zip(read).position(|(unit, was)| !alike(unit, was));
        if let Some(unit) = differs
            && (start < reached || ahead.contains(&start))
        {
            return Err(Broke::Restamped { seek, unit, got: units[unit], want: read[unit] });
        }
        if start < reached {
            (reached, ahead, guessed) = (reached.max(end), 0..0, false);
        } else if ahead.contains(&start) {
            ahead.end = ahead.end.max(end);
        } else {
            guessed |= differs.is_some();
            ahead = if guessed { 0..0 } else { start..end };
        }
    }
    Ok(())
}

/// Panics with the [`Broke`], which is how libFuzzer is told.
pub fn fuzz(input: &[u8]) {
    let plan = Plan::decode(input);
    if let Err(broke) = run(&plan) {
        panic!("{broke}, {plan:?}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plan_decodes_within_its_bounds() {
        let plan = Plan::decode(&[]);
        assert_eq!((plan.part_count, plan.seek_count, plan.chunk), (2, 1, 1880));
        let plan = Plan::decode(&[0xFF; 64]);
        assert_eq!((plan.part_count, plan.seek_count), (PARTS_MAX, SEEKS_MAX));
        assert_eq!(plan.parts[0], Part { shift: TICKS_WRAP - 2, gap: 1400 });
        assert!(plan.seeks.iter().all(|seek| seek.key < 2 * PARTS_MAX && seek.after > 0));
    }

    /// Breaks at 20, 0, 0 and 0 s, a seek to the third part, as the backward step was found.
    #[test]
    fn a_seek_over_breaks_alike_plays_as_the_read_did() {
        assert_eq!(run(&Plan::decode(&[0x02, 3, 0, 0, 0, 34, 4])), Ok(()));
    }

    /// Three parts, a seek ahead, on over a break, and back behind it.
    #[test]
    fn a_rewind_over_a_break_read_behind_a_seek_plays_as_the_read_did() {
        assert_eq!(run(&Plan::decode(&[0x05, 3, 4, 5, 0, 2, 47, 5])), Ok(()));
    }
}
