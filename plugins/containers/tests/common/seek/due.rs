//! What a seek owes, by [`SeekMode`] and the docs of the two demuxers.
//!
//! A seek to T presents from P, T itself for `Accurate` and `Preview`, the key K the index has at
//! or before T for `Keyframe` and `Key`. K is the first key where none is before T, and P is T
//! where an index still growing does not know K. Of fragments the index has those a list names, K
//! may be the key before. Every pad gets the same P behind the flush.
//!
//! - Every pad puts out what straight play does from some place on, nothing left out, doubled or
//!   turned round, with the same stamps, durations and flags. The flush is the discontinuity, so no
//!   buffer is marked `DISCONT`. What precedes P is not marked `DECODE_ONLY`, the decoder drops it
//!   by the presentation point, but for pictures that lead an open key and refer ahead of it.
//! - A video starts at its last key at or before P, its first where none is. One before that is as
//!   good, the Cluster of a key may hold it, and any where nothing indexes the file.
//! - A sound starts at its last packet at or before P less what its decoder warms up on. Of one
//!   that ended before P nothing is due. Raw sound warms up on nothing. Beside video Matroska goes
//!   back for that only within `SHORT_PRE_ROLL` and `PRE_ROLL_BYTES`, and may start a packet or a
//!   lace behind P.
//! - Captions come from P on, and before them those up at P that began at most `CAPTION_REACH` ago.
//!   Older ones may come too. One that states no end may be given its next's start. An MP4 sample
//!   is up until the next at most.
//! - `Key` gives the one picture of the video and nothing of the others is due. Where nothing
//!   indexes a Matroska file it may be the key behind P.
//! - Every pad ends.
//!
//! A pushed source reads on from where the seek put it. In a Matroska file nothing indexes that is
//! a byte told by estimate, so where the pads start is not held to P. In fragments it is the key's,
//! and a caption up stored ahead of it is told as `captions_skipped`.

use std::fmt;

use profluens_core::buffer::BufferFlags;
use profluens_core::pipeline::{CAPTION_REACH, SeekMode};
use profluens_probe::TrackKind;

use super::play::{Form, Heard, Track, Unit};

/// The coarsest tick a file here counts in, a stamp may be off by it from the index's.
const TICK: u64 = 1_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum What {
    /// Straight play has units here that did not come.
    Lost,
    Twice,
    /// Straight play has none such.
    Foreign,
    /// Behind one it goes ahead of.
    Turned,
    Flags,
    Stamps,
    /// Marked a discontinuity.
    Discont,
    /// Starts behind the point.
    Late,
    /// Starts at the point, its decoder not warm.
    Cold,
    /// Starts more than one key or two packets further back than it has to.
    Early,
    /// A caption up at the point is missing.
    Unshown,
    Unended,
    /// The pad was told another presentation point, or was not flushed.
    Point,
    /// The key the seek went to is not the one before the target.
    Lands,
}

pub struct Fault {
    pub what: What,
    /// How it is seen, the times in ms.
    pub how: String,
}

impl fmt::Display for What {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            What::Lost => "lost",
            What::Twice => "twice",
            What::Foreign => "foreign",
            What::Turned => "turned",
            What::Flags => "flags",
            What::Stamps => "stamps",
            What::Discont => "discont",
            What::Late => "late",
            What::Cold => "cold",
            What::Early => "early",
            What::Unshown => "unshown",
            What::Unended => "unended",
            What::Point => "point",
            What::Lands => "lands",
        })
    }
}

/// A seek that ran.
#[derive(Clone, Copy, Debug)]
pub struct Asked {
    pub form: Form,
    pub to: u64,
    pub mode: SeekMode,
    /// Where presentation starts by the plan.
    pub point: u64,
    /// The seeks sent, those right behind one another may be one flush.
    pub seeks: usize,
    pub beside_video: bool,
    /// This is the video a still is of.
    pub first_video: bool,
    /// The file states where its keys are.
    pub indexed: bool,
    pub fragmented: bool,
    pub pull: bool,
}

impl Asked {
    /// The source restarts at an estimate and is not walked back from there.
    fn blind(&self) -> bool {
        self.form == Form::Mkv && !self.indexed && !self.pull
    }
}

pub fn ms(ns: Option<u64>) -> String {
    ns.map_or("none".into(), |ns| format!("{:.3}", ns as f64 / 1e6))
}

/// The place of the last unit at or before `at` that `takes`, the first that does where none is.
fn last_before(line: &[Unit], at: u64, takes: impl Fn(&Unit) -> bool) -> Option<usize> {
    let of = |unit: &Unit| takes(unit) && unit.pts.is_some();
    let before = line.iter().rposition(|unit| of(unit) && unit.pts.is_some_and(|pts| pts <= at));
    before.or_else(|| line.iter().position(of))
}

pub fn is_key(unit: &Unit) -> bool {
    unit.is(BufferFlags::KEYFRAME)
}

