//! `tsdemux`, the MPEG-TS demuxer element over the sans-IO [`crate::mpegts`]. A video PES packet
//! is one access unit (RFC 8216 3.2), AAC in ADTS leaves as raw access units behind its config. A
//! DVB subtitle PES packet leaves whole, behind the page ids its decoder filters by.

#![deny(unsafe_code)]

#[cfg(feature = "ts_demux")]
pub mod es;
pub mod index;
#[cfg(feature = "ts_demux")]
pub mod pick;
#[cfg(feature = "ts_demux")]
pub mod seek;

#[cfg(feature = "ts_demux")]
use std::collections::VecDeque;
#[cfg(feature = "ts_demux")]
use std::fmt;
#[cfg(feature = "ts_demux")]
use std::sync::Arc;

#[cfg(feature = "ts_demux")]
use crate::hunt::{Hunt, Rejoin, Taken};
#[cfg(feature = "ts_demux")]
use crate::mpegts::packet::PACKET_LEN;
#[cfg(feature = "ts_demux")]
use crate::mpegts::psi::PSI_SECTION_MAX;
#[cfg(feature = "ts_demux")]
use crate::mpegts::sync::framed_len;
#[cfg(feature = "ts_demux")]
use crate::mpegts::time::{DEFAULT_MAX_STEP, TS_MODULUS};
#[cfg(feature = "ts_demux")]
use crate::mpegts::{
    Codec, Config, ConfigError, Demux, Encryption, Heard, Limits, Mark, PesUnit, Span, Spans, Step,
    StreamInfo, Unwrapper, congruent, ticks_ns,
};
#[cfg(feature = "ts_demux")]
use crate::mpegts::{UF_DISCONTINUITY, UF_ENCRYPTED, UF_RANDOM_ACCESS, UF_SCRAMBLED};
#[cfg(feature = "ts_demux")]
use profluens_core::batch::Inputs;
#[cfg(feature = "ts_demux")]
use profluens_core::buffer::BufferFlags;
#[cfg(feature = "ts_demux")]
use profluens_core::bus::BusMessage;
#[cfg(feature = "ts_demux")]
use profluens_core::ctx::{Ctx, Disposition, SeekTarget, Stream, StreamKind};
#[cfg(feature = "ts_demux")]
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
#[cfg(feature = "ts_demux")]
use profluens_core::error::Error;
#[cfg(feature = "ts_demux")]
use profluens_core::event::Event;
#[cfg(feature = "ts_demux")]
use profluens_core::format::{ConstraintDesc, FieldDesc, OfferDesc, ValueDesc};
#[cfg(feature = "ts_demux")]
use profluens_core::id::{SinkPad, SrcPad};
#[cfg(feature = "ts_demux")]
use profluens_core::log;
#[cfg(feature = "ts_demux")]
use profluens_core::log::Level;
#[cfg(feature = "ts_demux")]
use profluens_core::memory::Memory;
#[cfg(feature = "ts_demux")]
use profluens_core::pull::{Fed, Feed};
#[cfg(feature = "ts_demux")]
use profluens_core::rate;
#[cfg(feature = "ts_demux")]
use profluens_core::time::Timestamp;
use profluens_registry::{Elements, Registry};

#[cfg(feature = "ts_demux")]
use es::Adts;
#[cfg(feature = "ts_demux")]
use index::{Grown, Key, Placed, REORDER};
#[cfg(feature = "ts_demux")]
use seek::{Base, Bisect, Landing};

#[cfg(feature = "ts_demux")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TsError {
    Config(ConfigError),
    NoProgram,
    NoSuchProgram {
        number: u16,
    },
    /// Every stream is HLS Sample-AES encrypted, which nothing here decrypts.
    Encrypted,
    NotPrerolled,
}

#[cfg(feature = "ts_demux")]
impl fmt::Display for TsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TsError::Config(e) => write!(f, "tsdemux: {e}"),
            TsError::NoProgram => {
                f.write_str("tsdemux: no program map in the bytes the element was made from")
            }
            TsError::NoSuchProgram { number } => {
                write!(f, "tsdemux: no program map for program {number}")
            }
            TsError::Encrypted => f.write_str("tsdemux: every stream of the program is encrypted"),
            TsError::NotPrerolled => {
                f.write_str("tsdemux: started before preroll found the streams")
            }
        }
    }
}

#[cfg(feature = "ts_demux")]
impl std::error::Error for TsError {}

#[cfg(feature = "ts_demux")]
static SINK_OFFERS: [OfferDesc; 1] = [OfferDesc::any("bytes")];

#[cfg(feature = "ts_demux")]
static VIDEO_FIELDS: [FieldDesc; 1] = [FieldDesc {
    field: profluens_video::color::FIELD_DOVI,
    allowed: ConstraintDesc::Any,
    preferred: None,
}];

/// What an ADTS stream's announcement names.
#[cfg(feature = "ts_demux")]
static ADTS_FIELDS: [FieldDesc; 2] = [
    FieldDesc { field: "rate", allowed: ConstraintDesc::Any, preferred: None },
    FieldDesc { field: "channels", allowed: ConstraintDesc::Any, preferred: None },
];

/// Video families and AAC again with the fields announced, after the bare ones so a link fixes
/// none.
#[cfg(feature = "ts_demux")]
static SRC_OFFERS: [OfferDesc; 14] = [
    OfferDesc::any("bytes"),
    OfferDesc::any("h264/annexb"),
    OfferDesc::any("h265/annexb"),
    OfferDesc { family: "h264/annexb", fields: &VIDEO_FIELDS },
    OfferDesc { family: "h265/annexb", fields: &VIDEO_FIELDS },
    OfferDesc::any("mpeg1"),
    OfferDesc::any("mpeg2"),
    OfferDesc::any("mpeg4/asp"),
    OfferDesc::any("aac"),
    OfferDesc { family: "aac", fields: &ADTS_FIELDS },
    OfferDesc::any("ac3"),
    OfferDesc::any("eac3"),
    OfferDesc::any("mp3"),
    OfferDesc::any(DVB_FAMILY),
];

/// Every family the src pads offer, `bytes` aside.
#[cfg(feature = "ts_demux")]
pub static EMITS: &[&str] = &[
    "h264/annexb",
    "h265/annexb",
    "mpeg1",
    "mpeg2",
    "mpeg4/asp",
    "aac",
    "ac3",
    "eac3",
    "mp3",
    DVB_FAMILY,
];

/// As Matroska `S_DVBSUB` names it and `dvbsubdec` takes it.
#[cfg(feature = "ts_demux")]
const DVB_FAMILY: &str = "subtitle/dvb";

/// Composition and ancillary page ids and subtitling_type, the `S_DVBSUB` CodecPrivate layout
/// (Matroska subtitles, DVB section), which `dvbsubdec` reads from its first buffer.
#[cfg(feature = "ts_demux")]
type Pages = [u8; 5];

#[cfg(feature = "ts_demux")]
static PADS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &SINK_OFFERS }];

#[cfg(feature = "ts_demux")]
static DESC: ElementDesc = ElementDesc {
    name: "tsdemux",
    sinks: &PADS,
    srcs: &[],
    props: &[],
    sched: SchedHint::Passive,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    // Made from the first bytes of its stream, so not by name.
    make_default: None,
    io: false,
    couplings: &[],
};

/// A transport packet ends at most one unit, so a piece ends at most 22.
#[cfg(feature = "ts_demux")]
const PIECE: usize = 22 * 188;

/// Pulled windows, as large as a pool slot holds, and how many are out at once.
#[cfg(feature = "ts_demux")]
const WINDOW: u32 = 256 << 10;
#[cfg(feature = "ts_demux")]
const WINDOW_DEPTH: u32 = 4;
#[cfg(feature = "ts_demux")]
const PROBE_TAG: u32 = 1;

/// Clock breaks a seek reads over on its way to the target, and the packets ahead of one that
/// starts, some 512 KiB, so every track is heard on the line before.
#[cfg(feature = "ts_demux")]
const HOPS_MAX: u32 = 16;
#[cfg(feature = "ts_demux")]
const HOP_PACKETS: u64 = 2_800;
/// Read at least, the windows out at once twice.
#[cfg(feature = "ts_demux")]
const HOP_READ: u64 = 2 * WINDOW as u64 * WINDOW_DEPTH as u64;

/// The PCR_PID of a program without a PCR (2.4.4.9).
#[cfg(feature = "ts_demux")]
const PID_NONE: u16 = 0x1FFF;

/// Slack below a file's first decode time for a stamp behind a seek, streams start within 1 s.
#[cfg(feature = "ts_demux")]
const ORIGIN_SLACK: i64 = 10 * 90_000;

/// A track steps back this far where its muxer left out the decode times of reordered pictures.
#[cfg(feature = "ts_demux")]
const REORDER_SLACK: i64 = 90_000 / 2;

/// A unit placed further than this from the time sought came by a wrap that was none. Far past
/// what a proportional estimate of a long file is off by.
#[cfg(feature = "ts_demux")]
const WRAP_DOUBT_NS: i128 = (TS_MODULUS as i128 / 4) * 100_000 / 9;

/// Further behind the unit landed at than any other track is stored ahead of it.
#[cfg(feature = "ts_demux")]
const FAR_NS: u64 = 60_000_000_000;

/// The families `crate::ps` and `crate::mkv` emit for the same codecs. MPEG-1 video is `mpeg1`,
/// which libavmpeg2dec takes beside `mpeg2`.
#[cfg(feature = "ts_demux")]
fn family_of(codec: Codec) -> (&'static str, StreamKind) {
    match codec {
        Codec::Mpeg1Video => ("mpeg1", StreamKind::Video),
        Codec::Mpeg2Video => ("mpeg2", StreamKind::Video),
        Codec::Mpeg4Visual => ("mpeg4/asp", StreamKind::Video),
        Codec::H264 => ("h264/annexb", StreamKind::Video),
        Codec::Hevc => ("h265/annexb", StreamKind::Video),
        Codec::AacAdts => ("aac", StreamKind::Audio),
        Codec::Ac3 => ("ac3", StreamKind::Audio),
        Codec::Eac3 => ("eac3", StreamKind::Audio),
        // Every layer, as Matroska and MP4 name it.
        Codec::MpegAudio => ("mp3", StreamKind::Audio),
        Codec::DvbSubtitle => (DVB_FAMILY, StreamKind::Text),
        Codec::Teletext => ("bytes", StreamKind::Text),
        _ => ("bytes", StreamKind::Other),
    }
}

#[cfg(feature = "ts_demux")]
struct Track {
    /// The PID the stream is read from now, and the one it was mapped at, which names its pad.
    pid: u16,
    label: u16,
    /// The stream type, and the place among the program's streams of that type, which a stream
    /// moved to another PID by a new map keeps.
    stream_type: u8,
    nth: u8,
    codec: Codec,
    family: &'static str,
    kind: StreamKind,
    stream: u32,
    pad: Option<SrcPad>,
    started: bool,
    /// Units are dropped until one a decoder can start at.
    need_key: bool,
    adts: Option<(u8, u8, u8)>,
    /// An ADTS frame start whose rest is in the next PES packet.
    carry: Vec<u8>,
    /// Stamp of the last PES that carried a frame and samples since, so rounding does not gather.
    run: Option<(u64, u64)>,
    /// Last decode time in ticks, and the stretch it was read in.
    last_dts: (u32, i64),
    /// Decode time in stream ns of its last unit on the read from the start.
    prefix_ns: u64,
    /// The clock when its last unit was handed out, where one without a length begins.
    began: Option<Mark>,
    /// Start lag behind the program's earliest stream in the head, ns.
    lead_ns: u64,
    dovi: Option<i64>,
    /// Due after a start, a flush or a relink, where a subtitle decoder waits for them, not past a
    /// spliced segment.
    pages: Option<Pages>,
    pages_due: bool,
    /// Units dropped as scrambled or encrypted, and bytes skipped between ADTS frames.
    scrambled: u64,
    adts_skipped: u64,
    /// The last unit taken in, and behind a restart for another track the one units read again
    /// are dropped up to.
    read: Option<Taken>,
    resume: Option<Taken>,
    /// The next unit's discontinuity is the restart's, not the stream's.
    quiet: bool,
    /// A unit was dropped here, the next one put out carries the discontinuity.
    owed: bool,
    /// The start of a DVB display set whose rest is in the next PES packets, its bytes in `carry`.
    split: Option<Split>,
    /// Its display sets come without an end segment, so none is waited for.
    endless: bool,
}

/// The stamp and the flags of a display set joined, and the time it goes out as it is past.
#[cfg(feature = "ts_demux")]
#[derive(Clone, Copy)]
struct Split {
    pts: u64,
    flags: BufferFlags,
    until: u64,
}

/// How far the clock goes past a display set without its end segment. Its rest arrives before its
/// stamp, and what moves the clock is stamped up to a second ahead of its arrival (ISO/IEC 13818-1
/// 2.4.2.6).
#[cfg(feature = "ts_demux")]
const SPLIT_WAIT_NS: u64 = 1_000_000_000;

