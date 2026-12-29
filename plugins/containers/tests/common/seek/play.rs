//! A file played through the demuxer the player builds for it, sought on the way, and what each
//! pad put out behind the last seek.

use std::fmt;
use std::sync::{Arc, Mutex};

use profluens_containers::mkv;
use profluens_core::batch::Inputs;
use profluens_core::buffer::BufferFlags;
use profluens_core::bus::BusMessage;
use profluens_core::clock::{Clock, MockClock};
use profluens_core::ctx::{Ctx, SeekTarget};
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::fetch::drive_slice;
use profluens_core::format::OfferDesc;
use profluens_core::id::{ElementId, SinkPad, SrcPad};
use profluens_core::log::DebugSpec;
use profluens_core::memory::EXACT_MAX;
use profluens_core::pipeline::{Pipeline, SeekMode, SeekPlan, Serves};
use profluens_core::pull::Ask;
use profluens_core::sched::Outcome;
use profluens_core::time::Timestamp;
use profluens_probe::parts::Index;
use profluens_probe::pipeline::{demuxer_from_source, route};
use profluens_probe::{Caps, OpenAt, Opened, TrackKind, Want};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    Mkv,
    Mp4,
}

/// One buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unit {
    /// None where the file states none.
    pub pts: Option<u64>,
    pub dts: Option<u64>,
    pub lasts: Option<u64>,
    pub flags: BufferFlags,
    pub len: usize,
    pub hash: u64,
}

impl Unit {
    pub fn is(&self, flag: BufferFlags) -> bool {
        self.flags.contains(flag)
    }

    /// What it holds and when it shows.
    pub fn same(&self, other: &Unit) -> bool {
        (self.pts, self.len, self.hash) == (other.pts, other.len, other.hash)
    }

    pub fn end(&self) -> Option<u64> {
        Some(self.pts?.saturating_add(self.lasts?))
    }
}

/// What a pad put out behind its last flush.
#[derive(Clone, Debug, Default)]
pub struct Heard {
    pub units: Vec<Unit>,
    pub flushes: usize,
    /// The presentation points its buffers came under, each once.
    pub points: Vec<Option<u64>>,
    pub ended: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Track {
    pub kind: TrackKind,
    /// What a decoder has to hear ahead of a point to give the sound at it, by
    /// [`profluens_audio::RESTARTS`] and what the file states.
    pub lead: u64,
    /// How far its stamps run ahead of when they are shown, as the file states.
    pub delay: u64,
    at: usize,
}

pub struct Film {
    pub form: Form,
    pub file: Arc<[u8]>,
    pub opened: Opened,
    /// Those a decoder takes and a pad comes out of.
    pub tracks: Vec<Track>,
    /// The file states where its keys are, by Cues, sample tables or a list of its fragments.
    pub indexed: bool,
    pub fragmented: bool,
    /// Its index or its length says where a time lies.
    pub placed: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Jump {
    /// Sent once so many buffers came since the jump before, 0 is right behind it.
    pub after: usize,
    pub to: u64,
    pub mode: SeekMode,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stop {
    Closed(String),
    Failed(String),
    /// The run was over before this jump could be sent.
    Over(usize),
    Unseekable,
    Endless,
}

impl fmt::Display for Stop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Stop::Closed(why) => write!(f, "does not open, {why}"),
            Stop::Failed(why) => write!(f, "fails, {why}"),
            Stop::Over(jump) => write!(f, "over before seek {jump}"),
            Stop::Unseekable => write!(f, "unseekable"),
            Stop::Endless => write!(f, "never ends"),
        }
    }
}

impl std::error::Error for Stop {}