/// Where the seek lands is where the key before its target is.
pub fn lands(asked: &Asked, video: &[Unit]) -> Option<Fault> {
    if !matches!(asked.mode, SeekMode::Keyframe | SeekMode::Key) {
        let off = asked.point != asked.to;
        let how = || format!("to {} presents from {}", ms(Some(asked.to)), ms(Some(asked.point)));
        return off.then(|| Fault { what: What::Lands, how: how() });
    }
    let key = last_before(video, asked.to, is_key).and_then(|at| video[at].pts)?;
    // a list names fragments and not each key in them
    let listed = asked.fragmented && asked.point <= key;
    let near = asked.point.abs_diff(key) <= TICK || asked.point == asked.to || listed;
    (!near).then(|| Fault {
        what: What::Lands,
        how: format!(
            "to {} lands at {} not {}",
            ms(Some(asked.to)),
            ms(Some(asked.point)),
            ms(Some(key))
        ),
    })
}

/// How `heard` differs from what is due of `line`, what straight play gives.
pub fn faults(asked: &Asked, track: &Track, line: &[Unit], heard: &Heard) -> Vec<Fault> {
    let mut out = Vec::new();
    let to = format!("to {}", ms(Some(asked.to)));
    let mut say = |what, how: String| out.push(Fault { what, how: format!("{to} {how}") });
    let point = Some(asked.point);
    if !(1..=asked.seeks).contains(&heard.flushes) || heard.points.iter().any(|at| *at != point) {
        let points: Vec<String> = heard.points.iter().map(|at| ms(*at)).collect();
        say(What::Point, format!("{} flushes, points {points:?}", heard.flushes));
    }
    if asked.mode == SeekMode::Key && asked.beside_video {
        if asked.first_video {
            let due = last_before(line, asked.point, is_key).map(|at| line[at]);
            let is = |due: Option<&Unit>| due.is_some_and(|due| due.same(&heard.units[0]));
            let behind = |unit: &&Unit| is_key(unit) && unit.pts > Some(asked.point);
            let near = asked.form == Form::Mkv && !asked.indexed;
            let one = heard.units.len() == 1
                && (is(due.as_ref()) || near && is(line.iter().find(behind)));
            if due.is_some() && !one && !(asked.blind() && heard.units.len() < 2) {
                let first = heard.units.first().map(|unit| ms(unit.pts));
                say(What::Lost, format!("{} units from {first:?}", heard.units.len()));
            }
        }
        return out;
    }
    if !heard.ended {
        say(What::Unended, format!("{} units came", heard.units.len()));
    }
    match track.kind {
        TrackKind::Video | TrackKind::Audio => run(asked, track, line, &heard.units, &mut say),
        _ => captions(asked, line, &heard.units, &mut say),
    }
    out
}

/// When a sound is over, by its packet before the last where the last states no length.
fn ends(line: &[Unit]) -> Option<u64> {
    let last = line.last()?;
    let before = line.iter().rev().nth(1).and_then(|unit| unit.pts);
    last.end().or_else(|| Some(last.pts? + last.pts?.saturating_sub(before?)))
}

type Say<'a> = &'a mut dyn FnMut(What, String);

/// Pictures and sound, `line` from the place that is due.
fn run(asked: &Asked, track: &Track, line: &[Unit], heard: &[Unit], say: Say<'_>) {
    let video = track.kind == TrackKind::Video;
    // raw sound is cut at the point by when it is shown, one that warms up starts further back
    let shown = if track.lead == 0 { track.delay } else { 0 };
    let limit = (asked.point + shown).saturating_sub(track.lead);
    let due = match video {
        true => last_before(line, asked.point, is_key),
        false => last_before(line, limit, |_| true),
    };
    let Some(due) = due else { return };
    let Some(first) = heard.first() else {
        let over = !video && ends(line).is_some_and(|end| end <= asked.point + TICK);
        if over || asked.blind() {
            return;
        }
        let left = line.len() - due;
        return say(What::Lost, format!("all {left} from {}", ms(line[due].pts)));
    };
    let Some(start) = line.iter().position(|unit| unit.same(first)) else {
        return say(What::Foreign, format!("first is {}, {} octets", ms(first.pts), first.len));
    };
    let from = || format!("starts at {} due {}", ms(line[start].pts), ms(line[due].pts));
    let at = line[start].pts.unwrap_or(asked.point);
    if start > due && asked.blind() {
        // the estimate says where
    } else if start > due && video {
        say(What::Late, from());
    } else if start > due {
        // the packets of a lace behind its first may state no time
        let next = line[start + 1..].iter().find_map(|next| next.pts);
        let packet = next.map_or(0, |next| next.saturating_sub(at));
        let spared = asked.form == Form::Mkv && asked.beside_video;
        let allowed = if spared { asked.point + packet } else { limit };
        if at > allowed + TICK {
            say(if at > asked.point { What::Late } else { What::Cold }, from());
        }
    } else if asked.indexed {
        // the Cluster a key is in may start with the one before
        let keys = line[start..due].iter().filter(|unit| is_key(unit)).count();
        if keys > if video { 1 } else { 2 } {
            say(What::Early, from());
        }
    }
    let mut led = line[start].pts;
    for (nth, unit) in heard.iter().enumerate() {
        let place = start + nth;
        let own = line.get(place);
        let Some(own) = own.filter(|own| own.same(unit)) else {
            let later = line.get(place..).and_then(|on| on.iter().position(|o| o.same(unit)));
            let what = match later {
                Some(_) => What::Lost,
                None if heard[..nth].iter().any(|out| out.same(unit)) => What::Twice,
                None if line.iter().any(|own| own.same(unit)) => What::Turned,
                None => What::Foreign,
            };
            let count = later.map_or(String::new(), |n| format!("{n} units, "));
            let due = own.map_or("the end".into(), |own| ms(own.pts));
            return say(what, format!("{count}{} came where {due} is due", ms(unit.pts)));
        };
        if nth > 0 && is_key(unit) {
            led = None;
        }
        alike(unit, own, led, say);
    }
    let left = line.len().saturating_sub(start + heard.len());
    if left > 0 {
        let next = ms(line[start + heard.len()].pts);
        say(What::Lost, format!("the last {left} units, from {next}"));
    }
}