#[cfg(feature = "ts_demux")]
enum Parked {
    Unit { pad: SrcPad, pts: Option<u64>, flags: BufferFlags, from: usize, to: usize },
    Format { pad: SrcPad, family: &'static str, rate: u32, channels: u32, dovi: Option<i64> },
}

#[cfg(feature = "ts_demux")]
#[derive(Default)]
struct Park {
    bytes: Vec<u8>,
    rows: VecDeque<Parked>,
}

/// The line left for a time base that so far only the units of `pid` from `byte` on are on, the
/// last unit placed there, its first and the stretch read again ahead of it.
#[cfg(feature = "ts_demux")]
#[derive(Clone, Copy)]
struct Left {
    pid: u16,
    byte: u64,
    last: Mark,
    first: Option<Mark>,
    again: u32,
}

/// A file's earliest decode time is zero across seeks. A segment mark with a `pts` anchors the next
/// decode time there. A new time base (PCR discontinuity, a 10 s step, DTS going back) resumes,
/// and a seek takes up the one read at its byte.
#[cfg(feature = "ts_demux")]
struct Clock {
    unwrap: Unwrapper,
    shift: i64,
    /// The time bases read in file bytes.
    spans: Spans,
    /// A stream time waiting for the first decode time behind a mark or a break.
    anchor: Option<u64>,
    /// The first decode time of a file in ticks, kept across seeks.
    origin: Option<i64>,
    sought: bool,
    last_ns: u64,
    stretch: u32,
    /// The last stretch given.
    top: u32,
    /// The last stretch a track began in with a unit far behind the clock.
    lone: u32,
    /// The stretch units were read again in up to where this one goes on.
    again: u32,
    broke: bool,
    /// The byte of a marked break, a unit that began ahead of it is on the time base before.
    breaks_at: Option<u64>,
    left: Option<Left>,
    /// The line the same track left before that and came back to since.
    older: Option<Left>,
    /// The track whose jump did not hold and the time of its last unit there. It jumps again where
    /// it is ahead of the others.
    strayed: Option<(u16, u64)>,
    marked: bool,
    /// The last unit placed, those handed out late aside, and the first of its line.
    placed: Option<Mark>,
    first: Option<Mark>,
    /// The furthest one ahead of a restart, up to there the time bases are the ones noted.
    passed: Option<Mark>,
    /// The byte of that until a flush.
    known: Option<u64>,
    /// The units read again since.
    heard: Heard,
    /// Furthest file byte reached contiguously from stream start.
    contiguous_end: u64,
    /// Whether the read goes on from that prefix on a time base read there. Else the time bases
    /// noted are tentative, gone when a seek lands in the prefix again.
    contiguous: bool,
    /// Target stream time and byte from the latest seek flush.
    seek_ns: Option<u64>,
    seek_byte: Option<u64>,
    /// Whether that time is the one of a unit read there.
    landed: bool,
    /// The byte of the first time base dropped since the index was told.
    forgot: Option<u64>,
    /// Raw presentation stamp of the first key stream unit behind the seek, the one at that time.
    aim: Option<u64>,
}

#[cfg(feature = "ts_demux")]
impl Clock {
    fn bump(&mut self) {
        self.top = self.top.wrapping_add(1).max(1);
        (self.stretch, self.again) = (self.top, 0);
    }

    /// Whether a track last read in `stretch` goes on in the one now.
    fn goes_on_in(&self, stretch: u32) -> bool {
        stretch == self.stretch || (self.again != 0 && stretch == self.again)
    }

    /// `(decode, presentation)` of a unit in stream ns by the time base read at its byte, as a
    /// bisection takes it.
    fn since_first(&self, unit: &PesUnit<'_>) -> Option<(i64, i64)> {
        let pts = unit.pts?;
        let dts = unit.dts.unwrap_or(pts);
        let span = self.spans.line(unit.offset, dts)?;
        Some((span.time(dts), span.time(pts)))
    }

    /// Where a unit begins that comes next, unknown until the first behind a break is placed.
    fn mark(&self) -> Option<Mark> {
        self.placed.filter(|_| !self.broke && self.breaks_at.is_none() && !self.sought)
    }

    /// The place of a unit handed out behind later ones, on the line it `began` on or else the one
    /// the clock is on. It moves no clock.
    fn place_held(
        &mut self,
        unit: &PesUnit<'_>,
        last_dts: &mut (u32, i64),
        began: Option<Mark>,
    ) -> Option<(u64, u64)> {
        let pts = unit.pts?;
        let jumped = self.left.is_some() || self.older.is_some();
        let healed = jumped && self.heal(unit, unit.dts.unwrap_or(pts), *last_dts);
        let began = began.filter(|_| !healed);
        let now = self.placed.filter(|now| unit.offset < now.byte)?;
        let stamps = (unit.dts.unwrap_or(pts), pts);
        // Read before the reader went back and ahead of both marks, on the line noted there. It
        // starts none.
        let ahead = |mark: Option<Mark>| mark.is_some_and(|mark| unit.offset < mark.byte);
        if self.known.is_some_and(|known| unit.offset <= known)
            && ahead(self.first)
            && (began.is_none() || ahead(began))
        {
            let (decode, present) = self.since_first(unit)?;
            return Some((decode.max(0) as u64, present.max(0) as u64));
        }
        let (shift, (decode, present)) = [began, self.first]
            .into_iter()
            .flatten()
            .find_map(|from| Some((from.shift_ns, from.held(now, stamps, last_dts)?)))?;
        let stamp = |ticks| ticks_ns(ticks).saturating_sub(shift).max(0) as u64;
        let (decode, present) = (stamp(decode), stamp(present));
        self.last_ns = self.last_ns.max(present);
        Some((decode, present))
    }

    /// The ticks of a unit more than a step off the clock of all tracks where its own track goes
    /// on there, as one a muxer held to the end of a pause does. The first of a track behind a
    /// seek has nothing to go on from, so one a stretch may lie far back.
    fn goes_on(&mut self, dts: u64, last_dts: (u32, i64)) -> Option<i64> {
        if self.sought || self.broke || self.anchor.is_some() || last_dts == (0, 0) {
            return None;
        }
        let shared = { self.unwrap }.unwrap(dts);
        if shared.step != Step::Discontinuity {
            return None;
        }
        if self.goes_on_in(last_dts.0) {
            let mut own = Unwrapper::for_timestamps();
            own.prime(last_dts.1);
            let own = own.unwrap(dts);
            return matches!(own.step, Step::Forward | Step::Rollover).then_some(own.ticks);
        }
        // None lies ahead of the start of the stream, there the clock broke.
        let back = self.unwrap.last().is_some_and(|last| shared.ticks < last)
            && ticks_ns(shared.ticks) >= self.shift;
        (back && std::mem::replace(&mut self.lone, self.stretch) != self.stretch)
            .then_some(shared.ticks)
    }

    /// Whether a unit of another track shows the time base last begun to be the stray stamp of one
    /// track. It began behind that and goes on where its track was, so the line left never ended.
    fn regain(&mut self, unit: &PesUnit<'_>, dts: u64, last_dts: (u32, i64)) {
        let other = |left: &mut Left| left.pid != unit.pid && left.byte < unit.offset;
        let Some(left) = self.left.take_if(other) else { return };
        let mut own = Unwrapper::for_timestamps();
        own.prime(last_dts.1);
        let goes_on = matches!(own.unwrap(dts).step, Step::Forward | Step::Rollover);
        let off = { self.unwrap }.unwrap(dts).step == Step::Discontinuity;
        let on = last_dts.0 == left.last.stretch || (left.again != 0 && last_dts.0 == left.again);
        if !(off && goes_on && on) {
            return;
        }
        let stray = self.placed;
        self.unwrap.prime(left.last.ticks);
        (self.last_ns, self.shift, self.stretch) =
            (left.last.ns, left.last.shift_ns, left.last.stretch);
        (self.placed, self.first, self.again) = (Some(left.last), left.first, left.again);
        let noted = self.spans.remove(left.byte);
        // what was read ahead of it was on the line that goes on
        self.forget(|_, _| noted.map(|span| Span { from: span.byte, ..span }));
        // The line left was dropped where the stray unit began ahead of it.
        let on = |span: Option<Span>| span.is_some_and(|span| span.shift_ns == left.last.shift_ns);
        let gone = noted.is_some() && !on(self.spans.at(left.last.byte));
        let begun = left.first.filter(|first| gone && first.shift_ns == left.last.shift_ns);
        if let Some(Mark { byte, ticks, shift_ns, .. }) = begun {
            self.spans.note(Span { byte, from: byte, ticks, shift_ns });
        }
        // Or that of a track still ahead of a break the others are past.
        if let Some(stray) = stray {
            let at = ticks_ns(stray.ticks).saturating_sub(stray.shift_ns).max(0) as u64;
            self.strayed = Some((left.pid, at));
            self.spans.lagged(stray.byte, stray.ticks.rem_euclid(TS_MODULUS as i64) as u64);
        }
    }

    /// Whether a unit of another track shows that a line one track left and came back to never
    /// ended, what that track was on since is this line then. Its last unit is placed on it anew.
    fn heal(&mut self, unit: &PesUnit<'_>, dts: u64, last_dts: (u32, i64)) -> bool {
        let other = |left: &mut Left| left.pid != unit.pid && left.byte < unit.offset;
        let mut own = Unwrapper::for_timestamps();
        own.prime(last_dts.1);
        let goes_on = matches!(own.unwrap(dts).step, Step::Forward | Step::Rollover);
        if !goes_on {
            // it left the line too
            self.left.take_if(other);
        }
        let on = |left: &Left| {
            last_dts.0 == left.last.stretch || (left.again != 0 && last_dts.0 == left.again)
        };
        let older = self.older.take_if(other).filter(|left| goes_on && on(left));
        let Some((Left { byte, last, first, again, .. }, placed)) = older.zip(self.placed) else {
            return false;
        };
        self.unwrap.prime(last.ticks);
        let ticks = self.unwrap.unwrap(placed.ticks.rem_euclid(TS_MODULUS as i64) as u64).ticks;
        let time = |ticks, shift_ns| ticks_ns(ticks).saturating_sub(shift_ns);
        let late = time(placed.ticks, placed.shift_ns).saturating_sub(time(ticks, last.shift_ns));
        let ns = placed.ns.saturating_add_signed(late.saturating_neg());
        (self.last_ns, self.shift, self.stretch) = (ns, last.shift_ns, last.stretch);
        self.placed = Some(Mark { byte: placed.byte, ticks, ns, ..last });
        (self.first, self.again, self.left) = (first, again, None);
        let from = byte.saturating_sub(1);
        self.forget(|spans, shift| {
            let gone = spans.drop_passed(from, placed.byte, shift);
            gone.map(|span| Span { from: span.byte, ..span })
        });
        true
    }

    /// The first unit behind a landing is at `byte`. On from the start again, what was read past
    /// the prefix was a guess and is read anew.
    fn landed(&mut self, byte: u64) {
        let end = self.contiguous_end;
        self.contiguous = byte <= end || self.seek_byte.is_some_and(|from| from <= end);
        if self.contiguous && self.passed.is_some_and(|mark| mark.byte > end) {
            (self.passed, self.known) = (None, None);
        }
    }

    /// Starts a tentative time base at the first unit behind a seek, stamped `dts`. The key stream
    /// is presented at the time sought, a sound that comes out first lies as far off as it does
    /// in the file.
    fn guess(&mut self, seek_ns: Option<u64>, dts: u64) {
        self.contiguous = false;
        self.unwrap.reset();
        let (first, half) = ((dts % TS_MODULUS) as i64, TS_MODULUS as i64 / 2);
        let shown = self.aim.map(|aim| congruent(first - half, aim));
        let near = |shown: &i64| (shown - first).abs() <= DEFAULT_MAX_STEP as i64;
        let ahead = shown.filter(near).map_or(0, |shown| ticks_ns(shown) - ticks_ns(first));
        let at = seek_ns.map_or(self.last_ns, |sought| sought.saturating_add_signed(-ahead));
        self.anchor.get_or_insert(at);
    }