pub struct Ran {
    /// As many as tracks linked, in their order.
    pub pads: Vec<Heard>,
    /// Where presentation starts by the plan of the last jump.
    pub lands: u64,
    /// Every element ran to its end.
    pub ended: bool,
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

static SRC: ElementDesc = desc("filesrc", &[], &SRC_PADS);
static SINK: ElementDesc = desc("keep", &SINK_PADS, &[]);
const OUT: SrcPad = SrcPad(0);

/// Reads as `filesrc` does, asked for ranges or from where a seek restarts it.
struct FileSrc {
    file: Arc<[u8]>,
    pull: bool,
    at: usize,
    stamp: Timestamp,
}

impl Element for FileSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC
    }

    fn preroll(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        ctx.publish_serves(Serves::FILE);
        Ok(())
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        if self.pull {
            ctx.offer_ranges(OUT);
        }
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        if ctx.pulled(OUT) {
            while let Some(Ask { offset, len, tag, mut buf }) = ctx.next_ask(OUT) {
                let from = (offset as usize).min(self.file.len());
                let to = (from + len as usize).min(self.file.len());
                buf.memory.as_mut_full()[..to - from].copy_from_slice(&self.file[from..to]);
                buf.memory.set_len(to - from);
                ctx.serve(OUT, tag, buf);
            }
            return Ok(if ctx.asks_over(OUT) { Flow::Eos } else { Flow::Ok });
        }
        if self.at >= self.file.len() {
            return Ok(Flow::Eos);
        }
        let Some(mut buf) = ctx.try_alloc() else { return Ok(Flow::Ok) };
        let size = buf.memory.capacity().min(self.file.len() - self.at);
        buf.memory.as_mut_full()[..size].copy_from_slice(&self.file[self.at..self.at + size]);
        buf.memory.set_len(size);
        buf.pts = std::mem::replace(&mut self.stamp, Timestamp::NONE);
        ctx.out(OUT).push(buf);
        self.at += size;
        Ok(Flow::Ok)
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if matches!(event, Event::FlushStart) && !ctx.pulled(OUT) {
            let start = SeekTarget { to_byte: 0, at: Timestamp::ZERO };
            let target = ctx.seek_target().unwrap_or(start);
            (self.at, self.stamp) = (target.to_byte as usize, target.at);
        }
        Ok(())
    }
}

type Pads = Arc<Mutex<Vec<Heard>>>;

struct Keep {
    pad: usize,
    pads: Pads,
}

fn fnv(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

impl Element for Keep {
    fn desc(&self) -> &'static ElementDesc {
        &SINK
    }

    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let point = ctx.presentation_point().and_then(|at| at.nanos());
        let mut pads = self.pads.lock().unwrap();
        let heard = &mut pads[self.pad];
        while let Some(buf) = inputs.pop() {
            if !heard.points.contains(&point) {
                heard.points.push(point);
            }
            if buf.flags.contains(BufferFlags::HEADER) {
                continue;
            }
            let data = buf.memory.data();
            heard.units.push(Unit {
                pts: buf.pts.nanos(),
                dts: buf.dts.nanos(),
                lasts: buf.duration.nanos(),
                flags: buf.flags,
                len: data.len(),
                hash: fnv(data),
            });
        }
        Ok(Flow::Ok)
    }

    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        let mut pads = self.pads.lock().unwrap();
        let heard = &mut pads[self.pad];
        match event {
            Event::FlushStart => {
                *heard = Heard { flushes: heard.flushes + 1, ..Heard::default() };
            }
            Event::Eos => heard.ended = true,
            _ => {}
        }
        Ok(())
    }
}

const PASSES: u64 = 4_000_000;

impl Film {
    pub fn open(file: Vec<u8>) -> Result<Film, Stop> {
        let mut open = OpenAt::new(file.len() as u64, Want::PLAYBACK, Caps::default());
        let opened =
            drive_slice(&mut open, &file).map_err(|error| Stop::Closed(format!("{error:?}")))?;
        let form = match opened.kind {
            profluens_probe::Kind::Mkv => Form::Mkv,
            profluens_probe::Kind::Mp4 => Form::Mp4,
            other => return Err(Stop::Closed(format!("{other:?}"))),
        };
        let indexed = match opened.index().parts() {
            Index::Mkv(parsed) => !parsed.cues.is_empty(),
            Index::Mp4(tables) => !tables.is_fragmented() || !tables.fragments().is_empty(),
            _ => false,
        };
        let fragmented = match opened.index().parts() {
            Index::Mp4(tables) => tables.is_fragmented(),
            _ => false,
        };
        let placed = indexed || opened.duration_ns > 0;
        let (file, tracks) = (Arc::from(file), Vec::new());
        let mut film = Film { form, file, opened, tracks, indexed, fragmented, placed };
        let (pipeline, demux) = film.built(false, false, &MockClock::new())?;
        for (at, track) in film.opened.tracks.iter().enumerate() {
            // no decoder takes what has no family
            let unnamed = track.family == "bytes";
            if unnamed || route(&pipeline, demux, &film.opened, track).is_none() {
                continue;
            }
            let lead = match (track.kind, film.opened.index().parts()) {
                (TrackKind::Audio, Index::Mkv(parsed)) => {
                    let own = parsed.tracks.iter().find(|t| t.track_number == u64::from(track.id));
                    own.map_or(0, |own| mkv::lead_of(own).pre_roll)
                }
                (TrackKind::Audio, Index::Mp4(tables)) => {
                    let own = tables.tracks().iter().find(|t| t.track_id == track.id);
                    own.map_or(0, |own| own.pre_roll_ns())
                }
                _ => 0,
            };
            film.tracks.push(Track { kind: track.kind, lead, delay: track.delay_ns, at });
        }
        Ok(film)
    }

