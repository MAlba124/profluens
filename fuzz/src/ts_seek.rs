//! `tsdemux` over spliced copies of a clip, seeks played against the read from the start. An
//! input is a plan and no file, so every one of them reaches the time bases.

// Test rig, not an element.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::fmt;
use std::ops::Range;
use std::sync::{Arc, Mutex, OnceLock};

use profluens_containers::tsdemux::TsDemux;
use profluens_core::batch::Inputs;
use profluens_core::clock::{Clock, MockClock};
use profluens_core::command::ALL;
use profluens_core::ctx::Ctx;
use profluens_core::element::{Element, ElementDesc, Flow};
use profluens_core::error::Error;
use profluens_core::log::DebugSpec;
use profluens_core::pipeline::{Pipeline, SeekMode};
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
const AAC_CONFIG_LEN: usize = 2;
/// The sound of the clip ends this far behind its last picture, where the next part starts, and
/// two ticks as a base may be noted at either.
const AUDIO_TAIL_NS: u64 = 72_000_000 + 2 * TICK_NS;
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
    /// The demuxer reads the ranges it asks for and seeks by time, else by byte.
    pull: bool,
    /// The demuxer knows how long the file is, without that a pulled seek never bisects.
    len_known: bool,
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
        let pull = head & 0x40 != 0;
        let len_known = head & 0x80 != 0;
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
        Plan { parts, part_count, seeks, seek_count, chunk, pull, len_known }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Broke {
    Setup(&'static str),
    Stalled,
    /// Units up to the end of the file.
    Units {
        stream: Stream,
        units: usize,
        want: usize,
    },
    /// The phase, zero ahead of the first seek, and the unit in it.
    SteppedBack {
        stream: Stream,
        phase: usize,
        unit: usize,
    },
    /// `want` is none for a unit the read from the start has not.
    Restamped {
        stream: Stream,
        phase: usize,
        unit: usize,
        got: Unit,
        want: Option<Unit>,
    },
    /// The video unit a pulled seek landed on, no keyframe or behind the one sought.
    Landed {
        phase: usize,
        at: usize,
        want: usize,
    },
}

impl fmt::Display for Broke {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Broke::Setup(what) => write!(f, "{what} failed"),
            Broke::Stalled => write!(f, "the run stalled"),
            Broke::Units { stream, units, want } => {
                write!(f, "{units} {stream:?} units read, {want} in the file")
            }
            Broke::SteppedBack { stream, phase, unit } => {
                write!(f, "{stream:?} time stepped back at unit {unit} of phase {phase}")
            }
            Broke::Restamped { stream, phase, unit, got, want } => {
                write!(f, "{stream:?} unit {unit} of phase {phase} is {got:?}, was {want:?}")
            }
            Broke::Landed { phase, at, want } => {
                write!(f, "phase {phase} starts at video unit {at}, sought {want}")
            }
        }
    }
}