    /// `(decode, presentation)` in stream time ns, `None` for a unit without timestamps. `file`
    /// when the unit's offset is a file byte.
    fn place(
        &mut self,
        unit: &PesUnit<'_>,
        (last_dts, prefix_ns): (&mut (u32, i64), &mut u64),
        lead_ns: u64,
        file: bool,
    ) -> Option<(u64, u64)> {
        let pts = unit.pts?;
        let dts = unit.dts.unwrap_or(pts);
        if self.older.is_none() || !self.heal(unit, dts, *last_dts) {
            self.regain(unit, dts, *last_dts);
        }
        if let Some(passed) = self.passed.filter(|_| file) {
            self.follow(unit.offset, dts, passed, *last_dts);
        }
        if std::mem::take(&mut self.sought) {
            let (seek_ns, landed) = (self.seek_ns.take(), std::mem::take(&mut self.landed));
            self.seek_byte = None;
            if file && self.contiguous {
                let end = self.contiguous_end;
                self.forget(|spans, _| spans.prune_after(end));
            }
            if self.broke {
                let byte = unit.offset;
                let read = byte <= self.contiguous_end;
                // One noted right here holds ahead of the prefix too.
                let here = || self.spans.at(byte).is_some_and(|span| span.byte == byte);
                if let Some(span) = (file && (read || here()))
                    .then(|| self.spans.break_at(byte, dts, None))
                    .and_then(|noted| noted.or_else(|| self.spans.crossed(None, byte, dts)))
                {
                    self.broke = false;
                    self.unwrap.prime(congruent(span.ticks - ORIGIN_SLACK, dts));
                    self.shift = span.shift_ns;
                } else {
                    self.broke = false;
                    self.guess(seek_ns, dts);
                }
            } else {
                // The congruent value at or past the start of the time base, less the slack.
                match self.spans.line(unit.offset, dts).filter(|_| file) {
                    Some(span) => {
                        let candidate_ticks = congruent(span.ticks - ORIGIN_SLACK, dts);
                        let candidate_ns = ticks_ns(candidate_ticks).saturating_sub(span.shift_ns);
                        let unvisited = unit.offset > self.contiguous_end;
                        let wrapped_forward = candidate_ticks.saturating_sub(span.ticks)
                            > (TS_MODULUS as i64 / 2)
                            && seek_ns.is_none_or(|target| {
                                (i128::from(candidate_ns) - i128::from(target)).abs()
                                    > WRAP_DOUBT_NS
                            });
                        let span_start_ns = i128::from(span.start());
                        let rel_ns = i128::from(candidate_ns) - span_start_ns;
                        let negative_reset = rel_ns < 0
                            && (rel_ns < -2_000_000_000
                                || seek_ns.is_some_and(|target| {
                                    i128::from(target) >= span_start_ns.max(0) + 1_000_000_000
                                }));
                        // Far past the time sought an unmarked break lies ahead of it. A byte
                        // sought by rate may be off by as much again.
                        let far = seek_ns.is_some_and(|target| {
                            let most = if landed { FAR_NS } else { target.max(15 * FAR_NS) };
                            i128::from(candidate_ns) - i128::from(target) > i128::from(most)
                        });
                        if unvisited && (wrapped_forward || negative_reset || far) {
                            self.guess(seek_ns, dts);
                        } else {
                            self.unwrap.prime(candidate_ticks);
                            self.shift = span.shift_ns;
                        }
                    }
                    None => {
                        if let Some(origin) = self.origin {
                            self.unwrap.prime(congruent(origin - ORIGIN_SLACK, dts));
                        }
                    }
                }
            }
        }
        // A tentative time base read over is a guess that was wrong, a break here is noted anew.
        // One read again was followed above, and one on this line was none.
        if let Some(placed) = self.placed.filter(|_| file && self.passed.is_none()) {
            let from = placed.byte.max(self.contiguous_end);
            self.forget(|spans, shift| spans.drop_passed(from, unit.offset, shift));
        }
        // The stamps need not show a break read before to a track not heard since a seek.
        let noted = self.placed.filter(|_| file && unit.offset <= self.contiguous_end);
        let noted = noted
            .and_then(|placed| self.spans.crossed(Some(placed.byte), unit.offset, dts))
            .filter(|span| span.shift_ns != self.shift);
        self.broke |= noted.is_some();
        if let Some(ticks) = self.goes_on(dts, *last_dts) {
            if self.unwrap.last().is_some_and(|last| ticks < last) {
                *last_dts = (self.stretch, ticks);
                let mut own = Unwrapper::for_timestamps();
                own.prime(ticks);
                let stamp = |ticks| ticks_ns(ticks).saturating_sub(self.shift).max(0) as u64;
                return Some((stamp(ticks), stamp(own.unwrap(pts).ticks)));
            }
            self.unwrap.prime(ticks);
        }
        let mut placed = self.unwrap.unwrap(dts);
        let late = placed.ticks.saturating_add(REORDER_SLACK);
        // One not heard since a seek is held to the start of the stream, and past the prefix to
        // its last unit there.
        let ahead = || {
            let last = if self.contiguous { *prefix_ns as i64 } else { 0 };
            file && unit.offset > self.contiguous_end
                && (ticks_ns(placed.ticks) < self.shift
                    || ticks_ns(late).saturating_sub(self.shift) < last)
        };
        let on = self.goes_on_in(last_dts.0);
        let behind = *last_dts != (0, 0) && if on { late < last_dts.1 } else { ahead() };
        let told = std::mem::take(&mut self.broke);
        let broke = told || placed.step == Step::Discontinuity || behind;
        if broke && self.anchor.is_none() {
            // The line before is over, its last units come as they did.
            let begun = self.spans.at(unit.offset).map_or(0, |span| span.byte);
            let begins = |span: &Span| span.byte >= begun;
            if let Some(span) = (file && unit.offset <= self.contiguous_end)
                .then(|| self.spans.break_at(unit.offset, dts, Some(self.shift)).filter(begins))
                .and_then(|found| found.or(noted))
            {
                self.unwrap.prime(congruent(span.ticks - ORIGIN_SLACK, dts));
                placed = self.unwrap.unwrap(dts);
                self.shift = span.shift_ns;
                self.bump();
            } else {
                let jumped = placed.step == Step::Discontinuity && !told;
                let back = |left: &Left| {
                    let mut line = Unwrapper::for_timestamps();
                    line.prime(left.last.ticks);
                    left.pid == unit.pid && line.unwrap(dts).step != Step::Discontinuity
                };
                self.older = self.left.filter(|left| jumped && back(left));
                self.left = self.placed.filter(|_| jumped).map(|last| Left {
                    pid: unit.pid,
                    byte: unit.offset,
                    last,
                    first: self.first,
                    again: self.again,
                });
                // Another track met the break first and may have taken it for a step back.
                // One not heard since a seek was read before it.
                let goes_on = file && self.contiguous && unit.offset > self.contiguous_end;
                let own = if self.goes_on_in(last_dts.0) {
                    ticks_ns(last_dts.1).saturating_sub(self.shift).max(0) as u64
                } else if goes_on {
                    *prefix_ns
                } else {
                    let own = self.strayed.filter(|strayed| strayed.0 == unit.pid);
                    own.map_or(0, |strayed| strayed.1)
                };
                self.anchor = Some(self.last_ns.max(own));
            }
        }
        let decode = ticks_ns(placed.ticks);
        if let Some(stream) = self.anchor.take() {
            let lands = stream.saturating_add(if self.marked { lead_ns } else { 0 });
            self.marked = false;
            self.shift = decode.saturating_sub(i64::try_from(lands).unwrap_or(i64::MAX));
            self.bump();
            if file && (self.contiguous || unit.offset > self.contiguous_end) {
                self.spans.note(Span {
                    byte: unit.offset,
                    from: self.placed.map_or(unit.offset, |placed| placed.byte),
                    ticks: placed.ticks,
                    shift_ns: self.shift,
                });
                // The last one up to there, what was read behind it was on the wrong line.
                let last = |passed: &Mark| {
                    unit.offset <= passed.byte
                        && self.spans.at(passed.byte).is_some_and(|s| s.byte == unit.offset)
                };
                if self.passed.as_ref().is_some_and(last) {
                    (self.passed, self.known) = (None, None);
                }
            }
        }
        *last_dts = (self.stretch, placed.ticks);
        self.origin.get_or_insert(placed.ticks);
        let present = ticks_ns(self.unwrap.unwrap(pts).ticks);
        // Prime at the decode time, which ascends.
        self.unwrap.prime(placed.ticks);
        let stamp = |ns: i64| ns.saturating_sub(self.shift).max(0) as u64;
        let (decode, present) = (stamp(decode), stamp(present));
        self.last_ns = present;
        // One that came sooner from behind it was the last of the line before.
        let sooner = self.placed.filter(|sooner| file && broke && unit.offset < sooner.byte);
        if let Some(sooner) = sooner {
            self.forget(|spans, shift| spans.drop_passed(unit.offset, sooner.byte, shift));
        }
        let mark = Mark {
            byte: unit.offset,
            ticks: placed.ticks,
            ns: present,
            shift_ns: self.shift,
            stretch: self.stretch,
        };
        self.placed = Some(mark);
        self.first = self.first.filter(|first| first.shift_ns == mark.shift_ns).or(Some(mark));
        if file && self.contiguous && unit.offset >= self.contiguous_end {
            (self.contiguous_end, *prefix_ns) = (unit.offset, decode);
        }
        Some((decode, present))
    }

    /// Drops time bases by `of`, the keyframes read on them are to go too. One stored ahead of the
    /// unit a time base was noted at is among them.
    fn forget(&mut self, of: impl FnOnce(&mut Spans, i64) -> Option<Span>) {
        let Some(gone) = of(&mut self.spans, self.shift) else { return };
        let first = gone.byte.min(gone.from.saturating_add(1));
        self.forgot = Some(self.forgot.map_or(first, |byte| byte.min(first)));
    }

    /// Takes up the time base noted for a unit read again, or behind them the one the read was on.
    fn follow(&mut self, byte: u64, dts: u64, passed: Mark, last_dts: (u32, i64)) {
        if byte > passed.byte {
            self.unwrap.prime(passed.ticks);
            // a step back right behind it is seen against the units of then, if on this line
            self.again = if self.shift == passed.shift_ns { self.stretch } else { 0 };
            (self.last_ns, self.shift, self.stretch) = (passed.ns, passed.shift_ns, passed.stretch);
            (self.passed, self.sought) = (None, false);
            return;
        }
        let step = { self.unwrap }.unwrap(dts).step;
        let jumped = self.sought || step == Step::Discontinuity;
        let last = self.placed.filter(|_| !self.sought).map(|mark| mark.byte);
        let lone = self.lone;
        let goes_on = jumped && self.goes_on(dts, last_dts).is_some();
        // asked again where it is placed
        self.lone = lone;
        let Some(span) = self.spans.again((byte, dts), last, passed.byte, jumped && !goes_on)
        else {
            return;
        };
        // A break an earlier landing behind it did not know of, what came then was on this line.
        let missed = |last| self.heard.since(last) && self.spans.at(last) == Some(span);
        if jumped && last.is_some_and(missed) {
            (self.passed, self.known) = (None, None);
            return;
        }
        (self.shift, self.sought) = (span.shift_ns, false);
        if jumped {
            self.unwrap.prime(congruent(span.ticks - ORIGIN_SLACK, dts));
            self.bump();
        }
    }

    /// The read goes on somewhere else, on the time base noted there.
    fn afresh(&mut self) {
        // Same time base, so no stream is behind itself.
        (self.sought, self.broke, self.first) = (true, false, None);
        (self.breaks_at, self.left, self.older, self.strayed) = (None, None, None, None);
        (self.placed, self.passed, self.known) = (None, None, None);
        self.bump();
    }

    /// The reader goes back, what is read again stays on the line it is on.
    fn back(&mut self) {
        (self.first, self.heard) = (None, Heard::default());
        let ahead = |mark: &Mark| self.passed.is_none_or(|passed| passed.byte < mark.byte);
        self.passed = self.placed.filter(ahead).or(self.passed);
        self.known = self.passed.map(|passed| passed.byte);
        // Same time base, so the track read again is not behind itself.
        (self.sought, self.broke, self.breaks_at) = (true, false, None);
        (self.left, self.older, self.strayed) = (None, None, None);
        (self.seek_ns, self.seek_byte, self.aim, self.landed) = (None, None, None, false);
        self.bump();
    }
}

/// A read over a clock break between the start and the target of a seek, for the time base behind
/// it. Nothing of it goes out, the seek bisects on from there.
#[cfg(feature = "ts_demux")]
struct Hop {
    hunt: Hunt,
    planned: SeekTarget,
    from: u64,
    until: u64,
}

/// One sink pad, one src pad per elementary stream.
#[cfg(feature = "ts_demux")]
pub struct TsDemux {
    /// Read at preroll for the program map and kept past it, for the first read or a seek ahead
    /// of that.
    head: Vec<u8>,
    /// Whether that map holds from the first byte on.
    early: bool,
    /// The program to play. `None` is the one [`pick::Pick`] finds.
    program: Option<u16>,
    limits: Limits,
    demux: Option<Demux>,
    tracks: Vec<Track>,
    clock: Clock,
    park: Park,
    feeding: Option<(Memory, usize)>,
    /// At the end, what does not fit a slot goes out in its own allocation.
    ending: bool,
    /// First decode time in the head and the earliest stream's first one, in ticks.
    opening: Option<(i64, i64)>,
    /// The program played, found at preroll, its PCR_PID, and the PIDs its streams moved from
    /// and to in the piece being read.
    number: u16,
    pcr_pid: u16,
    moved: Vec<(u16, u16)>,
    grown: Grown,
    heads: Option<Arc<AacHeads>>,
    /// Rate off the key stream's units, bytes against stamps.
    measured: rate::ByteRate,
    teller: rate::Teller,
    /// Demuxer anomalies since start, the first logged at warn.
    anomalies: u64,
    /// The windows of a pulled input.
    input: Feed,
    /// The first pull reset of a run reads from the start, one behind a seek or any later one is
    /// a seek or a restart.
    paired: bool,
    /// A pulled seek bisecting for its landing, and the probe out.
    bisect: Option<(Bisect, SeekTarget)>,
    probe: Option<u64>,
    /// From a bisected seek until the keyframe it starts at came.
    hunt: Option<Hunt>,
    hop: Option<Hop>,
    hops: u32,
    rejoined: Option<Rejoin>,
    /// A flush came for a seek and the pull did not start over for it yet.
    seeking: bool,
    /// The byte the reader started at last.
    began: u64,
}

#[cfg(feature = "ts_demux")]
impl TsDemux {
    pub const IN: SinkPad = SinkPad(0);

