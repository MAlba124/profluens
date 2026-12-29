//! `tsdemux` over spliced copies of one of two clips, seeks played against the read from the start.
//! An input is a plan and no file, so every one of them reaches the time bases.

// Test rig, not an element.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::collections::VecDeque;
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

/// Pictures shown in the order they decode in, a PES packet of sound holds whole frames.
static PLAIN: &[u8] = include_bytes!("../../plugins/containers/tests/fixtures/mpegts/h264_aac.ts");
/// Two B-frames between references, a PES packet a frame of sound. [`split`] cuts those anew.
static REORDERED: &[u8] = include_bytes!("../../plugins/containers/tests/fixtures/mpegts/wrap.ts");
const PACKET: usize = 188;
const VIDEO_PID: u16 = 0x100;
const AUDIO_PID: u16 = 0x101;
/// A tick of the 90 kHz clock, two ways to the same one round apart by less.
const TICK_NS: u64 = 11_111;
/// Video units in a clip and in each of its groups, one keyframe a group.
const CLIP_UNITS: usize = 30;
const GROUP_UNITS: usize = 15;
/// From the first video decode time of a clip to its last, and from one to the next.
const CLIP_TICKS: u64 = 174_000;
const FRAME_NS: i64 = 66_666_667;
const AAC_CONFIG_LEN: usize = 2;
const ADTS_HEADER: usize = 7;
/// Ticks of a frame of sound.
const FRAME_TICKS: u64 = 1920;
const TICKS_WRAP: u64 = 1 << 33;
/// The streams of a clip end this far apart, so each takes another step to the next part.
const SKEW_TICKS: i64 = 30_000;
/// The most an unmarked clock steps on and still says time went by, `DEFAULT_MAX_STEP`.
const STEP_TICKS: i64 = 10 * 90_000;
/// The most one steps back and may be a picture without its decode time, `REORDER_SLACK`.
const BACK_TICKS: i64 = 90_000 / 2;
/// The first decode time of a clip, and the one [`REORDERED`] is moved from, just ahead of the
/// wrap.
const CLIP_START: u64 = 126_000;
const REORDERED_START: u64 = 8_589_813_000;
/// Frames of sound a PES packet of [`split`], and how far into the first of them it is cut. In
/// the payload, in and right behind the header, on the frame, and twice in one frame.
const CUT_FRAMES: usize = 4;
const CUTS: [&[usize]; 6] = [&[90], &[3], &[0], &[40, 120], &[7], &[1]];
/// The last frame lacks its end, as a splice leaves it.
const CUT_SHORT: usize = 60;

const PARTS_MAX: usize = 5;
const SEEKS_MAX: usize = 4;
const CHUNKS: [usize; 4] = [1880, 1316, 16 << 10, 64 << 10];
/// Null packets behind a part. The last is past the 256 KiB a break is looked for in.
const GAPS: [usize; 4] = [0, 0, 64, 1400];
/// Clock offsets in seconds, the last wraps within the clip.
const SHIFTS: [u64; 8] = [0, 0, 5, 20, 40, 3600, 90_000, 95_442];
/// Seconds the video clock steps by from one part to the next, the last half way round.
const STEPS: [i64; 8] = [0, 3, 10, -3, -10, 15, -3600, 47_721];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Part {
    shift: u64,
    gap: usize,
    /// Its clock breaks without a discontinuity_indicator, its counters go on.
    unmarked: bool,
}

/// A seek to a keyframe once this many video units came since the one before.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Jump {
    after: usize,
    key: usize,
}

#[derive(Clone, Copy, Debug)]
pub struct Plan {
    /// Which of [`clips`].
    clip: usize,
    parts: [Part; PARTS_MAX],
    part_count: usize,
    seeks: [Jump; SEEKS_MAX],
    seek_count: usize,
    chunk: usize,
    /// The demuxer reads the ranges it asks for and seeks by time, else by byte.
    pull: bool,
    /// The demuxer knows how long the file is, without that a pulled seek never bisects.
    len_known: bool,
    /// The sound of each group comes ahead of its pictures, so a break is met on it and none
    /// follows the last keyframe of a part.
    sound_first: bool,
}