/// `led` is the key a picture stored behind it may lead.
fn alike(unit: &Unit, own: &Unit, led: Option<u64>, say: Say<'_>) {
    let at = ms(own.pts);
    if unit.is(BufferFlags::DISCONT) && !own.is(BufferFlags::DISCONT) {
        say(What::Discont, format!("at {at}"));
    }
    let leads = own.pts < led;
    let bare = |unit: &Unit| {
        let aside = BufferFlags::DISCONT.0 | if leads { BufferFlags::DECODE_ONLY.0 } else { 0 };
        unit.flags.0 & !aside
    };
    if bare(unit) != bare(own) {
        say(What::Flags, format!("at {at} {:#x} not {:#x}", unit.flags.0, own.flags.0));
    }
    if (unit.dts, unit.lasts) != (own.dts, own.lasts) {
        let show = |unit: &Unit| format!("dts {} lasts {}", ms(unit.dts), ms(unit.lasts));
        say(What::Stamps, format!("at {at} {} not {}", show(unit), show(own)));
    }
}

/// When the caption behind the one at `at` starts.
fn next_at(line: &[Unit], at: usize) -> Option<u64> {
    let own = line[at].pts?;
    line[at + 1..].iter().find_map(|next| next.pts.filter(|next| *next > own))
}

fn captions(asked: &Asked, line: &[Unit], heard: &[Unit], say: Say<'_>) {
    let place = |unit: &Unit| line.iter().position(|own| own.same(unit));
    let mut came = vec![false; line.len()];
    let from = heard.first().and_then(place);
    let mut last = None;
    for unit in heard {
        let Some(at) = place(unit) else {
            say(What::Foreign, format!("{}, {} octets", ms(unit.pts), unit.len));
            continue;
        };
        if std::mem::replace(&mut came[at], true) {
            say(What::Twice, format!("{} came again", ms(unit.pts)));
        }
        if last.is_some_and(|last| at < last) {
            say(What::Turned, format!("{} came behind one it goes ahead of", ms(unit.pts)));
        }
        last = Some(at);
        // how fast the file is read says whether one without an end is given its next's start
        let own = line[at];
        let until = next_at(line, at).zip(own.pts).map(|(next, pts)| next - pts);
        // by its cue's length where the block states none, which counts in ticks
        let near = |one: Option<u64>, other: Option<u64>| {
            one.zip(other).is_some_and(|(one, other)| one.abs_diff(other) <= TICK)
        };
        let given = unit.lasts.is_none()
            || near(unit.lasts, own.lasts)
            || (own.lasts.is_none() && near(unit.lasts, until));
        let lasts = if given { unit.lasts } else { own.lasts };
        let mut flags = own.flags;
        if own.lasts.is_none() || own.is(BufferFlags::UNTIL_NEXT) {
            flags.remove(BufferFlags::UNTIL_NEXT);
            if unit.lasts.is_some() {
                flags.insert(BufferFlags::UNTIL_NEXT);
            }
        }
        alike(unit, &Unit { lasts, flags, ..own }, None, say);
    }
    for (at, own) in line.iter().enumerate().filter(|(at, _)| !came[*at]) {
        let Some(pts) = own.pts else { continue };
        let next = next_at(line, at);
        let end = own.end().or(next).unwrap_or(u64::MAX);
        let end = if asked.form == Form::Mp4 { end.min(next.unwrap_or(end)) } else { end };
        // what lies ahead of where a pushed source restarts
        let ahead = from.is_none_or(|from| at < from);
        let left = ahead && !asked.pull && asked.fragmented && pts < asked.point;
        if left || ahead && asked.blind() {
            continue;
        }
        if pts >= asked.point {
            say(What::Lost, format!("the caption at {}", ms(own.pts)));
        } else if end > asked.point && asked.point - pts <= CAPTION_REACH {
            say(What::Unshown, format!("the one from {} to {}", ms(own.pts), ms(Some(end))));
        }
    }
}