    /// `head` has to reach past the first PAT and PMT, a few kilobytes, and may be cut anywhere.
    #[allow(clippy::disallowed_methods)] // once per element
    pub fn new(head: Vec<u8>) -> Self {
        Self {
            head,
            early: false,
            program: None,
            limits: limits(),
            demux: None,
            tracks: Vec::new(),
            clock: Clock {
                unwrap: Unwrapper::for_timestamps(),
                shift: 0,
                spans: Spans::default(),
                anchor: None,
                origin: None,
                sought: false,
                last_ns: 0,
                stretch: 1,
                top: 1,
                lone: 0,
                again: 0,
                broke: false,
                breaks_at: None,
                left: None,
                older: None,
                strayed: None,
                marked: false,
                placed: None,
                first: None,
                passed: None,
                known: None,
                heard: Heard::default(),
                contiguous_end: 0,
                contiguous: true,
                seek_ns: None,
                seek_byte: None,
                landed: false,
                forgot: None,
                aim: None,
            },
            park: Park::default(),
            feeding: None,
            measured: rate::ByteRate::default(),
            teller: rate::Teller::default(),
            ending: false,
            opening: None,
            number: 0,
            pcr_pid: PID_NONE,
            moved: Vec::with_capacity(usize::from(limits().max_streams_per_program)),
            grown: Grown::new(),
            heads: None,
            anomalies: 0,
            input: Feed::new(WINDOW, WINDOW_DEPTH),
            paired: false,
            bisect: None,
            probe: None,
            hunt: None,
            hop: None,
            hops: 0,
            rejoined: None,
            seeking: false,
            began: 0,
        }
    }

    #[must_use]
    pub fn with_heads(mut self, heads: Arc<AacHeads>) -> Self {
        self.heads = Some(heads);
        self
    }

    /// For the index's proportional estimate past its last entry and a pulled seek's bisection.
    #[must_use]
    pub fn with_len(mut self, len: u64) -> Self {
        self.grown.file_len = Some(len);
        self.input.set_end(Some(len));
        self
    }

    /// A file an opener found lasts `ns`, published from the start so a seek ahead of what was
    /// read is estimated on the file's mean rate.
    #[must_use]
    pub fn with_duration(mut self, ns: u64) -> Self {
        self.grown.duration = (ns > 0).then_some(ns);
        self
    }

    #[must_use]
    pub fn program(mut self, number: u16) -> Self {
        self.program = Some(number);
        self
    }

    fn failed(ctx: &Ctx, error: TsError) -> Error {
        Error::element_failed(ctx.element(), error)
    }

    /// With something parked already everything parks behind it, so the order holds.
    fn put(
        ctx: &mut Ctx,
        park: &mut Park,
        exact: bool,
        pad: SrcPad,
        pts: Option<u64>,
        flags: BufferFlags,
        bytes: &[u8],
    ) {
        if bytes.is_empty() {
            return;
        }
        if park.rows.is_empty() && Self::write(ctx, exact, pad, pts, flags, bytes) {
            return;
        }
        let from = park.bytes.len();
        park.bytes.extend_from_slice(bytes);
        park.rows.push_back(Parked::Unit { pad, pts, flags, from, to: park.bytes.len() });
    }

    /// False when the budget is spent. A unit no pool budget serves is reported and dropped.
    fn write(
        ctx: &mut Ctx,
        exact: bool,
        pad: SrcPad,
        pts: Option<u64>,
        flags: BufferFlags,
        bytes: &[u8],
    ) -> bool {
        let mut buf = match exact {
            true => match ctx.alloc_exact(bytes.len()) {
                Some(buf) => buf,
                None => {
                    let (element, error) = (ctx.element(), ctx.exact_refused(bytes.len()));
                    ctx.post(BusMessage::Warning { element, error });
                    return true;
                }
            },
            false => match ctx.try_alloc_sized(bytes.len()) {
                Ok(Some(buf)) => buf,
                Ok(None) => return false,
                Err(e) => {
                    let element = ctx.element();
                    ctx.post(BusMessage::Warning {
                        element,
                        error: Error::element_failed(element, e),
                    });
                    return true;
                }
            },
        };
        buf.memory.as_mut_full()[..bytes.len()].copy_from_slice(bytes);
        buf.memory.set_len(bytes.len());
        buf.pts = pts.map_or(Timestamp::NONE, Timestamp);
        buf.flags = flags;
        ctx.out(pad).push(buf);
        true
    }

    fn announce(
        ctx: &mut Ctx,
        park: &mut Park,
        pad: SrcPad,
        family: &'static str,
        (rate, channels): (u32, u32),
        dovi: Option<i64>,
    ) {
        if !park.rows.is_empty() {
            return park.rows.push_back(Parked::Format { pad, family, rate, channels, dovi });
        }
        match (rate, channels) {
            (0, _) => match dovi {
                Some(d) => ctx.announce_format(
                    pad,
                    family,
                    &[(profluens_video::color::FIELD_DOVI, ValueDesc::Int(d))],
                ),
                None => ctx.announce_format(pad, family, &[]),
            },
            (rate, 0) => {
                ctx.announce_format(pad, family, &[("rate", ValueDesc::Int(i64::from(rate)))])
            }
            (rate, channels) => ctx.announce_format(
                pad,
                family,
                &[
                    ("rate", ValueDesc::Int(i64::from(rate))),
                    ("channels", ValueDesc::Int(i64::from(channels))),
                ],
            ),
        }
    }

    /// Put out what is parked, in order. False while the pool is still dry.
    fn unpark(&mut self, ctx: &mut Ctx) -> bool {
        let exact = self.ending;
        while let Some(row) = self.park.rows.front() {
            match *row {
                Parked::Unit { pad, pts, flags, from, to } => {
                    if !Self::write(ctx, exact, pad, pts, flags, &self.park.bytes[from..to]) {
                        return false;
                    }
                }
                Parked::Format { pad, family, rate, channels, dovi } => {
                    self.park.rows.pop_front();
                    Self::announce(ctx, &mut Park::default(), pad, family, (rate, channels), dovi);
                    continue;
                }
            }
            self.park.rows.pop_front();
        }
        self.park.bytes.clear();
        true
    }

    fn publish(ctx: &Ctx, grown: &mut Grown) {
        ctx.publish_index(grown.index().led_from(0));
    }

    #[allow(clippy::too_many_arguments)]
    fn on_unit(
        ctx: &mut Ctx,
        tracks: &mut [Track],
        clock: &mut Clock,
        park: &mut Park,
        grown: &mut Grown,
        (measured, teller): (&mut rate::ByteRate, &mut rate::Teller),
        heads: Option<&AacHeads>,
        exact: bool,
        (hunt, hops): (&mut Option<Hunt>, bool),
        unit: &PesUnit<'_>,
    ) {
        // Read again behind the landing further back.
        if hunt.as_ref().is_some_and(Hunt::missed) {
            return;
        }
        let file = grown.placed == Placed::File;
        tracks.iter_mut().for_each(|track| track.began = track.began.or(clock.mark()));
        let Some(track) = tracks.iter_mut().find(|track| track.pid == unit.pid) else { return };
        let Some(pad) = track.pad else { return };
        let mut bits = unit.flags;
        if std::mem::take(&mut track.quiet) {
            bits &= !UF_DISCONTINUITY;
        }
        if clock.sought && file && unit.pts.is_some() {
            clock.landed(unit.offset);
        }
        clock.broke |= clock.breaks_at.take_if(|at| *at <= unit.offset).is_some();
        // Read again behind a restart for another track, it went out the first time.
        let ns = clock.since_first(unit).map(|at| at.0);
        if let Some(dts) = unit.dts.or(unit.pts).filter(|_| clock.passed.is_some()) {
            clock.heard.on(unit.offset, dts);
        }
        if track.resume.is_some_and(|last| last.covers(unit.offset, ns)) {
            // The clock goes over it, it would step where the next one comes.
            if clock.passed.is_none() {
                _ = clock.place(
                    unit,
                    (&mut track.last_dts, &mut track.prefix_ns),
                    track.lead_ns,
                    file,
                );
            }
            return;
        }
        let before = (track.resume, track.read);
        (track.resume, track.read) = (None, Some(Taken::on(track.read, unit.offset, ns)));
        // Not in the clear, nothing downstream can use it.
        if unit.flags & (UF_SCRAMBLED | UF_ENCRYPTED) != 0 {
            if track.scrambled == 0 {
                log!(&*ctx, Level::Warn, "scrambled", pid = unit.pid, at = unit.offset);
            }
            track.scrambled += 1;
            track.owed = true;
            return;
        }
        let stamps = clock.place_held(unit, &mut track.last_dts, track.began).or_else(|| {
            clock.place(unit, (&mut track.last_dts, &mut track.prefix_ns), track.lead_ns, file)
        });
        track.began = clock.mark();
        if let Some(byte) = clock.forgot.take()
            && grown.forget(byte)
        {
            Self::publish(ctx, grown);
        }
        if hops {
            (track.resume, track.read) = before;
            return;
        }
        // Paid by this unit even where it brings a break of its own.
        let broke = std::mem::take(&mut track.owed) || bits & UF_DISCONTINUITY != 0;
        let mut flags = if broke { BufferFlags::DISCONT } else { BufferFlags::empty() };
        let keys = grown.keys(unit.pid);
        // Every unit of audio decodes alone.
        let mut entry = keys;
        if track.kind == StreamKind::Video {
            track.need_key |= broke;
            let key = match track.codec {
                // The first slice is read only where the flag does not say.
                Codec::H264 | Codec::Hevc => {
                    let hevc = track.codec == Codec::Hevc;
                    bits & UF_RANDOM_ACCESS != 0
                        || ((track.need_key || keys)
                            && es::starts_with_key(unit.payload, hevc) == Some(true))
                }
                // The picture header leads the unit, behind at most the sequence and GOP headers,
                // and says more than the optional flag muxers set unevenly.
                _ => {
                    let mpeg4 = track.codec == Codec::Mpeg4Visual;
                    es::starts_intra(unit.payload, mpeg4) == Some(true)
                }
            };
            entry = keys && key;
            if let Some(h) = hunt.as_mut().filter(|h| h.video() == Some(track.stream))
                && clock
                    .since_first(unit)
                    .map_or(key, |(decode, present)| h.see(unit.offset, decode, present, key))
            {
                *hunt = None;
            }
            if track.need_key {
                if !key {
                    log!(&*ctx, Level::Trace, "unit_before_key", pid = unit.pid, at = unit.offset);
                    track.owed = broke;
                    // it did not go out, a landing further back may read it again
                    (track.resume, track.read) = before;
                    return;
                }
                track.need_key = false;
                flags |= BufferFlags::KEYFRAME;
            } else if key {
                flags |= BufferFlags::KEYFRAME;
            }
        }
        if let Some((_, present)) = stamps.filter(|_| entry) {
            let settled = clock.contiguous && grown.settle(present, unit.offset);
            if grown.keyframe(present, unit.offset) || settled {
                Self::publish(ctx, grown);
            }
        }
        if hunt.as_ref().is_some_and(Hunt::missed) {
            return;
        }
        if let Some((decode, _)) = stamps.filter(|_| keys) {
            grown.read_on(decode);
        }
        // Measured at the key unit's byte, so neither feeding ahead nor other streams move it.
        if let Some((_, present)) =
            stamps.filter(|_| grown.key.is_some_and(|key| key.pid == unit.pid))
        {
            measured.note(unit.offset, Timestamp(present));
            let rate = measured.rate();
            teller.tell_at(ctx, Self::IN, Timestamp(present), |_| rate);
        }
        if track.codec == Codec::AacAdts {
            return Self::on_adts(
                ctx,
                track,
                park,
                heads,
                exact,
                pad,
                stamps.map(|s| s.1),
                flags,
                unit.payload,
            );
        }
        if !track.started {
            track.started = true;
            Self::announce(ctx, park, pad, track.family, (0, 0), track.dovi);
        }
        if let Some(pages) = track.pages.filter(|_| std::mem::take(&mut track.pages_due)) {
            Self::put(ctx, park, exact, pad, stamps.map(|s| s.1), BufferFlags::HEADER, &pages);
        }
        if track.codec == Codec::DvbSubtitle {
            let now = clock.last_ns;
            return Self::on_dvb(ctx, track, park, exact, now, stamps.map(|s| s.1), flags, unit);
        }
        Self::put(ctx, park, exact, pad, stamps.map(|s| s.1), flags, unit.payload);
    }