impl std::error::Error for Broke {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stream {
    Video,
    Audio,
}

/// `(presentation ns, bytes)` of a unit.
pub type Unit = (Option<u64>, usize);

/// The units put out between two seeks.
#[derive(Default)]
struct Phase {
    video: Vec<Unit>,
    audio: Vec<Unit>,
}

impl Phase {
    fn streams(&self) -> [(Stream, &[Unit]); 2] {
        [(Stream::Video, &self.video), (Stream::Audio, &self.audio)]
    }
}

struct UnitSink {
    phase: Arc<Mutex<Phase>>,
    stream: Stream,
}

impl Element for UnitSink {
    fn desc(&self) -> &'static ElementDesc {
        &SINK
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let mut phase = self.phase.lock().unwrap_or_else(|held| held.into_inner());
        let units = match self.stream {
            Stream::Video => &mut phase.video,
            Stream::Audio => &mut phase.audio,
        };
        while let Some(buf) = inputs.pop() {
            // The config goes out ahead of the first sound, wherever that is.
            if self.stream == Stream::Video || buf.memory.len() != AAC_CONFIG_LEN {
                units.push((buf.pts.nanos(), buf.memory.len()));
            }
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

/// Plays `file` through the seeks, each the video units ahead of it, its byte and its time, and on
/// to its end. What came up to each seek and behind the last.
fn drive(
    file: &Arc<[u8]>,
    chunk: usize,
    (pull, len_known): (bool, bool),
    seeks: &[(usize, u64, u64)],
) -> Result<Vec<Phase>, Broke> {
    let clock = MockClock::starting_at(Timestamp::from_secs(1));
    let shared: Arc<dyn Clock> = Arc::new(clock);
    let mut pipe = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
    let src = pipe.add(MemSrc::of(Arc::clone(file), chunk, pull));
    let mut demux = TsDemux::new(file[..CLIP.len()].to_vec());
    if len_known {
        demux = demux.with_len(file.len() as u64);
    }
    let demux = pipe.add(demux);
    pipe.link(src.src(OUT), demux.sink(TsDemux::IN)).map_err(|_| Broke::Setup("link"))?;
    pipe.set_select_all(false);
    pipe.preroll().map_err(|_| Broke::Setup("preroll"))?;
    let phase: Arc<Mutex<Phase>> = Arc::default();
    for (index, stream) in [(0u32, Stream::Video), (1, Stream::Audio)] {
        let pad = pipe.select(demux, index).map_err(|_| Broke::Setup("select"))?;
        let sink = pipe.add(UnitSink { phase: Arc::clone(&phase), stream });
        pipe.link(demux.src(pad), sink.sink(profluens_core::id::SinkPad(0)))
            .map_err(|_| Broke::Setup("link sink"))?;
    }
    let control = pipe.control();
    let mut run = pipe.step(shared).map_err(|_| Broke::Setup("step"))?;
    let lock = || phase.lock().unwrap_or_else(|held| held.into_inner());
    let mut phases = Vec::with_capacity(seeks.len() + 1);
    let mut left = seeks.iter();
    let mut seek = left.next();
    loop {
        run.service();
        if let Some(&(after, byte, time_ns)) = seek
            && lock().video.len() >= after
        {
            let at = Timestamp(time_ns);
            // Refused once the run is over.
            let sought = match pull {
                true => control.seek(at, SeekMode::Keyframe).map(drop),
                false => control.seek_bytes(at, &[(ALL, byte, at)]).map(drop),
            };
            if sought.is_err() {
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

/// The first unit more than `slack` ns ahead of the one before.
fn stepped_back(units: &[Unit], slack: u64) -> Option<usize> {
    let back = |pair: &[Unit]| match (pair[0].0, pair[1].0) {
        (Some(before), Some(stamp)) => stamp.saturating_add(slack) < before,
        (before, stamp) => stamp < before,
    };
    units.windows(2).position(back).map(|at| at + 1)
}

/// Whether two units are the same one at the same tick.
fn alike(unit: &Unit, was: &Unit) -> bool {
    let stamps = match (unit.0, was.0) {
        (Some(stamp), Some(before)) => stamp.abs_diff(before) < TICK_NS,
        (stamp, before) => stamp == before,
    };
    stamps && unit.1 == was.1
}

/// Where `units` lie in a read of the whole stream, or the first of them that does not fit there.
fn place(units: &[Unit], whole: &[Unit]) -> Result<Range<usize>, usize> {
    let Some(first) = units.first() else { return Ok(0..0) };
    let from = whole.iter().position(|was| alike(first, was)).ok_or(0usize)?;
    let rest = &whole[from..];
    match units.iter().zip(rest).position(|(unit, was)| !alike(unit, was)) {
        Some(unit) => Err(unit),
        None if units.len() > rest.len() => Err(rest.len()),
        None => Ok(from..from + units.len()),
    }
}

/// Holds one phase to the read from the start, `sought` the video unit it was to start at. A
/// pushed one starts there, a pulled one at a keyframe up to there.
fn check(
    (index, phase): (usize, &Phase),
    linear: &Phase,
    sought: usize,
    (pull, last): (bool, bool),
) -> Result<usize, Broke> {
    let mut end = 0;
    for ((stream, units), (_, whole)) in phase.streams().into_iter().zip(linear.streams()) {
        let spot = place(units, whole).map_err(|unit| Broke::Restamped {
            stream,
            phase: index,
            unit,
            got: units[unit],
            want: units
                .first()
                .and_then(|first| whole.iter().position(|was| alike(first, was)))
                .and_then(|from| whole.get(from + unit).copied()),
        })?;
        if last && spot.end != whole.len() {
            return Err(Broke::Units { stream, units: spot.end, want: whole.len() });
        }
        let lands = match pull {
            true => spot.start <= sought && spot.start.is_multiple_of(GROUP_UNITS),
            false => spot.start == sought,
        };
        if stream == Stream::Video && !units.is_empty() && !lands {
            return Err(Broke::Landed { phase: index, at: spot.start, want: sought });
        }
        end = if stream == Stream::Video { spot.end } else { end };
    }
    Ok(end)
}

fn ascends((index, phase): (usize, &Phase)) -> Result<(), Broke> {
    for (stream, units) in phase.streams() {
        let slack = if stream == Stream::Audio { AUDIO_TAIL_NS } else { 0 };
        if let Some(unit) = stepped_back(units, slack) {
            return Err(Broke::SteppedBack { stream, phase: index, unit });
        }
    }
    Ok(())
}

/// Whether the pictures of a last phase are the last of the file by their bytes, whatever the
/// stamps. The sound of a landing that missed may be out ahead of its own.
fn ends_alike(phase: &Phase, linear: &Phase) -> Result<(), Broke> {
    let (units, want) = (phase.video.len(), linear.video.len());
    let tail = linear.video.get(want.saturating_sub(units)..).unwrap_or(&[]);
    match phase.video.iter().map(|unit| unit.1).eq(tail.iter().map(|unit| unit.1)) {
        true => Ok(()),
        false => Err(Broke::Units { stream: Stream::Video, units, want }),
    }
}

/// Time never steps back and a seek plays on to the end. What was read on from the start is
/// stamped as then, and what a seek ahead of that stamped right stays right. A pulled seek goes by
/// what was read, so it is right wherever it goes. With the length known it bisects over bytes
/// not read, where a break it cannot know of may hold the same stamps.
pub fn run(plan: &Plan) -> Result<(), Broke> {
    let (file, keys) = splice(plan);
    let file: Arc<[u8]> = Arc::from(file);
    let linear = drive(&file, plan.chunk, (false, false), &[])?.pop().unwrap_or_default();
    let want = plan.part_count * CLIP_UNITS;
    if linear.video.len() != want {
        return Err(Broke::Units { stream: Stream::Video, units: linear.video.len(), want });
    }
    let time_of = |unit: usize| linear.video[unit].0.unwrap_or(0);
    let seeks: Vec<(usize, u64, u64)> = plan.seeks[..plan.seek_count]
        .iter()
        .map(|seek| (seek.after, keys[seek.key], time_of(seek.key * GROUP_UNITS)))
        .collect();
    let phases = drive(&file, plan.chunk, (plan.pull, plan.len_known), &seeks)?;
    ascends((0, &linear))?;
    let (mut reached, mut ahead) = (0, 0..0);
    let starts = std::iter::once(0).chain(plan.seeks.iter().map(|seek| seek.key * GROUP_UNITS));
    for (index, (phase, start)) in phases.iter().zip(starts).enumerate() {
        let last = index + 1 == phases.len();
        let held = check((index, phase), &linear, start, (plan.pull, last));
        let end = start + phase.video.len();
        if plan.pull && plan.len_known && index > 0 && start >= reached {
            // it landed in what was read and is right, so what it read on is known
            if let Ok(end) = held
                && end > 0
                && end - phase.video.len() <= reached
            {
                reached = reached.max(end);
            }
            if last {
                ends_alike(phase, &linear)?;
            }
            continue;
        }
        ascends((index, phase))?;
        if index == 0 || start < reached || plan.pull {
            (reached, ahead) = (reached.max(held?), 0..0);
        } else if ahead.contains(&start) {
            held?;
            ahead.end = ahead.end.max(end);
        } else {
            let want = linear.video.len() - start;
            if last && phase.video.len() != want {
                let (stream, units) = (Stream::Video, phase.video.len());
                return Err(Broke::Units { stream, units, want });
            }
            ahead = if held.is_ok() { start..end } else { 0..0 };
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
        assert_eq!((plan.part_count, plan.seek_count, plan.pull), (PARTS_MAX, SEEKS_MAX, true));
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

    /// A pulled seek bisects by the clock, over parts it has not read.
    #[test]
    fn a_pulled_seek_over_breaks_plays_as_the_read_did() {
        assert_eq!(run(&Plan::decode(&[0x45, 3, 4, 5, 0, 2, 47, 5])), Ok(()));
        assert_eq!(run(&Plan::decode(&[0x42, 3, 0, 0, 0, 34, 4])), Ok(()));
    }

    /// With the length known it bisects, a landing that missed is read again further back.
    #[test]
    fn a_bisected_seek_over_breaks_plays_as_the_read_did() {
        assert_eq!(run(&Plan::decode(&[0xC5, 3, 4, 5, 0, 2, 47, 5])), Ok(()));
        assert_eq!(run(&Plan::decode(&[0xC2, 0, 0, 0, 0, 0, 6])), Ok(()));
    }

    /// Parts alike. A seek to an unread one is a guess stamped as one ahead of it, its keyframe
    /// makes way in the index for the one the read on from the start finds there.
    #[test]
    fn a_keyframe_of_a_wrong_guess_leaves_the_index() {
        assert_eq!(run(&Plan::decode(&[0xCA, 0, 0, 0, 0, 0, 6, 0, 0, 55, 4])), Ok(()));
    }

    /// The seek lands at the end of the file ahead of its base, then far back in what was read.
    #[test]
    fn a_landing_far_ahead_leaves_the_prefix_as_it_was() {
        let plan = [0xCB, 0, 0, 0x80, 0, 0xD7, 0, 0, 0x1A, 7, 0x22, 7, 0x36, 1, 0x4A, 0];
        assert_eq!(run(&Plan::decode(&plan)), Ok(()));
    }

    /// A landing that missed is read again from the prefix on over breaks, and sought again.
    #[test]
    fn what_a_second_landing_read_on_stays_known() {
        assert_eq!(run(&Plan::decode(&[0xCB, 0, 0, 0, 0, 0, 0, 9, 89, 0, 0, 7])), Ok(()));
    }

    /// A landing ahead takes its keyframe for one of the time base before, which none tells wrong
    /// until the keyframe that is of that time is read.
    #[test]
    fn a_keyframe_read_outdoes_one_of_the_same_time_further_on() {
        let plans: [&[u8]; 2] = [
            &[
                0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xF7, 0xFF,
                0xFF, 0xFF, 0xFF, 0x67, 0x77, 0x6D, 0x07, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0x40, 0x02,
                0x41, 0xEF, 0x54, 0xEA,
            ],
            &[
                0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01, 0x00, 0x77, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x67,
                0x77, 0x6D, 0x07, 0x00, 0xFF, 0xFF,
            ],
        ];
        for plan in plans {
            assert_eq!(run(&Plan::decode(plan)), Ok(()));
        }
    }

    /// The sound of a part runs one frame of 1024 samples a unit.
    #[test]
    fn a_shifted_clip_is_stamped_from_zero() {
        let mut plan = Plan::decode(&[]);
        plan.parts[0].shift = 40 * 90_000;
        let (file, _) = splice(&plan);
        let read =
            drive(&Arc::from(file), plan.chunk, (false, false), &[]).expect("read").remove(0);
        let frame = |unit: usize| (unit as u64 * 1024 * 1_000_000_000) / 48_000;
        for unit in 0..95 {
            let stamp = read.audio[unit].0.expect("stamped");
            assert!(stamp.abs_diff(frame(unit)) < TICK_NS, "unit {unit} at {stamp}");
        }
    }

    #[test]
    fn a_phase_is_placed_by_its_first_unit() {
        let whole = [(Some(0), 9), (Some(100_000), 9), (Some(200_000), 7)];
        assert_eq!(place(&[], &whole), Ok(0..0));
        assert_eq!(place(&[(Some(100_001), 9), (Some(200_000), 7)], &whole), Ok(1..3));
        assert_eq!(place(&[(Some(100_000), 9), (Some(300_000), 7)], &whole), Err(1));
        assert_eq!(place(&[(Some(50_000), 9)], &whole), Err(0));
        assert_eq!(place(&[(Some(200_000), 7), (Some(300_000), 7)], &whole), Err(1));
    }
}