    fn built(
        &self,
        pull: bool,
        held: bool,
        clock: &MockClock,
    ) -> Result<(Pipeline, ElementId), Stop> {
        let failed = |error: &dyn fmt::Debug| Stop::Failed(format!("{error:?}"));
        let shared: Arc<dyn Clock> = Arc::new(clock.clone());
        let mut pipeline = Pipeline::with(DebugSpec::default(), false, shared);
        pipeline.set_select_all(false);
        let file = Arc::clone(&self.file);
        let src = pipeline.add(FileSrc { file, pull, at: 0, stamp: Timestamp::NONE });
        let demux = demuxer_from_source(&mut pipeline, src, OUT, &self.opened, held, EXACT_MAX)
            .map_err(|error| failed(&error))?;
        // small, so a seek comes while most of the file is unread
        pipeline.set_element_pool_bytes(src, 4 << 10, 4, 16 << 10);
        pipeline.set_element_pool_bytes(demux, 16 << 10, 16, 256 << 10);
        pipeline.preroll().map_err(|error| failed(&error))?;
        Ok((pipeline, demux))
    }

    /// Plays the tracks `links` names from the start, `jumps` one behind the other, to the end.
    pub fn play(&self, pull: bool, links: &[usize], jumps: &[Jump]) -> Result<Ran, Stop> {
        let failed = |error: &dyn fmt::Debug| Stop::Failed(format!("{error:?}"));
        let clock = MockClock::new();
        // as a player resumes, the file unread until the seek
        let held = pull && jumps.first().is_some_and(|jump| jump.after == 0);
        let (mut pipeline, demux) = self.built(pull, held, &clock)?;
        let pads: Pads = Arc::new(Mutex::new(vec![Heard::default(); links.len()]));
        for (pad, link) in links.iter().enumerate() {
            let track = &self.opened.tracks[self.tracks[*link].at];
            let out = route(&pipeline, demux, &self.opened, track).expect("a route at the open");
            let out = out.pad(&mut pipeline, demux).map_err(|error| failed(&error))?;
            let sink = pipeline.add(Keep { pad, pads: Arc::clone(&pads) });
            pipeline.link(demux.src(out), sink.sink(SinkPad(0))).map_err(|error| failed(&error))?;
        }
        let shared: Arc<dyn Clock> = Arc::new(clock.clone());
        let mut run = pipeline.step(shared).map_err(|error| failed(&error))?;
        let control = pipeline.control();
        let (mut sent, mut lands, mut next) = (0, 0, 0usize);
        for passes in 0.. {
            if passes == PASSES {
                return Err(Stop::Endless);
            }
            while let Some(message) = pipeline.bus().try_recv() {
                if let BusMessage::Error { error, .. } = message {
                    return Err(failed(&error));
                }
            }
            if let Some(jump) = jumps.get(sent) {
                let due = jump.after == 0 && sent > 0 || {
                    let pads = pads.lock().unwrap();
                    pads.iter().all(|heard| heard.flushes == sent)
                        && pads.iter().map(|heard| heard.units.len()).sum::<usize>() >= jump.after
                };
                let plan = due.then(|| control.seek_when_ready(Timestamp(jump.to), jump.mode));
                match plan.flatten() {
                    Some(Ok(SeekPlan::Seek { to_time, .. })) => {
                        (sent, lands) = (sent + 1, to_time.0);
                    }
                    Some(Ok(SeekPlan::Unseekable)) => return Err(Stop::Unseekable),
                    Some(other) => return Err(failed(&other)),
                    None => {}
                }
            }
            let groups = run.groups();
            let Some(group) = (next..next + groups).map(|at| at % groups).find(|g| run.ready(*g))
            else {
                match run.next_deadline() {
                    Some(at) if at > clock.now() => clock.advance(Timestamp(at.0 - clock.now().0)),
                    Some(_) => {}
                    None => break,
                }
                continue;
            };
            next = group + 1;
            run.pass(group).map_err(|error| failed(&error))?;
        }
        if sent < jumps.len() {
            return Err(Stop::Over(sent));
        }
        let ended = (0..run.groups()).all(|group| run.outcome(group) == Some(Outcome::Exit));
        let _ = run.finish();
        drop(pipeline);
        let pads = std::mem::take(&mut *pads.lock().unwrap());
        Ok(Ran { pads, lands, ended })
    }
}