    /// The PES packets of one stamp hold one display set (EN 300 743), which goes out whole.
    #[allow(clippy::too_many_arguments)]
    fn on_dvb(
        ctx: &mut Ctx,
        track: &mut Track,
        park: &mut Park,
        exact: bool,
        now: u64,
        pts: Option<u64>,
        flags: BufferFlags,
        unit: &PesUnit<'_>,
    ) {
        let field = unit.payload;
        let found = es::dvb_segments(field);
        if let Some(split) = track.split.as_mut() {
            match found {
                Some((end, whole))
                    if pts == Some(split.pts) && track.carry.len() + end <= es::DVB_SET_MAX =>
                {
                    split.flags |= flags;
                    track.carry.extend_from_slice(&field[2..end]);
                    if whole {
                        Self::let_go(ctx, track, park, exact);
                    }
                    return;
                }
                _ => {
                    track.endless = true;
                    Self::let_go(ctx, track, park, exact);
                }
            }
        }
        match (found, pts) {
            (Some((end, false)), Some(pts)) if !track.endless => {
                let until = pts.max(now).saturating_add(SPLIT_WAIT_NS);
                track.carry.extend_from_slice(&field[..end]);
                track.split = Some(Split { pts, flags, until });
            }
            _ => {
                track.endless &= !found.is_some_and(|(_, whole)| whole);
                if let Some(pad) = track.pad {
                    Self::put(ctx, park, exact, pad, pts, flags, field);
                }
            }
        }
    }

    /// The display set a track holds goes out as far as it came.
    fn let_go(ctx: &mut Ctx, track: &mut Track, park: &mut Park, exact: bool) {
        let Some(split) = track.split.take() else { return };
        // the end marker
        track.carry.push(0xFF);
        if let Some(pad) = track.pad {
            Self::put(ctx, park, exact, pad, Some(split.pts), split.flags, &track.carry);
        }
        track.carry.clear();
    }

    /// The PES stamp is the first frame starting in it (2.4.3.7), the rest follow by duration.
    #[allow(clippy::too_many_arguments)]
    fn on_adts(
        ctx: &mut Ctx,
        track: &mut Track,
        park: &mut Park,
        heads: Option<&AacHeads>,
        exact: bool,
        pad: SrcPad,
        pts: Option<u64>,
        flags: BufferFlags,
        mut data: &[u8],
    ) {
        if flags.contains(BufferFlags::DISCONT) {
            track.carry.clear();
            track.run = None;
        }
        if !track.carry.is_empty() {
            let need = Adts::parse(&track.carry).map(|h| h.frame_len);
            let need = match need {
                Some(need) => need,
                None => {
                    let take = (7 - track.carry.len().min(7)).min(data.len());
                    track.carry.extend_from_slice(&data[..take]);
                    data = &data[take..];
                    if track.carry.len() < 7
                        && track.carry[0] == 0xFF
                        && (track.carry.len() < 2 || track.carry[1] & 0xF0 == 0xF0)
                    {
                        return;
                    }
                    Adts::parse(&track.carry).map_or(0, |header| header.frame_len)
                }
            };
            let take = need.saturating_sub(track.carry.len()).min(data.len());
            track.carry.extend_from_slice(&data[..take]);
            data = &data[take..];
            let carry = std::mem::take(&mut track.carry);
            if need != 0 && carry.len() == need {
                Self::adts_frame(ctx, track, park, heads, exact, pad, flags, &carry);
            }
            track.carry = carry;
            if track.carry.len() < need {
                return;
            }
            track.carry.clear();
        }
        if let Some(pts) = pts {
            track.run = Some((pts, 0));
        }
        while !data.is_empty() {
            let Some(h) = Adts::parse(data) else {
                // The tail of a packet may hold the start of a header.
                if data.len() < 7 && data[0] == 0xFF {
                    track.carry.extend_from_slice(data);
                    return;
                }
                if track.adts_skipped == 0 {
                    log!(&*ctx, Level::Warn, "adts_resync", pid = track.pid);
                }
                track.adts_skipped += 1;
                data = &data[1..];
                continue;
            };
            if h.frame_len > data.len() {
                track.carry.extend_from_slice(data);
                return;
            }
            Self::adts_frame(ctx, track, park, heads, exact, pad, flags, &data[..h.frame_len]);
            data = &data[h.frame_len..];
        }
    }

    /// Payload goes out behind the AudioSpecificConfig on the first frame or a change.
    #[allow(clippy::too_many_arguments)]
    fn adts_frame(
        ctx: &mut Ctx,
        track: &mut Track,
        park: &mut Park,
        heads: Option<&AacHeads>,
        exact: bool,
        pad: SrcPad,
        flags: BufferFlags,
        frame: &[u8],
    ) {
        let Some(h) = Adts::parse(frame) else { return };
        if !track.started || track.adts != Some(h.key()) {
            (track.started, track.adts) = (true, Some(h.key()));
            Self::announce(ctx, park, pad, track.family, (h.rate(), h.channels()), None);
            let from = track.run.map(|run| run.0);
            Self::put(ctx, park, exact, pad, from, BufferFlags::HEADER, &h.config());
            if let Some(heads) = heads {
                heads.put(track.label, from, h.config());
            }
        }
        let stamp = track.run.map(|(base, samples)| {
            base.saturating_add((u128::from(samples) * 1_000_000_000 / u128::from(h.rate())) as u64)
        });
        let payload = frame.get(h.header_len..h.frame_len).unwrap_or(&[]);
        Self::put(ctx, park, exact, pad, stamp, flags | BufferFlags::KEYFRAME, payload);
        track.run = track.run.map(|(base, samples)| (base, samples + u64::from(h.samples())));
    }

    /// With `ctx` the units in progress are whole and go out, without, behind a seek, they drop.
    fn break_stream(&mut self, ctx: Option<&mut Ctx>) {
        // A flush resets a subtitle decoder, a spliced segment does not.
        let flushed = ctx.is_none();
        match ctx {
            Some(ctx) => self.feed(ctx, &[], true),
            None => {
                if let Some(demux) = self.demux.as_mut() {
                    demux.discontinuity();
                }
            }
        }
        for track in &mut self.tracks {
            (track.started, track.run, track.began) = (false, None, None);
            track.need_key = track.kind == StreamKind::Video;
            track.pages_due |= flushed;
            track.carry.clear();
            track.split = None;
            (track.read, track.resume, track.quiet, track.owed) = (None, None, false, false);
        }
        self.clock.placed = None;
    }

    /// The first bytes of a file come, units ahead of its program map are read by the head's.
    fn know(&mut self, data: &[u8]) {
        let file = self.early && self.grown.placed == Placed::File && !data.is_empty();
        if let Some(demux) = self.demux.as_mut().filter(|_| file)
            && demux.stats().bytes == 0
            && demux.programs().is_empty()
        {
            let at = demux.position();
            demux.learn(&self.head);
            demux.set_position(at);
        }
    }

    /// Behind a seek a packet at a time up to the start of a key stream unit, its stamp is known
    /// ahead of the unit and of any sound that ends sooner.
    fn feed(&mut self, ctx: &mut Ctx, mut data: &[u8], end: bool) {
        self.know(data);
        while self.clock.seek_ns.is_some() && self.clock.aim.is_none() && !data.is_empty() {
            let (packet, rest) = data.split_at(data.len().min(PACKET_LEN));
            self.feed_piece(ctx, packet, false);
            let (demux, key) = (self.demux.as_ref(), self.grown.key);
            self.clock.aim = demux.zip(key).and_then(|(demux, key)| demux.begun(key.pid));
            data = rest;
        }
        if end || !data.is_empty() {
            self.feed_piece(ctx, data, end);
        }
    }

    fn feed_piece(&mut self, ctx: &mut Ctx, data: &[u8], end: bool) {
        let Self {
            demux,
            tracks,
            clock,
            park,
            grown,
            ending,
            heads,
            measured,
            teller,
            anomalies,
            number,
            pcr_pid,
            moved,
            hunt,
            hop,
            ..
        } = self;
        let hops = hop.is_some();
        let heads = heads.as_deref();
        let Some(demux) = demux.as_mut() else { return };
        let exact = *ending;
        if end {
            demux.finish();
        }
        let mut rest = data;
        while let Some(event) = demux.poll(&mut rest) {
            match event {
                crate::mpegts::Event::Pes(unit) => {
                    Self::on_unit(
                        ctx,
                        tracks,
                        clock,
                        park,
                        grown,
                        (measured, teller),
                        heads,
                        exact,
                        (&mut *hunt, hops),
                        &unit,
                    );
                    let now = clock.last_ns;
                    let late = |t: &&mut Track| t.split.is_some_and(|split| split.until < now);
                    for track in tracks.iter_mut().filter(late) {
                        track.endless = true;
                        Self::let_go(ctx, track, park, exact);
                    }
                }
                // Another program's PCR is another time base (2.4.4.9), it moves nothing played.
                crate::mpegts::Event::Pcr { discontinuity: true, pid, offset, .. }
                    if pid == *pcr_pid =>
                {
                    log!(&*ctx, Level::Debug, "pcr_break", pid = pid, at = offset);
                    if clock.passed.is_none_or(|passed| offset > passed.byte) {
                        clock.breaks_at.get_or_insert(offset);
                    }
                }
                crate::mpegts::Event::Pat { version, programs, .. } => {
                    log!(&*ctx, Level::Debug, "pat", version = version, programs = programs.len());
                }
                crate::mpegts::Event::Pmt { program, streams } => {
                    let (of, version) = (program.number, program.version);
                    let n = streams.len();
                    log!(&*ctx, Level::Debug, "pmt", program = of, version = version, streams = n);
                    if of == *number {
                        *pcr_pid = program.pcr_pid;
                        let from = moved.len();
                        follow(tracks, streams, moved);
                        for &(old_pid, new_pid) in &moved[from..] {
                            if new_pid == PID_NONE {
                                log!(&*ctx, Level::Info, "pid_dropped", from = old_pid);
                            } else {
                                log!(&*ctx, Level::Info, "pid_moved", from = old_pid, to = new_pid);
                            }
                        }
                    }
                }
                crate::mpegts::Event::Anomaly(a) => {
                    // A unit without a stamp is legal and common, so neither warns nor counts.
                    let legal = a.kind == crate::mpegts::AnomalyKind::PesTimestamp;
                    let level = if legal || *anomalies > 0 { Level::Trace } else { Level::Warn };
                    let (kind, pid, at, detail) = (a.kind.name(), a.pid, a.offset, a.detail);
                    log!(&*ctx, level, "anomaly", kind = kind, pid = pid, at = at, detail = detail);
                    *anomalies += u64::from(!legal);
                }
                _ => {}
            }
        }
        if end {
            tracks.iter_mut().for_each(|track| Self::let_go(ctx, track, park, exact));
        }
        // From the next feed, what was read past the map in this one is lost.
        if !moved.is_empty() {
            for &(old_pid, _) in moved.iter() {
                if old_pid != PID_NONE
                    && !tracks.iter().any(|track| track.pid == old_pid && track.pad.is_some())
                {
                    demux.select(old_pid, false);
                }
            }
            for (_, new_pid) in moved.drain(..) {
                if new_pid != PID_NONE {
                    let on = tracks.iter().any(|track| track.pid == new_pid && track.pad.is_some());
                    demux.select(new_pid, on);
                }
            }
            if let Some(key) = grown.key.as_mut()
                && let Some(track) = tracks.iter().find(|track| track.stream == key.stream)
            {
                key.pid = track.pid;
            }
        }
    }

    /// With `restart` the source went back for the track and the demuxer reads on from there.
    fn relink(&mut self, ctx: &Ctx, pad: SrcPad, on: bool, restart: Option<SeekTarget>) {
        let Some(at) =
            self.tracks.iter().position(|track| ctx.stream_pad(track.stream) == Some(pad))
        else {
            return;
        };
        if let Some(target) = restart.filter(|_| on) {
            self.rejoin(ctx, at, pad, target);
            self.clock.seek_byte = Some(self.began);
        }
        let track = &mut self.tracks[at];
        track.pad = on.then_some(pad);
        (track.started, track.run, track.began) = (false, None, None);
        (track.need_key, track.owed) = (track.kind == StreamKind::Video, false);
        track.pages_due = on;
        track.carry.clear();
        track.split = None;
        if let Some(demux) = self.demux.as_mut()
            && track.pid != PID_NONE
        {
            demux.select(track.pid, on);
        }
        let gone = track.stream;
        self.grown.rekey(key_of(&self.tracks));
        let hopping = self.hop.as_mut().map(|hop| &mut hop.hunt);
        if let Some(hunt) = self.hunt.as_mut().or(hopping).filter(|_| !on) {
            let next = |t: &&Track| t.pad.is_some() && t.need_key;
            hunt.leave(gone, self.tracks.iter().find(next).map(|t| t.stream));
        }
    }