impl Plan {
    /// Bytes missing read as zero. What was added later is read last, so older inputs stay as
    /// they were.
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
        let layout = next();
        let (clip, sound_first) = (usize::from(layout & 1), layout & 2 != 0);
        let mut before = 0;
        for part in &mut parts[..part_count] {
            let knob = next();
            part.unmarked = knob & 0x80 != 0;
            if knob & 0x40 != 0 {
                // Up to 0.85 s off, so every order of the streams around 10 s comes up.
                let step = STEPS[usize::from(knob & 7)] * 90_000 + i64::from(next() as i8) * 600;
                part.shift = (before + CLIP_TICKS).wrapping_add_signed(step) % TICKS_WRAP;
            }
            before = part.shift;
        }
        Plan { clip, parts, part_count, seeks, seek_count, chunk, pull, len_known, sound_first }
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
    /// The read from the start is not what the clip holds.
    Misread {
        stream: Stream,
        unit: usize,
        got: Unit,
        want: Unit,
    },
    /// The first picture of a part in the read from the start is `got` ns behind the last one of
    /// the part before, `want` the most or what the clock says.
    Paced {
        part: usize,
        got: i64,
        want: i64,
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
            Broke::Misread { stream, unit, got, want } => {
                write!(f, "{stream:?} unit {unit} is {got:?}, the clip has {want:?}")
            }
            Broke::Paced { part, got, want } => {
                write!(f, "part {part} starts {got} ns behind the one before, not {want}")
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

/// A unit as the clip holds it, in ticks from the first decode time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Held {
    pts: u64,
    /// The presentation is this far behind the decode time.
    reorder: u64,
    len: usize,
}

/// A PES packet, its stamps and where its payload starts in its stream.
struct Pes {
    pts: Option<u64>,
    dts: Option<u64>,
    from: usize,
}

#[derive(Default)]
struct Carried {
    bytes: Vec<u8>,
    pes: Vec<Pes>,
}

/// A clip read without the demuxer, once.
#[derive(Default)]
struct Clip {
    bytes: Vec<u8>,
    /// Bytes that hold its clock, and the packet each group starts at.
    pcrs: Vec<usize>,
    pes: Vec<usize>,
    keys: Vec<usize>,
    video: Vec<Held>,
    audio: Vec<Held>,
    /// The sound ends this far behind the unit the next part starts at.
    audio_tail_ns: i64,
    /// Packets of sound lost ahead of the next part, so the frame cut short is dropped.
    lost: u8,
    /// Its last packet of sound is of a time past the last picture.
    outlasts: bool,
}

fn clips() -> &'static [Clip; 2] {
    static CLIPS: OnceLock<[Clip; 2]> = OnceLock::new();
    CLIPS.get_or_init(|| {
        let mut moved = REORDERED.to_vec();
        move_clock(&mut moved, &demux(REORDERED).0, CLIP_START + TICKS_WRAP - REORDERED_START);
        [scan(PLAIN.to_vec(), (72_000_000, 0)), scan(split(&moved), (0, 2))]
    })
}

fn pid_of(packet: &[u8]) -> u16 {
    u16::from(packet[1] & 0x1F) << 8 | u16::from(packet[2])
}

fn stamp_at(stamp: &[u8]) -> u64 {
    u64::from(stamp[0] >> 1 & 7) << 30
        | u64::from(stamp[1]) << 22
        | u64::from(stamp[2] >> 1) << 15
        | u64::from(stamp[3]) << 7
        | u64::from(stamp[4] >> 1)
}

/// Where the clock of `bytes` is, and what its pictures and its sound carry.
fn demux(bytes: &[u8]) -> (Clip, [Carried; 2]) {
    let mut clip = Clip::default();
    let [mut video, mut audio] = [Carried::default(), Carried::default()];
    for (index, packet) in bytes.as_chunks::<PACKET>().0.iter().enumerate() {
        let (at, pid) = (index * PACKET, pid_of(packet));
        let (field, start) = ((packet[3] >> 4) & 3, packet[1] & 0x40 != 0);
        let mut payload = 4;
        if field & 2 != 0 {
            payload = 5 + usize::from(packet[4]);
            if packet[4] >= 7 && packet[5] & 0x10 != 0 {
                clip.pcrs.push(at);
            }
            if packet[4] >= 1 && packet[5] & 0x40 != 0 && pid == VIDEO_PID && start {
                clip.keys.push(at);
            }
        }
        let carried = match pid {
            VIDEO_PID => &mut video,
            AUDIO_PID => &mut audio,
            _ => continue,
        };
        let mut data = packet.get(payload..).filter(|_| field & 1 != 0).unwrap_or(&[]);
        if start && data.len() >= 9 && data[..3] == [0, 0, 1] {
            let stamp = |bit: u8, from: usize| {
                (data[7] & bit != 0).then(|| (at + payload + from, stamp_at(&data[from..])))
            };
            let (pts, dts) = (stamp(0x80, 9), stamp(0x40, 14));
            clip.pes.extend([pts, dts].into_iter().flatten().map(|(at, _)| at));
            let from = carried.bytes.len();
            carried.pes.push(Pes { pts: pts.map(|pts| pts.1), dts: dts.map(|dts| dts.1), from });
            data = &data[9 + usize::from(data[8])..];
        }
        carried.bytes.extend_from_slice(data);
    }
    (clip, [video, audio])
}

fn scan(bytes: Vec<u8>, (audio_tail_ns, lost): (i64, u8)) -> Clip {
    let (mut clip, [video, audio]) = demux(&bytes);
    let since = |ticks: u64| (ticks + TICKS_WRAP - CLIP_START) % TICKS_WRAP;
    let ends = video.pes.iter().skip(1).map(|pes| pes.from).chain([video.bytes.len()]);
    clip.video = video
        .pes
        .iter()
        .zip(ends)
        .filter_map(|(pes, end)| {
            let pts = pes.pts?;
            let reorder = (pts + TICKS_WRAP - pes.dts.unwrap_or(pts)) % TICKS_WRAP;
            Some(Held { pts: since(pts), reorder, len: end - pes.from })
        })
        .collect();
    let shown = clip.video.iter().map(|unit| unit.pts).max();
    clip.outlasts = audio.pes.iter().filter_map(|pes| pes.pts).map(since).max() > shown;
    // A stamp is of the first frame that starts in the packet, the others follow by duration.
    let (mut left, mut next) = (audio.pes.iter().peekable(), 0);
    for frame in frames(&audio.bytes) {
        while let Some(pes) = left.next_if(|pes| pes.from <= frame.start) {
            next = pes.pts.unwrap_or(next);
        }
        let len = frame.len() - ADTS_HEADER;
        clip.audio.push(Held { pts: since(next), reorder: 0, len });
        next += FRAME_TICKS;
    }
    (clip.bytes, clip.audio_tail_ns, clip.lost) = (bytes, audio_tail_ns, lost);
    clip
}

/// The whole ADTS frames of `sound`.
fn frames(sound: &[u8]) -> impl Iterator<Item = Range<usize>> {
    let mut from = 0;
    std::iter::from_fn(move || {
        let head = sound.get(from..from + ADTS_HEADER)?;
        let len =
            usize::from(head[3] & 3) << 11 | usize::from(head[4]) << 3 | usize::from(head[5] >> 5);
        let frame = from..from + len;
        from = frame.end;
        (from <= sound.len()).then_some(frame)
    })
}

/// `clip`, whose sound is a PES packet a frame, with it in ones of [`CUT_FRAMES`] cut as [`CUTS`]
/// says. The new packets take the places of the old, from that of the frame they start in on. There
/// are fewer, so the others go.
fn split(clip: &[u8]) -> Vec<u8> {
    let (_, [_, Carried { bytes: sound, pes: whole }]) = demux(clip);
    let starts: Vec<usize> = frames(&sound).map(|frame| frame.start).collect();
    let into = std::iter::once(&[0][..]).chain(CUTS.into_iter().cycle());
    // the frame and the byte of each cut
    let cuts: Vec<(usize, usize)> = (0..starts.len())
        .step_by(CUT_FRAMES)
        .zip(into)
        .flat_map(|(frame, into)| into.iter().map(move |into| (frame, *into)))
        .map(|(frame, into)| (frame, starts[frame] + into))
        .collect();
    let ends = cuts.iter().skip(1).map(|cut| cut.1).chain([sound.len() - CUT_SHORT]);
    let mut pieces = cuts.iter().zip(ends).peekable();

    let mut out = Vec::with_capacity(clip.len());
    let (mut waiting, mut seen, mut counter) = (VecDeque::<[u8; PACKET]>::new(), 0, 0u8);
    for packet in clip.as_chunks::<PACKET>().0 {
        if pid_of(packet) != AUDIO_PID {
            out.extend_from_slice(packet);
            continue;
        }
        seen += usize::from(packet[1] & 0x40 != 0);
        while let Some((&(_, from), end)) = pieces.next_if(|((frame, _), _)| *frame < seen) {
            let first = starts.iter().position(|start| (from..end).contains(start));
            let pes = pes_of(first.and_then(|frame| whole[frame].pts), &sound[from..end]);
            for (index, data) in pes.chunks(PACKET - 4).enumerate() {
                waiting.push_back(packet_of(data, index == 0, counter));
                counter = (counter + 1) & 0x0F;
            }
        }
        if let Some(packet) = waiting.pop_front() {
            out.extend_from_slice(&packet);
        }
    }
    waiting.iter().for_each(|packet| out.extend_from_slice(packet));
    out
}

fn pes_of(pts: Option<u64>, data: &[u8]) -> Vec<u8> {
    let header = if pts.is_some() { 5 } else { 0 };
    let len = (3 + header + data.len()) as u16;
    let mut pes = vec![0, 0, 1, 0xC0, (len >> 8) as u8, len as u8, 0x80, 0, header as u8];
    if let Some(pts) = pts {
        pes[7] = 0x80;
        pes.extend([0x20, 0, 0, 0, 0]);
        move_stamp(&mut pes[9..14], pts);
    }
    pes.extend_from_slice(data);
    pes
}

/// A packet of sound, stuffed to its length.
fn packet_of(data: &[u8], start: bool, counter: u8) -> [u8; PACKET] {
    let mut packet = [0xFFu8; PACKET];
    let pid = AUDIO_PID.to_be_bytes();
    packet[..4].copy_from_slice(&[0x47, pid[0] | u8::from(start) << 6, pid[1], 0x10 | counter]);
    let from = PACKET - data.len();
    if from > 4 {
        packet[3] |= 0x20;
        packet[4] = (from - 5) as u8;
        if from > 5 {
            packet[5] = 0;
        }
    }
    packet[from..].copy_from_slice(data);
    packet
}

/// Moves a 33 bit PES stamp on by `ticks`.
fn move_stamp(stamp: &mut [u8], ticks: u64) {
    let new = (stamp_at(stamp) + ticks) % TICKS_WRAP;
    stamp[0] = (stamp[0] & 0xF0) | ((new >> 29) as u8 & 0x0E) | 1;
    stamp[1] = (new >> 22) as u8;
    stamp[2] = ((new >> 14) as u8 & 0xFE) | 1;
    stamp[3] = (new >> 7) as u8;
    stamp[4] = ((new << 1) as u8) | 1;
}

/// Moves the clock of `copy`, the bytes of `clip`, on by `ticks`.
fn move_clock(copy: &mut [u8], clip: &Clip, ticks: u64) {
    for &at in &clip.pcrs {
        let field = &mut copy[at + 6..at + 11];
        let base = u64::from(u32::from_be_bytes([field[0], field[1], field[2], field[3]])) << 1
            | u64::from(field[4] >> 7);
        let new = (base + ticks) % TICKS_WRAP;
        field[..4].copy_from_slice(&((new >> 1) as u32).to_be_bytes());
        field[4] = (field[4] & 0x7F) | ((new as u8 & 1) << 7);
    }
    for &at in &clip.pes {
        move_stamp(&mut copy[at..at + 5], ticks);
    }
}

/// Moves the sound packets of a group ahead of the rest, each PID in its order. Their bytes.
fn sound_ahead(group: &mut [u8]) -> usize {
    let mut lead = 0;
    for at in (0..group.len()).step_by(PACKET) {
        if pid_of(&group[at..]) == AUDIO_PID {
            group[lead..at + PACKET].rotate_right(PACKET);
            lead += PACKET;
        }
    }
    lead
}

/// The file, and the byte of each keyframe in it.
fn splice(plan: &Plan) -> (Vec<u8>, Vec<u64>) {
    let clip = &clips()[plan.clip];
    let parts = &plan.parts[..plan.part_count];
    let nulls: usize = parts.iter().map(|part| part.gap).sum();
    let mut file = Vec::with_capacity(parts.len() * clip.bytes.len() + nulls * PACKET);
    let mut keys = Vec::with_capacity(parts.len() * clip.keys.len());
    let mut null = [0xFFu8; PACKET];
    null[..4].copy_from_slice(&[0x47, 0x1F, 0xFF, 0x10]);
    let mut counters = [0u8; 1 << 13];
    for (index, part) in parts.iter().enumerate() {
        let from = file.len();
        file.extend_from_slice(&clip.bytes);
        let copy = &mut file[from..];
        move_clock(copy, clip, part.shift);
        // Every packet of a clip carries payload, so each counts.
        counters[usize::from(AUDIO_PID)] += clip.lost;
        for packet in copy.as_chunks_mut::<PACKET>().0 {
            let counter = &mut counters[usize::from(pid_of(packet))];
            if part.unmarked && index > 0 {
                packet[3] = (packet[3] & 0xF0) | (*counter & 0x0F);
            }
            *counter = (packet[3] + 1) & 0x0F;
        }
        if index > 0
            && !part.unmarked
            && let Some(&at) = clip.pcrs.first()
        {
            copy[at + 5] |= 0x80;
        }
        for (group, &key) in clip.keys.iter().enumerate() {
            let end = clip.keys.get(group + 1).map_or(copy.len(), |&next| next);
            // The first packet of a part holds the PCR of its clock, so that stays ahead.
            let head = if group == 0 { PACKET } else { 0 };
            let lead = if plan.sound_first { sound_ahead(&mut copy[key + head..end]) } else { 0 };
            keys.push((from + key + if group == 0 { 0 } else { lead }) as u64);
        }
        for _ in 0..part.gap {
            file.extend_from_slice(&null);
        }
    }
    (file, keys)
}

/// Plays `file`, whose first `head` bytes hold the program map, through the seeks, each the video
/// units ahead of it, its byte and its time, and on to its end. What came up to each seek and
/// behind the last.
fn drive(
    file: &Arc<[u8]>,
    (head, chunk): (usize, usize),
    (pull, len_known): (bool, bool),
    seeks: &[(usize, u64, u64)],
) -> Result<Vec<Phase>, Broke> {
    let clock = MockClock::starting_at(Timestamp::from_secs(1));
    let shared: Arc<dyn Clock> = Arc::new(clock);
    let mut pipe = Pipeline::with(DebugSpec::default(), false, Arc::clone(&shared));
    let src = pipe.add(MemSrc::of(Arc::clone(file), chunk, pull));
    let mut demux = TsDemux::new(file[..head].to_vec());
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

fn ticks_ns(ticks: u64) -> u64 {
    ticks * 100_000 / 9
}

/// The first unit decoded more than `slack` ns ahead of the one before, `held` the units of the
/// clip from the first of `units` on. A picture shown ahead of the one before it is in order as
/// long as its decode time is, and the clip knows how far that is off its stamp.
fn stepped_back<'clip>(
    units: &[Unit],
    held: impl Iterator<Item = &'clip Held>,
    slack: i64,
) -> Option<usize> {
    let mut before = None;
    units.iter().zip(held).position(|((stamp, _), held)| {
        let decode = stamp.map(|stamp| stamp as i64 - ticks_ns(held.reorder) as i64);
        let last = std::mem::replace(&mut before, decode);
        match (last, decode) {
            // a stamp and its reorder are both rounded down, so one more
            (Some(last), Some(decode)) => decode + slack + 1 < last,
            (last, decode) => decode < last,
        }
    })
}

/// Holds the read from the start to the clip and to the clocks of the parts. A part has one time
/// base, so all of its units lie as far from its first picture as they do in the clip. An unmarked
/// step of 0.5 s back to 10 s on is no break, any other goes on within a picture of the part
/// before, or right behind its sound where that lasts longer. Where the sound comes first or lasts
/// longer a step near either bound is one for it and another for the pictures, so nothing is held
/// there.
fn check_linear(plan: &Plan, linear: &Phase, clip: &Clip) -> Result<bool, Broke> {
    let parts = &plan.parts[..plan.part_count];
    for ((stream, units), held) in linear.streams().into_iter().zip([&clip.video, &clip.audio]) {
        let want = parts.len() * held.len();
        if units.len() != want {
            return Err(Broke::Units { stream, units: units.len(), want });
        }
    }
    let decode = |unit: usize| {
        let reorder = ticks_ns(clip.video[unit % CLIP_UNITS].reorder) as i64;
        linear.video[unit].0.map_or(-1, |stamp| stamp as i64) - reorder
    };
    let early = if plan.sound_first { FRAME_NS } else { 0 };
    let late = FRAME_NS.max(ticks_ns(sound_end(clip)) as i64) + TICK_NS as i64;
    for (index, pair) in parts.windows(2).enumerate() {
        let (part, step) = (index + 1, step_on(pair));
        let near = |bound: i64| step.abs_diff(bound) <= SKEW_TICKS as u64;
        let sound_tells = plan.sound_first || clip.outlasts;
        if pair[1].unmarked && sound_tells && (near(STEP_TICKS) || near(-BACK_TICKS)) {
            return Ok(false);
        }
        let got = decode(part * CLIP_UNITS) - decode(part * CLIP_UNITS - 1);
        let passes = pair[1].unmarked && (-BACK_TICKS..=STEP_TICKS).contains(&step);
        let want = if passes { step * 100_000 / 9 } else { late };
        let holds =
            if passes { got.abs_diff(want) < TICK_NS } else { (-early..=want).contains(&got) };
        if !holds {
            return Err(Broke::Paced { part, got, want });
        }
    }
    for ((stream, units), held) in linear.streams().into_iter().zip([&clip.video, &clip.audio]) {
        for (unit, (got, held_at)) in units.iter().zip(held.iter().cycle()).enumerate() {
            let base = linear.video[unit / held.len() * CLIP_UNITS].0.unwrap_or(0);
            let stamp = (base + ticks_ns(held_at.pts)).saturating_sub(ticks_ns(clip.video[0].pts));
            let want = (Some(stamp), held_at.len);
            if !alike(got, &want) {
                return Err(Broke::Misread { stream, unit, got: *got, want });
            }
        }
    }
    Ok(true)
}

/// Ticks from the last picture of a part to the first of the next, the shorter way round.
fn step_on(pair: &[Part]) -> i64 {
    let ahead = (2 * TICKS_WRAP + pair[1].shift - pair[0].shift - CLIP_TICKS) % TICKS_WRAP;
    if ahead > TICKS_WRAP / 2 { ahead as i64 - TICKS_WRAP as i64 } else { ahead as i64 }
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
        // No sound follows the last keyframe where the sound comes first.
        let ended = units.is_empty()
            && stream == Stream::Audio
            && sought + GROUP_UNITS == linear.video.len();
        if last && !ended && spot.end != whole.len() {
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

/// `start` is the video unit it starts at. A break met on the sound comes ahead of the last
/// picture, and a base may be noted at either, two ticks apart. The sound is let be where it came
/// `late`.
fn ascends(
    plan: &Plan,
    (index, phase): (usize, &Phase),
    start: usize,
    late: bool,
) -> Result<(), Broke> {
    let clip = &clips()[plan.clip];
    // Clocks that overlap a little are no break.
    let lap =
        |pair: &[Part]| pair[1].unmarked && (-BACK_TICKS..SKEW_TICKS).contains(&step_on(pair));
    let laps = plan.parts[..plan.part_count].windows(2).any(lap);
    let early = if plan.sound_first { FRAME_NS } else { 0 };
    let early = if laps { ticks_ns((BACK_TICKS + SKEW_TICKS) as u64) as i64 } else { early };
    let video = clip.video.iter().cycle().skip(start % CLIP_UNITS);
    let tail = clip.audio_tail_ns + early + 2 * TICK_NS as i64;
    let back = [
        (Stream::Video, stepped_back(&phase.video, video, early)),
        (Stream::Audio, stepped_back(&phase.audio, clip.audio.iter().cycle(), tail)),
    ];
    let mut heard = back.into_iter().take(if late { 1 } else { 2 });
    match heard.find_map(|(stream, unit)| Some((stream, unit?))) {
        Some((stream, unit)) => Err(Broke::SteppedBack { stream, phase: index, unit }),
        None => Ok(()),
    }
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

/// The parts around the break a phase from the video unit `start` on goes over first, where it was
/// not read before and lies behind the last keyframe of a part. Any sound heard is of the next.
fn unheard<'plan>(
    plan: &'plan Plan,
    phase: &Phase,
    start: usize,
    reached: usize,
) -> Option<&'plan [Part]> {
    let next = start / CLIP_UNITS + 1;
    let over = plan.sound_first
        && start % CLIP_UNITS >= GROUP_UNITS
        && !phase.audio.is_empty()
        && reached <= next * CLIP_UNITS;
    plan.parts[..plan.part_count].get(next - 1..=next).filter(|_| over)
}

/// Whether the first sound of a part may lie far behind the pictures of the one before, as one
/// does behind a seek, so a step back shows late.
fn shows_late(pair: &[Part]) -> bool {
    // One of about half way round is a step back for the sound alone.
    let half = TICKS_WRAP as i64 / 2 - SKEW_TICKS;
    pair[1].unmarked && !(0..half).contains(&step_on(pair))
}

/// Ticks the sound of a clip runs on behind its last picture.
fn sound_end(clip: &Clip) -> u64 {
    let last = clip.video[0].pts - clip.video[0].reorder + CLIP_TICKS;
    clip.audio.last().map_or(0, |unit| unit.pts).saturating_sub(last)
}

/// Time never steps back and a seek plays on to the end. What was read on from the start is
/// stamped as then, and what a seek ahead of that stamped right stays right. A pulled seek goes by
/// what was read, so it is right wherever it goes. With the length known it bisects over bytes
/// not read, where a break it cannot know of may hold the same stamps.
pub fn run(plan: &Plan) -> Result<(), Broke> {
    let (file, keys) = splice(plan);
    let clip = &clips()[plan.clip];
    let sizes = (clip.bytes.len(), plan.chunk);
    let file: Arc<[u8]> = Arc::from(file);
    let linear = drive(&file, sizes, (false, false), &[])?.pop().unwrap_or_default();
    if !check_linear(plan, &linear, clip)? {
        return Ok(());
    }
    let time_of = |unit: usize| linear.video[unit].0.unwrap_or(0);
    let seeks: Vec<(usize, u64, u64)> = plan.seeks[..plan.seek_count]
        .iter()
        .map(|seek| (seek.after, keys[seek.key], time_of(seek.key * GROUP_UNITS)))
        .collect();
    let phases = drive(&file, sizes, (plan.pull, plan.len_known), &seeks)?;
    ascends(plan, (0, &linear), 0, false)?;
    let (mut reached, mut ahead) = (0, 0..0);
    let starts = std::iter::once(0).chain(plan.seeks.iter().map(|seek| seek.key * GROUP_UNITS));
    for (index, (phase, start)) in phases.iter().zip(starts).enumerate() {
        let last = index + 1 == phases.len();
        let held = check((index, phase), &linear, start, (plan.pull, last));
        let end = start + phase.video.len();
        // A pulled one that is nowhere in the read fails for that below.
        let first = phase.video.first().filter(|_| plan.pull);
        let landed = first.and_then(|first| linear.video.iter().position(|was| alike(first, was)));
        // Off the read by its stamps, the lengths still tell which picture it is.
        let same = |from: &usize| {
            let was = linear.video[*from..].iter().chain(&linear.video);
            phase.video.iter().zip(was).all(|(unit, was)| unit.1 == was.1)
        };
        let by_len = || first.and_then(|_| (0..linear.video.len()).find(same));
        let landed = landed.or_else(by_len).unwrap_or(start);
        // A part starts behind the sound of the one before where that outlasts the pictures, which
        // a read that did not hear it can not know.
        let over = unheard(plan, phase, landed, reached);
        let late = over.is_some_and(shows_late);
        let loose = late || (over.is_some() && landed > reached && clip.outlasts);
        if plan.pull && plan.len_known && index > 0 {
            ascends(plan, (index, phase), landed, late)?;
        }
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
            if loose {
                return Ok(());
            }
            continue;
        }
        ascends(plan, (index, phase), landed, late)?;
        if loose {
            if last {
                ends_alike(phase, &linear)?;
            }
            if late {
                // the read may have been on to there, its time bases are of this phase then
                return Ok(());
            }
            ahead = 0..0;
            continue;
        }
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
        assert_eq!(
            plan.parts[0],
            Part { shift: CLIP_TICKS + 47_721 * 90_000 - 600, gap: 1400, unmarked: true }
        );
        assert!(plan.seeks.iter().all(|seek| seek.key < 2 * PARTS_MAX && seek.after > 0));
    }

    /// What ffprobe lists of the clip before its sound was cut anew. The last frame is cut short.
    #[test]
    fn the_split_clip_holds_the_units_of_its_fixture() {
        let table = include_str!("../../plugins/containers/tests/fixtures/mpegts/wrap.packets.csv");
        let rows = |stream: &str| -> Vec<Held> {
            let mut rows = Vec::new();
            for row in table.lines() {
                let field: Vec<&str> = row.split(',').collect();
                if field[0] == stream {
                    let [pts, dts] = [field[1], field[2]].map(|at| at.parse::<i64>().expect("at"));
                    let len = field[3].parse().expect("len");
                    let [pts, reorder] = [pts + (TICKS_WRAP - REORDERED_START) as i64, pts - dts]
                        .map(|ticks| ticks as u64);
                    rows.push(Held { pts, reorder, len });
                }
            }
            rows
        };
        let clip = &clips()[1];
        assert_eq!(clip.video, rows("0"));
        assert!(clip.video.iter().any(|unit| unit.reorder > 0), "reordered");
        let mut sound = rows("1");
        sound.iter_mut().for_each(|frame| frame.len -= ADTS_HEADER);
        sound.pop();
        assert_eq!(clip.audio, sound);
        let (_, [_, cut]) = demux(&clip.bytes);
        let whole = |pes: &&Pes| cut.bytes[pes.from..].starts_with(&[0xFF, 0xF1]);
        let mid = cut.pes.len() - cut.pes.iter().filter(whole).count();
        assert_eq!((cut.pes.len(), mid), (28, 23), "packets of sound, and those from mid frame");
        assert!(cut.pes.iter().any(|pes| pes.pts.is_none()), "one no frame starts in");
    }

    #[test]
    fn the_clips_are_of_one_shape() {
        for clip in clips() {
            let decode = |unit: &Held| unit.pts - unit.reorder;
            let steps = clip.video.windows(2).map(|pair| decode(&pair[1]) - decode(&pair[0]));
            assert!(steps.into_iter().all(|step| step == 6_000), "of a frame");
            assert_eq!((clip.video.len(), clip.keys.len()), (CLIP_UNITS, CLIP_UNITS / GROUP_UNITS));
            assert_eq!(decode(&clip.video[CLIP_UNITS - 1]) - decode(&clip.video[0]), CLIP_TICKS);
            assert_eq!(clip.pcrs[0], clip.keys[0], "the clock starts with the first picture");
            assert_eq!(clip.outlasts, sound_end(clip) > 6_000, "past the next picture");
            let bare = |packet: &&[u8; PACKET]| packet[3] & 0x10 == 0;
            assert_eq!(clip.bytes.as_chunks::<PACKET>().0.iter().filter(bare).count(), 0);
        }
    }

    /// The next part's sound begins with a gap in the counter, so the frame cut short is dropped.
    #[test]
    fn the_sound_of_a_clip_does_not_count_on_into_the_next() {
        for clip in clips() {
            let sound = clip.bytes.as_chunks::<PACKET>().0;
            let sound: Vec<_> =
                sound.iter().filter(|packet| pid_of(*packet) == AUDIO_PID).collect();
            let counter = |packet: &[u8; PACKET]| packet[3] & 0x0F;
            let on = sound.windows(2).all(|pair| (counter(pair[0]) + 1) % 16 == counter(pair[1]));
            assert!(on, "no gap within");
            let (first, last) = (counter(sound[0]), counter(sound[sound.len() - 1]));
            assert!(first != (last + 1) % 16 && first != last, "{last} to {first}");
        }
    }

    /// Shown out of order and decoded in order is no step back, decoded out of order is one.
    #[test]
    fn a_step_back_is_one_of_the_decode_time() {
        let ms = |at: u64| at * 90;
        let held = [(0, 80), (120, 160), (40, 40), (80, 40)].map(|(pts, reorder)| Held {
            pts: ms(pts),
            reorder: ms(reorder),
            len: 1,
        });
        let units = |stamps: [u64; 4]| stamps.map(|at| (Some(at * 1_000_000), 1));
        let back = |stamps| stepped_back(&units(stamps), held.iter(), 0);
        assert_eq!(back([80, 200, 120, 160]), None);
        assert_eq!(back([80, 200, 79, 160]), Some(2), "decoded ahead of the one before");
        assert_eq!(back([80, 119, 120, 160]), Some(1), "shown late enough, decoded too soon");
        assert_eq!(back([80, 200, 120, 119]), Some(3));
    }

    /// The plans above over the clip of reordered pictures and split sound.
    #[test]
    fn pictures_out_of_order_and_split_sound_play_as_the_read_did() {
        for plan in [
            &[0x02, 3, 0, 0, 0, 34, 4, 1][..],
            &[0x05, 3, 4, 5, 0, 2, 47, 5, 1],
            &[0x45, 3, 4, 5, 0, 2, 47, 5, 1],
            &[0xC5, 3, 4, 5, 0, 2, 47, 5, 1],
            &[0x42, 3, 0, 0, 0, 34, 4, 1],
            &[0x04, 0, 0, 0, 1, 16, 2, 1],
        ] {
            assert_eq!(run(&Plan::decode(plan)), Ok(()), "{plan:?}");
        }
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

    /// The sound comes first over an unmarked step back, not heard since the seek. It would lie
    /// ahead of the start of the stream, so the clock broke, by hours or by less than ten seconds.
    #[test]
    fn a_sound_ahead_of_the_start_of_the_stream_is_a_break() {
        let hours = [
            202, 136, 0, 255, 255, 255, 255, 255, 255, 0, 38, 0, 255, 250, 255, 222, 191, 191, 191,
            191, 219, 191, 191, 191, 191, 191, 191, 191, 87,
        ];
        assert_eq!(run(&Plan::decode(&hours)), Ok(()));
        let mut seconds = [183; 32];
        (seconds[0], seconds[18], seconds[19], seconds[21]) = (202, 192, 178, 14);
        assert_eq!(run(&Plan::decode(&seconds)), Ok(()));
    }

    /// A landing that missed read on over an unmarked break, hours ahead on the line it landed on.
    #[test]
    fn a_landing_reads_no_hours_ahead_over_an_unmarked_break() {
        let plan = [
            206, 51, 183, 183, 183, 183, 183, 78, 183, 183, 183, 183, 183, 183, 183, 12, 0, 0, 0,
            183, 183, 183, 183, 183, 183,
        ];
        assert_eq!(run(&Plan::decode(&plan)), Ok(()));
    }

    /// As a sound ahead of the start of the stream, by less than the reorder of pictures.
    #[test]
    fn a_sound_just_ahead_of_the_start_of_the_stream_is_a_break() {
        let plan = [
            255, 58, 58, 0, 126, 58, 0, 58, 58, 58, 58, 58, 40, 223, 255, 255, 1, 255, 53, 135, 99,
            254, 114,
        ];
        assert_eq!(run(&Plan::decode(&plan)), Ok(()));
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
                0xFF, 0xFF, 0xFF, 0x67, 0x77, 0x6D, 0x07, 0x00, 0x00, 0x00, 0xFF, 0xFF,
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
        let read = drive(&Arc::from(file), (PLAIN.len(), plan.chunk), (false, false), &[])
            .expect("read")
            .remove(0);
        let frame = |unit: usize| (unit as u64 * 1024 * 1_000_000_000) / 48_000;
        for unit in 0..95 {
            let stamp = read.audio[unit].0.expect("stamped");
            assert!(stamp.abs_diff(frame(unit)) < TICK_NS, "unit {unit} at {stamp}");
        }
    }

    /// A step on of 3 s is time gone by, one back or of 15 s is a break, in all layouts.
    #[test]
    fn unmarked_breaks_play_as_the_read_did() {
        for head in [0x05, 0x45, 0xC5] {
            for layout in 0..4 {
                for step in [1, 3, 5, 6, 7] {
                    let input = [head, 3, 0, 0, 47, 1, 40, 1, layout, 0, 0xC0 | step, 0, 0xC4];
                    let plan = Plan::decode(&input);
                    assert!(plan.parts[1].unmarked && plan.parts[2].unmarked);
                    assert_eq!(run(&plan), Ok(()), "head {head} layout {layout} step {step}");
                }
            }
        }
    }

    /// Around 10 s an unmarked step turns from time gone by into a break.
    #[test]
    fn an_unmarked_step_passes_time_up_to_ten_seconds() {
        for (fine, gap) in [(0, 10_000), (0xFF, 9_993), (1, 0)] {
            let plan = Plan::decode(&[0, 0, 0, 0, 0, 0, 0, 0xC2, fine]);
            let (file, _) = splice(&plan);
            let sizes = (PLAIN.len(), plan.chunk);
            let read = drive(&Arc::from(file), sizes, (false, false), &[]).expect("read").remove(0);
            let stamp = |unit: usize| read.video[unit].0.expect("stamped");
            assert_eq!((stamp(CLIP_UNITS) - stamp(CLIP_UNITS - 1)) / 1_000_000, gap);
            assert_eq!(check_linear(&plan, &read, &clips()[0]), Ok(true));
        }
    }

    /// Bytes behind the seeks, which older inputs lack, change neither those nor the shifts.
    #[test]
    fn an_older_input_decodes_as_it_did() {
        let input = [0xC5, 0x1B, 0x80, 1, 2, 3, 4, 5, 9, 2, 47, 5];
        let plan = Plan::decode(&input);
        assert_eq!((plan.clip, plan.sound_first), (0, false));
        let part = |shift: u64, gap| Part { shift, gap, unmarked: false };
        let shifts = [part(20 * 90_000, 1400), part(0x0403_0201 * 2, 0), part(3600 * 90_000, 0)];
        assert_eq!(plan.parts[..plan.part_count], shifts);
        let jumps = [Jump { after: 10, key: 2 }, Jump { after: 48, key: 5 }];
        assert_eq!(plan.seeks[..plan.seek_count], jumps);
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