    /// The track drops what it parked for a full pool, it was read ahead of the restart and
    /// would go out first and again when read. The other tracks keep theirs and drop what they
    /// read again up to their last unit, what was in progress is read again whole.
    fn rejoin(&mut self, ctx: &Ctx, at: usize, pad: SrcPad, target: SeekTarget) {
        let old = self.tracks[at].pad;
        let gone = |row: &Parked| match *row {
            Parked::Unit { pad: of, .. } | Parked::Format { pad: of, .. } => {
                of == pad || Some(of) == old
            }
        };
        self.park.rows.retain(|row| !gone(row));
        self.rejoined = self.rejoin_for(ctx, at, target);
        self.began = target.to_byte;
        self.read_again(at);
        for track in &mut self.tracks {
            track.resume = track.resume.map(Taken::whole);
        }
        self.input.restart(self.began);
        // Nothing of a break read over went out, the reader may land far ahead of it.
        if self.hop.is_some() {
            self.clock.afresh();
        }
        (self.bisect, self.probe, self.hunt, self.hop) = (None, None, None, None);
        if let Some(demux) = self.demux.as_mut()
            && self.grown.placed != Placed::Segments
        {
            self.grown.jump(demux.position(), Some(self.began));
            demux.set_position(self.began);
        }
    }

    /// How a pulled restart at `target` for track `at` goes.
    fn rejoin_for(&self, ctx: &Ctx, at: usize, target: SeekTarget) -> Option<Rejoin> {
        let track = &self.tracks[at];
        let video = (track.kind == StreamKind::Video).then_some(track.stream);
        let sought = self
            .seeking
            .then(|| (ctx.presentation_point().unwrap_or(target.at), self.grown.video()));
        let hunt = self.hunt.as_ref().or(self.hop.as_ref().map(|hop| &hop.hunt));
        let mut rejoin = Rejoin::new(target, video, self.rejoined, hunt, sought)
            .filter(|_| ctx.pulls(Self::IN))?;
        let reader = self.demux.as_ref().map_or(0, Demux::position);
        for (n, track) in self.tracks.iter().enumerate() {
            if n != at && track.pad.is_some() {
                let last = track.read.or(track.resume).map_or(self.began, |last| last.byte);
                rejoin.hold(track.kind, last, reader);
            }
        }
        Some(rejoin)
    }

    /// Reading goes back for track `at`, the others drop what they read again.
    fn read_again(&mut self, at: usize) {
        for (n, track) in self.tracks.iter_mut().enumerate() {
            let on = track.pad.is_some();
            track.resume = track.read.or(track.resume).filter(|_| on && n != at);
            (track.read, track.quiet) = (None, on || n == at);
            if n == at && track.split.take().is_some() {
                track.carry.clear();
            }
        }
        self.feeding = None;
        if let Some(demux) = self.demux.as_mut() {
            demux.discontinuity();
        }
        self.clock.back();
    }
}

/// Each track whose PID the new map `streams` left out or gave to another stream type follows
/// the stream of its type at its place among that type's streams, onto a PID no other track reads.
/// Tracks without a replacement are detached to `PID_NONE`. `(from, to)` per change.
#[cfg(feature = "ts_demux")]
fn follow(tracks: &mut [Track], streams: &[StreamInfo], moved: &mut Vec<(u16, u16)>) {
    let start = moved.len();
    for (index, track) in tracks.iter_mut().enumerate() {
        if track.pid == PID_NONE {
            continue;
        }
        let kept = streams
            .iter()
            .any(|stream| stream.pid == track.pid && stream.stream_type == track.stream_type);
        if kept {
            continue;
        }
        let old_pid = track.pid;
        track.pid = PID_NONE;
        track.need_key = track.kind == StreamKind::Video;
        (track.run, track.read, track.resume, track.split) = (None, None, None, None);
        track.carry.clear();
        if let Ok(slot) = u16::try_from(index) {
            moved.push((old_pid, slot));
        }
    }
    for entry in &mut moved[start..] {
        let index = usize::from(entry.1);
        let stream_type = tracks[index].stream_type;
        let nth = usize::from(tracks[index].nth);
        let replacement = streams
            .iter()
            .filter(|stream| stream.stream_type == stream_type)
            .map(|stream| stream.pid)
            .nth(nth)
            .filter(|&pid| pid != PID_NONE && !tracks.iter().any(|other| other.pid == pid));
        if let Some(new_pid) = replacement {
            tracks[index].pid = new_pid;
            entry.1 = new_pid;
        } else {
            entry.1 = PID_NONE;
        }
    }
    for index in 0..tracks.len() {
        if tracks[index].pid != PID_NONE {
            continue;
        }
        let stream_type = tracks[index].stream_type;
        let nth = usize::from(tracks[index].nth);
        let replacement = streams
            .iter()
            .filter(|stream| stream.stream_type == stream_type)
            .map(|stream| stream.pid)
            .nth(nth)
            .filter(|&pid| pid != PID_NONE && !tracks.iter().any(|other| other.pid == pid));
        if let Some(new_pid) = replacement {
            tracks[index].pid = new_pid;
            moved.push((PID_NONE, new_pid));
        }
    }
}

/// The first linked video stream, else the first linked audio stream.
#[cfg(feature = "ts_demux")]
fn key_of(tracks: &[Track]) -> Option<Key> {
    let linked = |kind: StreamKind| tracks.iter().find(|t| t.pad.is_some() && t.kind == kind);
    let track = linked(StreamKind::Video).or_else(|| linked(StreamKind::Audio))?;
    Some(Key { pid: track.pid, stream: track.stream, video: track.kind == StreamKind::Video })
}

/// From the subtitling_descriptor `crate::mpegts` read, `None` without one, so every page decodes.
#[cfg(feature = "ts_demux")]
fn pages_of(info: &StreamInfo) -> Option<Pages> {
    let (c, a) = (info.composition_page.to_be_bytes(), info.ancillary_page.to_be_bytes());
    let pages = [c[0], c[1], a[0], a[1], info.subtitling_type];
    (info.codec == Codec::DvbSubtitle && pages != [0; 5]).then_some(pages)
}

#[cfg(feature = "ts_demux")]
#[derive(Default)]
struct Found {
    streams: Vec<StreamInfo>,
    seen: Vec<(u16, i64)>,
    clock: Option<Unwrapper>,
    opening: Option<(i64, i64)>,
    /// MPEG-1 or MPEG-2 video by the first sequence header, under either stream type.
    mpeg12: Vec<(u16, Codec)>,
}

#[cfg(feature = "ts_demux")]
impl Found {
    /// Takes a unit of the program played in the head.
    #[allow(clippy::disallowed_methods)] // once per element
    fn unit(&mut self, unit: &PesUnit<'_>) {
        let at = self.streams.iter().position(|s| s.pid == unit.pid);
        let mpeg12 = at
            .map(|at| self.streams[at].codec)
            .is_some_and(|codec| matches!(codec, Codec::Mpeg1Video | Codec::Mpeg2Video));
        if mpeg12
            && !self.mpeg12.iter().any(|(pid, _)| *pid == unit.pid)
            && let Some(mpeg1) = es::sequence_is_mpeg1(unit.payload)
        {
            let codec = if mpeg1 { Codec::Mpeg1Video } else { Codec::Mpeg2Video };
            self.mpeg12.push((unit.pid, codec));
        }
        // One unwrapper, so all streams share a timeline.
        let stamp = unit.dts.or(unit.pts).filter(|_| at.is_some());
        if let Some(raw) = stamp.filter(|_| !self.seen.iter().any(|(pid, _)| *pid == unit.pid)) {
            let ticks = self.clock.get_or_insert_with(Unwrapper::for_timestamps).unwrap(raw).ticks;
            self.seen.push((unit.pid, ticks));
            let (first, least) = self.opening.unwrap_or((ticks, ticks));
            self.opening = Some((first, least.min(ticks)));
        }
    }
}

#[cfg(feature = "ts_demux")]
impl Element for TsDemux {
    fn desc(&self) -> &'static ElementDesc {
        &DESC
    }

    #[allow(clippy::disallowed_methods)] // once per element
    fn preroll(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        let number = self
            .program
            .or_else(|| pick::program_of(&self.head))
            .ok_or_else(|| Self::failed(ctx, TsError::NoProgram))?;
        let config = Config { limits: self.limits, select_all: true };
        let mut probe = Demux::new(config).map_err(|e| Self::failed(ctx, TsError::Config(e)))?;
        probe.only(number);
        self.early = probe.learn(&self.head);
        let Some(program) = probe.programs().iter().find(|program| program.mapped) else {
            return Err(Self::failed(ctx, TsError::NoSuchProgram { number }));
        };
        self.pcr_pid = program.pcr_pid;
        let mut found = Found { streams: probe.streams(program).to_vec(), ..Found::default() };
        // Past the map by what a lock on the packets ahead of it takes.
        let mapped_by = probe.position() as usize + PIECE;
        if !self.early {
            probe.reset();
        }
        probe.finish();
        let mut rest = &self.head[..];
        while let Some(event) = probe.poll(&mut rest) {
            if let crate::mpegts::Event::Pes(unit) = event {
                found.unit(&unit);
            }
        }
        self.head.truncate(mapped_by);
        self.head.shrink_to_fit();
        ctx.will_index();
        self.opening = found.opening;
        self.number = number;
        self.tracks.clear();
        for (at, info) in found.streams.iter().enumerate() {
            let same = |s: &&StreamInfo| s.stream_type == info.stream_type;
            let nth = found.streams[..at].iter().filter(same).count().min(255) as u8;
            let (pid, stream_type) = (info.pid, info.stream_type);
            if info.encryption != Encryption::None {
                log!(&*ctx, Level::Warn, "stream_encrypted", pid = pid, stream_type = stream_type);
                continue;
            }
            let told = found.mpeg12.iter().find(|(pid, _)| *pid == info.pid).map(|(_, c)| *c);
            let codec = told.unwrap_or(info.codec);
            let (family, kind) = family_of(codec);
            if info.codec == Codec::Unknown {
                log!(&*ctx, Level::Warn, "stream_unknown", pid = pid, stream_type = stream_type);
            } else {
                log!(
                    &*ctx,
                    Level::Info,
                    "stream",
                    pid = pid,
                    family = family,
                    stream_type = stream_type
                );
            }
            let language = crate::mpegts::language_str(info).unwrap_or("");
            // H.222.0 Table 2-61 audio_type, EN 300 468 Table 26 hard of hearing subtitling_type.
            let role = Disposition {
                hearing_impaired: info.audio_type == 2
                    || (0x20..=0x25).contains(&info.subtitling_type),
                visual_impaired: info.audio_type == 3,
                ..Disposition::MAIN
            };
            let stream = ctx.add_stream(Stream {
                kind,
                codec: family,
                language: language.into(),
                title: "".into(),
                default: true,
                forced: false,
                disposition: role,
                channels: 0,
                duration: Timestamp::NONE,
                sparse: kind.sparse(),
                name: format!("src_{}", info.pid).into(),
                offers: &SRC_OFFERS,
            });
            self.tracks.push(Track {
                pid: info.pid,
                label: info.pid,
                stream_type: info.stream_type,
                nth,
                codec,
                family,
                kind,
                stream,
                pad: None,
                started: false,
                need_key: kind == StreamKind::Video,
                adts: None,
                carry: Vec::with_capacity(es::ADTS_FRAME_MAX),
                split: None,
                endless: false,
                run: None,
                last_dts: (0, 0),
                prefix_ns: 0,
                began: None,
                lead_ns: {
                    let first = found
                        .seen
                        .iter()
                        .find(|(pid, _)| *pid == info.pid)
                        .map(|(_, ticks)| *ticks);
                    let least = found.opening.map(|(_, least)| least);
                    first
                        .zip(least)
                        .map_or(0, |(first, least)| ticks_ns(first - least).max(0) as u64)
                },
                dovi: (kind == StreamKind::Video)
                    .then(|| {
                        profluens_video::dovi::DoviConfig::from_ts_descriptor(
                            &info.dovi[..usize::from(info.dovi_len)],
                        )
                        .ok()
                    })
                    .flatten()
                    .map(profluens_video::dovi::DoviConfig::pack),
                pages: pages_of(info),
                pages_due: true,
                scrambled: 0,
                adts_skipped: 0,
                read: None,
                resume: None,
                quiet: false,
                owed: false,
            });
            if info.dovi_len > 0 && self.tracks.last().is_some_and(|t| t.dovi.is_none()) {
                log!(&*ctx, Level::Warn, "dovi_config_bad", pid = pid, bytes = info.dovi_len);
            }
        }
        log!(
            &*ctx,
            Level::Info,
            "opened",
            program = number,
            streams = found.streams.len(),
            tracks = self.tracks.len(),
            timed = found.opening.is_some(),
        );
        match self.tracks.is_empty() && !found.streams.is_empty() {
            true => Err(Self::failed(ctx, TsError::Encrypted)),
            false => Ok(()),
        }
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        let config = Config { limits: self.limits, select_all: false };
        let mut demux = Demux::new(config).map_err(|e| Self::failed(ctx, TsError::Config(e)))?;
        demux.only(self.number);
        for track in &mut self.tracks {
            track.pid = track.label;
            track.pad = ctx.stream_pad(track.stream).filter(|pad| ctx.pad_linked(*pad));
            demux.select(track.pid, track.pad.is_some());
            track.prefix_ns = 0;
        }
        self.demux = Some(demux);
        self.grown.placed = Placed::File;
        self.grown.rekey(key_of(&self.tracks));
        self.grown.open();
        self.clock.unwrap.reset();
        self.clock.spans.clear();
        (self.clock.shift, self.clock.anchor, self.clock.origin) = (0, Some(0), None);
        if let Some((first, least)) = self.opening {
            self.clock.unwrap.prime(first);
            (self.clock.shift, self.clock.anchor, self.clock.origin) =
                (ticks_ns(least), None, Some(least));
            let span = Span { byte: 0, from: 0, ticks: least, shift_ns: ticks_ns(least) };
            self.clock.spans.note(span);
        }
        (self.clock.sought, self.clock.last_ns, self.clock.broke, self.clock.marked) =
            (false, 0, false, false);
        (self.clock.breaks_at, self.clock.left) = (None, None);
        (self.clock.older, self.clock.strayed) = (None, None);
        (self.clock.placed, self.clock.passed, self.clock.known) = (None, None, None);
        (
            self.clock.contiguous_end,
            self.clock.contiguous,
            self.clock.seek_ns,
            self.clock.seek_byte,
            self.clock.aim,
        ) = (0, true, None, None, None);
        (self.feeding, self.ending, self.anomalies) = (None, false, 0);
        (self.paired, self.rejoined, self.seeking, self.began) = (false, None, false, 0);
        (self.bisect, self.probe, self.hunt, self.hop) = (None, None, None, None);
        self.input.restart(0);
        ctx.want_ranges(Self::IN);
        self.park.rows.clear();
        self.park.bytes.clear();
        self.break_stream(None);
        if let Some(ns) = self.grown.duration {
            ctx.set_duration(ns);
        }
        Self::publish(ctx, &mut self.grown);
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        if let Some(from) = ctx.pull_reset(Self::IN) {
            self.restart_pull(ctx, from);
        }
        match ctx.pulls(Self::IN) {
            true => Ok(self.pull(ctx, &mut inputs)),
            false => self.take_in(ctx, &mut inputs),
        }
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        self.on_event(ctx, event)
    }

    fn stop(&mut self, _ctx: &mut Ctx) {
        (self.demux, self.feeding) = (None, None);
        (self.bisect, self.probe, self.hunt, self.hop) = (None, None, None, None);
        self.park.rows.clear();
        self.park.bytes.clear();
    }
}

#[cfg(feature = "ts_demux")]
impl TsDemux {
    /// The run's counts, and each drop kept quiet past its first.
    fn log_end(&self, ctx: &Ctx) {
        if let Some(st) = self.demux.as_ref().map(Demux::stats) {
            let (packets, units) = (st.packets, st.pes_units);
            let anomalies = crate::mpegts::anomaly_total(st);
            let scrambled = st.scrambled_packets;
            log!(
                ctx,
                Level::Info,
                "eos",
                packets = packets,
                units = units,
                anomalies = anomalies,
                scrambled = scrambled,
            );
        }
        for t in self.tracks.iter().filter(|t| t.scrambled > 0 || t.adts_skipped > 0) {
            let (pid, scrambled, skipped) = (t.pid, t.scrambled, t.adts_skipped);
            log!(
                ctx,
                Level::Warn,
                "dropped",
                pid = pid,
                scrambled = scrambled,
                adts_bytes = skipped
            );
        }
    }

    fn take_in(&mut self, ctx: &mut Ctx, inputs: &mut Inputs<'_>) -> Result<Flow, Error> {
        loop {
            // Fed only while output leaves, so a slow consumer backs up into the queue ahead.
            if !self.unpark(ctx) {
                ctx.hold_end();
                return Ok(Flow::Ok);
            }
            let (memory, at) = match self.feeding.take() {
                Some(feeding) => feeding,
                None => {
                    let Some(buf) = inputs.pop() else { return Ok(Flow::Ok) };
                    if buf.flags.contains(BufferFlags::DISCONT) {
                        let segment = buf.flags.contains(BufferFlags::SEGMENT);
                        log!(&*ctx, Level::Debug, "discont", segment = segment);
                        self.break_stream(segment.then_some(&mut *ctx));
                        self.grown.jump(0, None);
                    }
                    if buf.flags.contains(BufferFlags::SEGMENT) {
                        log!(&*ctx, Level::Debug, "segment", pts = buf.pts);
                        self.grown.placed = Placed::Segments;
                        if let Some(stream) = buf.pts.nanos() {
                            self.clock.unwrap.reset();
                            (self.clock.anchor, self.clock.sought, self.clock.broke) =
                                (Some(stream), false, false);
                            (self.clock.marked, self.clock.breaks_at) = (true, None);
                            (self.clock.left, self.clock.older) = (None, None);
                            self.clock.strayed = None;
                        }
                    }
                    (buf.memory, 0)
                }
            };
            let end = (at + PIECE).min(memory.len());
            self.feed(ctx, &memory.data()[at..end], false);
            if end < memory.len() {
                self.feeding = Some((memory, end));
            }
        }
    }

    /// Windows in file order once no bisection is out, each fed in pieces as output leaves.
    fn pull(&mut self, ctx: &mut Ctx, inputs: &mut Inputs<'_>) -> Flow {
        self.ask_probe(ctx);
        if self.bisect.is_none() {
            self.hunt = self.hunt.take().filter(|hunt| hunt.video().is_some());
        }
        let mut held = false;
        loop {
            if self.hunt.as_ref().is_some_and(Hunt::missed) {
                self.hunt_on(ctx);
            }
            let read = self.demux.as_ref().map_or(0, Demux::position);
            if self.hop.as_ref().is_some_and(|hop| read >= hop.until) {
                self.hopped(ctx);
            }
            if !self.unpark(ctx) {
                held = true;
                break;
            }
            if let Some((memory, at)) = self.feeding.take() {
                let end = (at + PIECE).min(memory.len());
                self.feed(ctx, &memory.data()[at..end], false);
                if end < memory.len() {
                    self.feeding = Some((memory, end));
                }
                continue;
            }
            match self.input.take(ctx, Self::IN, inputs) {
                Some(Fed::Window { buf, .. }) if self.bisect.is_none() => {
                    self.feeding = Some((buf.memory, 0));
                }
                // read before the seek's landing is known
                Some(Fed::Window { .. }) => {}
                Some(Fed::Aside { tag: PROBE_TAG, buf }) => {
                    if let (Some((bisect, _)), Some(at)) = (&mut self.bisect, self.probe.take()) {
                        bisect.served(at, buf.memory.data());
                    }
                    self.ask_probe(ctx);
                }
                Some(Fed::Aside { .. }) => {}
                None if self.hop.is_some() && self.input.ended() => {
                    self.feed(ctx, &[], true);
                    self.hopped(ctx);
                }
                None if self.hunt.is_some() && self.bisect.is_none() && self.input.ended() => {
                    self.feed(ctx, &[], true);
                    self.hunt.iter_mut().for_each(Hunt::end);
                }
                None => break,
            }
        }
        match (held, self.bisect.is_some()) {
            (_, true) => {}
            (true, false) => ctx.hold_end(),
            (false, false) => {
                self.input.hold_end(self.hunt.is_some() || self.hop.is_some());
                self.input.ask(ctx, Self::IN)
            }
        }
        Flow::Ok
    }

    fn restart_pull(&mut self, ctx: &mut Ctx, from: SeekTarget) {
        (self.bisect, self.probe, self.hunt, self.seeking) = (None, None, None, false);
        (self.hop, self.hops) = (None, 0);
        let mut to_byte = from.to_byte;
        let rejoin = self.rejoined.filter(|_| ctx.pulls(Self::IN));
        if std::mem::replace(&mut self.paired, true) || rejoin.is_some() {
            let point = ctx.presentation_point().unwrap_or(from.at).nanos();
            let target = rejoin.map(|rejoin| rejoin.target).or(point);
            let hunts = rejoin.is_none_or(|rejoin| rejoin.hunts);
            // one that plays on needs no keyframe
            let waits = |of: &u32| {
                self.tracks.iter().any(|t| t.stream == *of && t.pad.is_some() && t.need_key)
            };
            let video = rejoin.and_then(|rejoin| rejoin.video).filter(waits);
            let video = video.or(self.grown.video().filter(waits)).filter(|_| hunts);
            // A keyframe read is known here before the index out says so.
            let read = target
                .filter(|_| ctx.pulls(Self::IN) && rejoin.is_none())
                .filter(|_| video == self.grown.video() && self.grown.placed == Placed::File)
                .and_then(|target| self.grown.read_key(target));
            if let Some((byte, ns)) = read {
                (to_byte, self.clock.seek_ns) = (byte, Some(ns));
            }
            let target = target.filter(|_| read.is_none());
            let hunt = target.filter(|_| ctx.pulls(Self::IN)).and_then(|target| {
                let near = video == self.grown.video().filter(|_| hunts)
                    && self.grown.near_key(from.to_byte, from.at.nanos()?, target);
                let back = if hunts { self.grown.back() } else { REORDER };
                (!near).then(|| Hunt::new(target, back, video))
            });
            let most = rejoin.map_or(u64::MAX, |rejoin| rejoin.most);
            // One that joined ahead of all units behind a seek, the seek starts over whole.
            let anew = rejoin.is_none() || self.tracks.iter().all(|track| track.resume.is_none());
            self.bisect_for(hunt, from, most, anew);
            self.hunt = self.hunt.take().filter(|_| hunts);
            let bisect = self.bisect.is_some();
            log!(&*ctx, Level::Debug, "seek", target = from.at, at = from.to_byte, bisect = bisect);
        }
        if self.bisect.is_none() {
            self.land(to_byte);
        }
    }

    /// Bisects ahead of `most` for where the hunt aims, without a bisection there is none. Behind
    /// it an unread time base may hold the same stamps, `checked` it looks for one ahead too.
    fn bisect_for(&mut self, hunt: Option<Hunt>, from: SeekTarget, most: u64, checked: bool) {
        let bisect = hunt.as_ref().and_then(|hunt| self.bisector(hunt, most));
        let bisect = bisect.map(|plain| if checked { plain.checked() } else { plain });
        self.bisect = bisect.map(|bisect| (bisect, from));
        self.hunt = hunt.filter(|_| self.bisect.is_some());
    }

    fn bisector(&self, hunt: &Hunt, most: u64) -> Option<Bisect> {
        let len = self.grown.file_len.filter(|len| *len > 0)?;
        let key = self.grown.key.filter(|_| self.grown.placed == Placed::File)?;
        let hunted = self.tracks.iter().find(|t| Some(t.stream) == hunt.video());
        let pid = hunted.map_or(key.pid, |track| track.pid);
        let size = self.demux.as_ref()?.packet_size()?;
        let (lo, hi) = self.grown.bracket(hunt.aim(), hunt.target(), len);
        let (span, next) = self.clock.spans.around(hunt.aim())?;
        let floor = lo.max(span.byte);
        // Up to there the units of this track may be on the line before.
        let lo = floor.max(span.from);
        // Aimed at the start it lands there, more than the first unit may share its stamp.
        let hi = if hunt.aim() == 0 { floor } else { hi.min(next.unwrap_or(len)).min(most) };
        let bounds = (if lo < hi { lo } else { floor }, hi);
        let base = Base { origin: span.ticks, slack: ORIGIN_SLACK };
        let target = span.since(hunt.aim());
        Some(Bisect::new(base, pid, size, target, bounds, len).landing_from(floor))
    }

    /// The hunt missed. It lands further back, else the read goes on for the next keyframe.
    fn hunt_on(&mut self, ctx: &Ctx) {
        let Some(mut hunt) = self.hunt.take() else { return };
        let (from, further) = (hunt.landing(), hunt.further());
        log!(ctx, Level::Debug, "seek_missed", target = from.at, further = further);
        let at = self.tracks.iter().position(|t| Some(t.stream) == hunt.video());
        let Some(at) = at.filter(|_| further) else { return };
        self.read_again(at);
        (self.tracks[at].need_key, self.tracks[at].began) = (true, None);
        let most = hunt.until();
        self.bisect_for(Some(hunt), from, most, false);
    }

    fn ask_probe(&mut self, ctx: &mut Ctx) {
        let Some((bisect, from)) = &self.bisect else { return };
        if self.probe.is_some() {
            return;
        }
        let (step, from, floor) = (bisect.step(), *from, bisect.floor());
        match step {
            // A pool that cannot hold the probe never will, so the seek lands as planned.
            seek::Step::Probe { len, .. } if u64::from(len) > ctx.pool_stats().bytes_budget => {
                log!(&*ctx, Level::Warn, "seek_probe_unread", bytes = len, at = from.to_byte);
                self.land(from.to_byte);
            }
            seek::Step::Probe { at, len } => {
                match self.input.aside(ctx, Self::IN, at, len, PROBE_TAG) {
                    true => self.probe = Some(at),
                    false => ctx.wake_within(std::time::Duration::from_millis(1)),
                }
            }
            seek::Step::Break { last, next } if self.hops < HOPS_MAX && self.hunt.is_some() => {
                let sought = self.landing_ns(last, floor);
                let hunt = self.hunt.take();
                self.bisect = None;
                self.hops += 1;
                let size = self.demux.as_ref().and_then(Demux::packet_size);
                let ahead = HOP_PACKETS * size.map_or(PACKET_LEN, framed_len) as u64;
                let at = last.at.saturating_sub(ahead).max(floor);
                log!(&*ctx, Level::Debug, "seek_break", at = next, last = last.at, from = at);
                self.go_to(at, sought);
                // short parts follow each other
                let until = next.saturating_add(u64::from(WINDOW)).max(at.saturating_add(HOP_READ));
                self.hop = hunt.map(|hunt| Hop { hunt, planned: from, from: at, until });
            }
            // It reads on from the last unit ahead of the break.
            seek::Step::Break { last, .. } => self.land_on(ctx, Some(last), floor),
            seek::Step::Land(landing) => self.land_on(ctx, landing, floor),
        }
    }

    /// The stream time of a unit found by bisecting from `floor` on.
    fn landing_ns(&self, landing: Landing, floor: u64) -> Option<u64> {
        let span = self.clock.spans.at(floor)?;
        let ticks = span.ticks.saturating_add(landing.ticks);
        Some(ticks_ns(ticks).saturating_sub(span.shift_ns).max(0) as u64)
    }

    /// Nothing taken in stays, the read goes on at `at`, that of `ns` in the stream.
    fn go_to(&mut self, at: u64, ns: Option<u64>) {
        self.break_stream(None);
        self.feeding = None;
        self.clock.afresh();
        (self.clock.seek_ns, self.clock.seek_byte, self.clock.aim) = (ns, Some(at), None);
        self.clock.landed = false;
        self.input.restart(at);
        if let Some(demux) = self.demux.as_mut() {
            demux.set_position(at);
        }
    }

    /// A break was read over. The seek bisects again with the time base behind it, or without a
    /// look for breaks where the clock took it for none.
    fn hopped(&mut self, ctx: &mut Ctx) {
        let Some(Hop { hunt, planned, from, until }) = self.hop.take() else { return };
        let noted = self.clock.spans.at(until).is_some_and(|span| span.byte > from);
        self.go_to(planned.to_byte, Some(hunt.target()));
        self.bisect_for(Some(hunt), planned, u64::MAX, noted);
        match self.bisect.is_some() {
            true => self.ask_probe(ctx),
            false => self.land(planned.to_byte),
        }
    }

    /// Lands at a unit found, `None` where none of the key stream lies at or before the aim past
    /// the lower bound `floor`.
    fn land_on(&mut self, ctx: &Ctx, landing: Option<Landing>, floor: u64) {
        let at_start = landing.is_none() && floor <= self.clock.contiguous_end;
        // The time of the unit it lands at, the entry planned from may be far off it.
        let sought = landing.and_then(|landing| self.landing_ns(landing, floor));
        self.clock.seek_ns = sought.or(self.clock.seek_ns);
        self.clock.landed = sought.is_some();
        let probes = self.bisect.as_ref().map_or(0, |(bisect, _)| bisect.probes());
        let Landing { at, ticks } = landing.unwrap_or(Landing { at: floor, ticks: 0 });
        log!(ctx, Level::Debug, "seek_landed", at = at, ticks = ticks, probes = probes);
        self.land(at);
        if at_start {
            self.clock.seek_byte = Some(floor);
        }
    }

    /// The packet size and the program map from the head, where the run has not read them.
    fn learn(&mut self) {
        let Some(demux) = self.demux.as_mut() else { return };
        if !demux.programs().iter().any(|p| p.mapped && p.number == self.number) {
            demux.learn(&self.head);
            demux.discontinuity();
        }
    }

    /// The reader starts at `at`, or where a track that joined needs it to.
    fn land(&mut self, at: u64) {
        let at = self.rejoined.take().map_or(at, |rejoin| rejoin.most.min(at));
        (self.bisect, self.began) = (None, at);
        self.hunt = self.hunt.take().and_then(|mut hunt| hunt.land(at).then_some(hunt));
        self.input.restart(at);
        self.grown.jump(0, Some(at));
        self.clock.seek_byte = Some(at);
        if let Some(demux) = self.demux.as_mut() {
            demux.set_position(at);
        }
    }

    fn on_event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        match event {
            Event::Eos => {
                self.ending = true;
                if let Some((memory, at)) = self.feeding.take() {
                    self.feed(ctx, &memory.data()[at..], false);
                }
                self.feed(ctx, &[], true);
                self.unpark(ctx);
                if self.grown.end() {
                    Self::publish(ctx, &mut self.grown);
                }
                self.log_end(ctx);
            }
            Event::FlushStart => {
                self.measured.clear();
                self.teller.restart();
                if self.grown.unpublished() {
                    Self::publish(ctx, &mut self.grown);
                }
                self.break_stream(None);
                (self.bisect, self.probe, self.hunt, self.hop) = (None, None, None, None);
                (self.clock.seek_ns, self.clock.seek_byte, self.clock.aim) = (None, None, None);
                self.clock.landed = false;
                if self.grown.placed != Placed::Segments {
                    let target = ctx.seek_target();
                    let at = target.map_or(0, |t| t.to_byte);
                    log!(&*ctx, Level::Debug, "flush", seek = target.is_some(), at = at);
                    self.grown.placed = if target.is_some() { Placed::File } else { Placed::Lost };
                    let from = self.demux.as_ref().map_or(0, Demux::position);
                    self.grown.jump(from, target.map(|t| t.to_byte));
                    (self.rejoined, self.seeking) = (None, target.is_some());
                    self.clock.seek_ns = target.and_then(|seek| seek.at.nanos());
                    self.clock.seek_byte = target.map(|seek| seek.to_byte);
                    self.clock.landed = false;
                    if let Some(target) = target {
                        self.learn();
                        (self.paired, self.began) = (true, target.to_byte);
                        if self.clock.origin.is_none()
                            && let Some(target_ns) = target.at.nanos()
                        {
                            self.clock.anchor = Some(target_ns);
                        }
                        if let Some(demux) = self.demux.as_mut() {
                            demux.set_position(target.to_byte);
                        }
                    }
                }
                (self.feeding, self.ending) = (None, false);
                self.park.rows.clear();
                self.park.bytes.clear();
                self.clock.afresh();
            }
            Event::SrcLinked { pad, on, restart } => self.relink(ctx, *pad, *on, *restart),
            _ => {}
        }
        Ok(())
    }
}

/// The most programs one PAT section lists.
#[cfg(feature = "ts_demux")]
const PROGRAMS_MAX: u16 = ((PSI_SECTION_MAX - 12) / 4) as u16;

/// What the demuxer and an opener of the same file read the program [`pick::Pick`] found with,
/// told to the [`Demux`] by [`Demux::only`].
#[cfg(feature = "ts_demux")]
pub fn limits() -> Limits {
    Limits { max_programs: 1, max_streams_per_program: 32, max_pes_pids: 16, ..Limits::default() }
}

/// Each ADTS stream's AudioSpecificConfig in `head` by pad name `src_<pid>`, from its first frame.
#[cfg(feature = "ts_demux")]
#[allow(clippy::disallowed_methods)] // once per lane
pub fn aac_configs(head: &[u8]) -> Vec<(Box<str>, [u8; 2])> {
    let Ok(mut probe) = Demux::new(Config { limits: limits(), select_all: true }) else {
        return Vec::new();
    };
    let Some(number) = pick::program_of(head) else { return Vec::new() };
    probe.only(number);
    let early = probe.learn(head);
    let Some(program) = probe.programs().iter().find(|program| program.mapped) else {
        return Vec::new();
    };
    let streams = probe.streams(program).iter();
    let aac: Vec<u16> = streams.filter(|s| s.codec == Codec::AacAdts).map(|s| s.pid).collect();
    let mut found: Vec<(u16, [u8; 2])> = Vec::new();
    if !early {
        probe.reset();
    }
    probe.finish();
    let mut rest = head;
    while let Some(event) = probe.poll(&mut rest) {
        if let crate::mpegts::Event::Pes(unit) = event
            && aac.contains(&unit.pid)
            && !found.iter().any(|(pid, _)| *pid == unit.pid)
            && let Some(h) = Adts::parse(unit.payload)
        {
            found.push((unit.pid, h.config()));
        }
    }
    found.into_iter().map(|(pid, config)| (format!("src_{pid}").into(), config)).collect()
}

#[cfg(feature = "ts_demux")]
const HEADS_KEPT: usize = 8;

/// Configs a demuxer put out with the stream time they apply from, seeded by [`aac_configs`],
/// so a decoder joining behind a branch gets the right one ([`AacHeads::at`]).
#[cfg(feature = "ts_demux")]
#[derive(Debug, Default)]
pub struct AacHeads {
    said: std::sync::Mutex<Vec<Said>>,
}

/// `None` stream time for a seed or an unstamped config.
#[cfg(feature = "ts_demux")]
type Said = (u16, Option<u64>, [u8; 2]);

#[cfg(feature = "ts_demux")]
impl AacHeads {
    #[allow(clippy::disallowed_methods)] // once per lane
    pub fn of(head: &[u8]) -> Arc<AacHeads> {
        let seeds = aac_configs(head)
            .into_iter()
            .filter_map(|(pad, config)| Some((AacHeads::pid(&pad)?, None, config)));
        Arc::new(AacHeads { said: std::sync::Mutex::new(seeds.collect()) })
    }

    pub fn pid(pad: &str) -> Option<u16> {
        pad.strip_prefix("src_")?.parse().ok()
    }

    fn put(&self, pid: u16, from: Option<u64>, config: [u8; 2]) {
        let mut said = self.said.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if said.iter().filter(|e| e.0 == pid).count() >= HEADS_KEPT
            && let Some(at) = said.iter().position(|e| e.0 == pid)
        {
            said.remove(at);
        }
        said.push((pid, from, config));
    }

    /// The last put applying at or before `pts`, the last of all when unstamped.
    pub fn at(&self, pid: u16, pts: Option<u64>) -> Option<[u8; 2]> {
        let said = self.said.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let applies = |from: Option<u64>| match (from, pts) {
            (Some(from), Some(pts)) => from <= pts,
            _ => true,
        };
        said.iter().rev().find(|e| e.0 == pid && applies(e.1)).map(|e| e.2)
    }
}

pub static ELEMENTS: Elements = &[
    #[cfg(feature = "ts_demux")]
    &DESC,
];

pub fn register(registry: &mut Registry) {
    registry.register_all(ELEMENTS);
}

#[cfg(all(test, feature = "ts_demux"))]
mod tests {
    use super::*;

    #[test]
    fn emits_is_every_src_offer_family() {
        for o in &SRC_OFFERS {
            assert!(o.family == "bytes" || EMITS.contains(&o.family), "{}", o.family);
        }
        for (i, f) in EMITS.iter().enumerate() {
            assert!(SRC_OFFERS.iter().any(|o| o.family == *f), "{f} not offered");
            assert!(!EMITS[i + 1..].contains(f), "{f} twice");
        }
    }

    #[test]
    fn the_config_of_a_unit_is_the_last_put_from_at_or_before_its_stamp() {
        let (stereo, mono, other) = ([0x11, 0x90], [0x11, 0x88], [0x12, 0x10]);
        let heads = AacHeads::default();
        assert_eq!(heads.at(256, Some(0)), None, "nothing put");
        heads.put(256, None, stereo);
        heads.put(257, Some(0), other);
        heads.put(256, Some(3_000), mono);
        assert_eq!(heads.at(256, Some(2_999)), Some(stereo), "before the change");
        assert_eq!(heads.at(256, Some(3_000)), Some(mono), "from it");
        assert_eq!(heads.at(256, None), Some(mono), "the last, unstamped");
        assert_eq!(heads.at(257, Some(5_000)), Some(other), "a pid of its own");
        heads.put(256, Some(1_000), stereo);
        assert_eq!(heads.at(256, Some(2_000)), Some(stereo));
        assert_eq!(heads.at(256, Some(500)), Some(stereo), "the seed, before any stamp");
        for k in 0..20 {
            heads.put(256, Some(10_000 + k), if k % 2 == 0 { mono } else { stereo });
        }
        let kept = heads.said.lock().expect("heads").iter().filter(|e| e.0 == 256).count();
        assert_eq!(kept, HEADS_KEPT);
        assert_eq!(heads.at(256, Some(10_019)), Some(stereo));
        assert_eq!(heads.at(256, Some(10_018)), Some(mono));
        assert_eq!(heads.at(257, Some(0)), Some(other), "another pid's left alone");
        assert_eq!(AacHeads::pid("src_256"), Some(256));
        assert_eq!(AacHeads::pid("src_track2"), None);
    }
}
