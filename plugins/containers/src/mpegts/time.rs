//! Unwraps 33-bit PTS, DTS and PCR base (H.222.0 2.4.3.5, 2.4.3.7) to the congruent point
//! nearest the last one. Feed one unwrapper per program so all timestamps share an epoch.

pub const TS_MODULUS: u64 = 1 << 33;
pub const PCR_MODULUS: u64 = TS_MODULUS * 300;
pub const TS_HZ: u64 = 90_000;
pub const PCR_HZ: u64 = 27_000_000;
/// A policy value, H.222.0 2.7.4 only bounds spacing within one stream (0.7 s).
pub const DEFAULT_MAX_STEP: u64 = 10 * TS_HZ;

#[inline]
pub fn pcr_to_90k(pcr: u64) -> u64 {
    pcr / 300
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    First,
    /// Not behind the previous value and in the same period.
    Forward,
    Backward,
    /// Ahead of the previous value across the modulus.
    Rollover,
    Discontinuity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unwrapped {
    /// Congruent to the raw value. The first maps to itself, so an early step back goes negative.
    pub ticks: i64,
    pub step: Step,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unwrapper {
    modulus: u64,
    max_step: u64,
    last: i64,
    primed: bool,
}

impl Unwrapper {
    /// `modulus` is [`TS_MODULUS`] or [`PCR_MODULUS`]. Both arguments are clamped to sane ranges.
    pub fn new(modulus: u64, max_step: u64) -> Self {
        let modulus = modulus.clamp(2, 1 << 48);
        Unwrapper { modulus, max_step: max_step.min(modulus / 2), last: 0, primed: false }
    }

    pub fn for_timestamps() -> Self {
        Self::new(TS_MODULUS, DEFAULT_MAX_STEP)
    }

    pub fn reset(&mut self) {
        self.primed = false;
        self.last = 0;
    }

    /// Treats `ticks` as the last unwrapped value, as after a seek to a known resume point.
    pub fn prime(&mut self, ticks: i64) {
        self.primed = true;
        self.last = ticks;
    }

    pub fn last(&self) -> Option<i64> {
        self.primed.then_some(self.last)
    }

    pub fn unwrap(&mut self, raw: u64) -> Unwrapped {
        let m = self.modulus;
        let raw = raw % m;
        if !self.primed {
            self.primed = true;
            self.last = raw as i64;
            return Unwrapped { ticks: self.last, step: Step::First };
        }
        let phase = self.last.rem_euclid(m as i64) as u64;
        // Distance going forward from the previous phase, in 0..m.
        let ahead = (raw + m - phase) % m;
        let (delta, step) = if ahead <= m / 2 {
            let step = if ahead > self.max_step {
                Step::Discontinuity
            } else if phase + ahead >= m {
                Step::Rollover
            } else {
                Step::Forward
            };
            (ahead as i64, step)
        } else {
            let behind = m - ahead;
            let step = if behind > self.max_step { Step::Discontinuity } else { Step::Backward };
            (-(behind as i64), step)
        };
        match self.last.checked_add(delta) {
            Some(ticks) => {
                self.last = ticks;
                Unwrapped { ticks, step }
            }
            // Only reachable through a long run of hostile half-modulus jumps. Start over.
            None => {
                self.last = raw as i64;
                Unwrapped { ticks: self.last, step: Step::Discontinuity }
            }
        }
    }
}

/// 90 kHz ticks in ns.
pub fn ticks_ns(ticks: i64) -> i64 {
    (i128::from(ticks) * 100_000 / 9).clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

/// The value congruent to `raw` modulo [`TS_MODULUS`] at or past `floor`.
pub fn congruent(floor: i64, raw: u64) -> i64 {
    let m = TS_MODULUS as i64;
    floor.saturating_add((((raw % TS_MODULUS) as i64) - floor.rem_euclid(m)).rem_euclid(m))
}

/// Where a time base of a file starts, its first decode time unwrapped and the shift that maps
/// its ticks in ns onto stream time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub byte: u64,
    /// The last byte known to lie on the line before, a unit behind it may be on this one. Past
    /// `byte` where a track comes to the break behind another.
    pub from: u64,
    pub ticks: i64,
    pub shift_ns: i64,
}

impl Span {
    /// The stream time in ns it starts at.
    pub fn start(&self) -> i64 {
        ticks_ns(self.ticks).saturating_sub(self.shift_ns)
    }

    /// The stream time in ns of a raw stamp at or past its start, less the step a clock may take.
    pub fn time(&self, raw: u64) -> i64 {
        let floor = self.ticks.saturating_sub(DEFAULT_MAX_STEP as i64);
        ticks_ns(congruent(floor, raw)).saturating_sub(self.shift_ns)
    }

    /// Whether a unit stamped `dts` lies within a step of its start.
    fn near(&self, dts: u64) -> bool {
        let step = DEFAULT_MAX_STEP as i64;
        congruent(self.ticks.saturating_sub(step), dts) <= self.ticks.saturating_add(step)
    }

    /// `ns` of the stream in ticks since its first.
    pub fn since(&self, ns: u64) -> i64 {
        let ticks = (i128::from(ns) + i128::from(self.shift_ns)) * 9 / 100_000;
        (ticks - i128::from(self.ticks)).clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
    }
}

/// The clock at a unit placed, its byte, its unwrapped decode time, its time in the stream, the
/// shift of its line and the stretch it was read in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mark {
    pub byte: u64,
    pub ticks: i64,
    pub ns: u64,
    pub shift_ns: i64,
    pub stretch: u32,
}

impl Mark {
    /// The decode and presentation ticks of a unit that began behind this mark and is handed out
    /// when the clock stands at `now`. `None` where the clock did not come by it in between, or
    /// its track was past it already, `last` its decode time before and the stretch of that.
    pub fn held(
        &self,
        now: Mark,
        (dts, pts): (u64, u64),
        last: &mut (u32, i64),
    ) -> Option<(i64, i64)> {
        let step = DEFAULT_MAX_STEP as i64;
        let until = if now.shift_ns == self.shift_ns { now.ticks } else { self.ticks };
        let ticks = congruent(self.ticks.saturating_sub(step), dts);
        if ticks > until.saturating_add(step) || (last.0 == self.stretch && ticks < last.1) {
            return None;
        }
        *last = (self.stretch, ticks);
        let mut own = Unwrapper::for_timestamps();
        own.prime(ticks);
        Some((ticks, own.unwrap(pts).ticks))
    }
}

/// The units read again in file order, those dropped as a repeat too. Without them a track with
/// long gaps steps as far as a clock that breaks.
#[derive(Clone, Copy, Debug, Default)]
pub struct Heard {
    last: Option<(u64, u64)>,
    jump: Option<u64>,
}

impl Heard {
    /// The unit at `byte` stamped `dts` was read. One handed out late says nothing.
    pub fn on(&mut self, byte: u64, dts: u64) {
        let Some((last, before)) = self.last else {
            self.last = Some((byte, dts));
            return;
        };
        if byte > last {
            let step = congruent(-(DEFAULT_MAX_STEP as i64), dts.wrapping_sub(before) % TS_MODULUS);
            self.jump = if step > DEFAULT_MAX_STEP as i64 { Some(byte) } else { self.jump };
            self.last = Some((byte, dts));
        }
    }

    /// Whether the clock broke behind the unit at `last`, the one that steps may come out later.
    pub fn since(&self, last: u64) -> bool {
        self.jump.is_some_and(|at| last < at)
    }

    /// Whether the clock broke behind the unit at `last` up to the one at `byte`.
    pub fn broke(&self, last: u64, byte: u64) -> bool {
        self.jump.is_some_and(|at| last < at && at <= byte)
    }
}

/// Bounds what hostile input with a break in every packet keeps.
pub const SPANS_MAX: usize = 4096;

/// Maximum byte distance from a recorded break start where a different track's first packet
/// may still belong to that same break.
const BREAK_WINDOW_BYTES: u64 = 256 * 1024;

/// The time bases read so far by file byte, so a seek resumes on the one it lands in.
#[derive(Clone, Debug, Default)]
pub struct Spans {
    spans: Vec<Span>,
}

impl Spans {
    pub fn clear(&mut self) {
        self.spans.clear();
    }

    /// Drops spans recorded past `byte` while keeping the initial span, clearing tentative
    /// entries learned beyond the contiguous prefix before a fresh seek. The first that went.
    pub fn prune_after(&mut self, byte: u64) -> Option<Span> {
        let keep = self.spans.partition_point(|span| span.byte <= byte).max(1);
        let gone = *self.spans.get(keep)?;
        self.spans.truncate(keep);
        Some(gone)
    }

    /// Drops those starting past `from` up to `to`, a stretch read over on `shift_ns` without
    /// one. Those of the same shift stay. The first that went.
    pub fn drop_passed(&mut self, from: u64, to: u64, shift_ns: i64) -> Option<Span> {
        if to <= from || self.spans.last()?.byte <= from {
            return None;
        }
        let wrong = |span: &Span| from < span.byte && span.byte <= to && span.shift_ns != shift_ns;
        let gone = *self.spans.iter().find(|span| wrong(span))?;
        self.spans.retain(|span| !wrong(span));
        Some(gone)
    }

    /// Drops the one starting at `byte`, that one if there was one.
    pub fn remove(&mut self, byte: u64) -> Option<Span> {
        let at = self.spans.iter().rposition(|span| span.byte == byte)?;
        Some(self.spans.remove(at))
    }

    /// The unit at `byte` stamped `dts` came once a line had begun. It is on the one before where
    /// it lies about the end of that.
    pub fn lagged(&mut self, byte: u64, dts: u64) {
        let begun = self.spans.partition_point(|span| span.byte < byte);
        let Some([before, span]) = self.spans[..begun].last_chunk_mut() else { return };
        let off = before.time(dts).abs_diff(span.start());
        if !span.near(dts) && off <= ticks_ns(DEFAULT_MAX_STEP as i64) as u64 {
            span.from = span.from.max(byte);
        }
    }

    /// One starting at the same byte is replaced. Past [`SPANS_MAX`] nothing new is kept.
    pub fn note(&mut self, span: Span) {
        let at = self.spans.partition_point(|s| s.byte < span.byte);
        let full = self.spans.len() >= SPANS_MAX;
        match self.spans.get_mut(at) {
            Some(s) if s.byte == span.byte => *s = span,
            _ if full => {}
            _ => self.spans.insert(at, span),
        }
    }

    /// The last starting at or before `byte`.
    pub fn at(&self, byte: u64) -> Option<Span> {
        let at = self.spans.partition_point(|s| s.byte <= byte);
        at.checked_sub(1).map(|n| self.spans[n])
    }

    /// The last that starts at or before `ns` of the stream, and the byte the next one starts at.
    pub fn around(&self, ns: u64) -> Option<(Span, Option<u64>)> {
        let at = self
            .spans
            .iter()
            .rposition(|span| i128::from(span.start()) <= i128::from(ns))
            .unwrap_or(0);
        Some((*self.spans.get(at)?, self.spans.get(at + 1).map(|next| next.byte)))
    }

    /// The one a unit at `byte` stamped `dts` is on. One that began just ahead of the first unit
    /// placed on the next is on that one, where its time there fits its place in the file better.
    pub fn line(&self, byte: u64, dts: u64) -> Option<Span> {
        let at = self.spans.partition_point(|span| span.byte <= byte).checked_sub(1)?;
        let span = self.spans[at];
        // A track was on the line before up to there.
        if byte <= span.from
            && byte > span.byte
            && !span.near(dts)
            && let Some(before) = at.checked_sub(1)
        {
            return Some(self.spans[before]);
        }
        let Some(next) = self.spans.get(at + 1).filter(|next| byte > next.from && next.near(dts))
        else {
            return Some(span);
        };
        let (from, to) = (i128::from(span.start()), i128::from(next.start()));
        let delta = to - from;
        let step = (delta.unsigned_abs() * u128::from(byte - span.byte))
            / u128::from(next.byte - span.byte);
        let due = if delta < 0 { from - step as i128 } else { from + step as i128 };
        let off = |candidate: &Span| (i128::from(candidate.time(dts)) - due).abs();
        Some(if off(next) < off(&span) { *next } else { span })
    }

    /// The one a unit read again at `byte`, stamped `dts`, starts behind one at `last`, `None`
    /// where it stays on its line. The read was at `upto` before. A time base was noted at the
    /// first unit of the streams on then, one of another stream may come sooner. `jumped` when
    /// the stamp is no step on.
    pub fn again(
        &self,
        (byte, dts): (u64, u64),
        last: Option<u64>,
        upto: u64,
        jumped: bool,
    ) -> Option<Span> {
        let Some(last) = last else { return self.line(byte, dts) };
        let near = |s: &&Span| s.near(dts);
        let from = self.spans.partition_point(|s| s.byte <= last);
        let (behind, ahead) =
            self.spans[from..].split_at(self.spans[from..].partition_point(|s| s.byte <= byte));
        let started = behind.iter().rev().find(near);
        let sooner = ahead.iter().take_while(|s| s.byte <= upto).filter(|_| jumped).find(near);
        started.or(sooner).copied().or_else(|| self.at(byte).filter(|_| jumped))
    }

    /// A recorded break span matching a discontinuity at `byte` stamped `dts`.
    /// When `current_shift` is `Some`, refuses the active span unless it starts at `byte`.
    pub fn break_at(&self, byte: u64, dts: u64, current_shift: Option<i64>) -> Option<Span> {
        let candidate = self.line(byte, dts)?;
        if !candidate.near(dts) {
            return None;
        }
        if candidate.byte == byte {
            return Some(candidate);
        }
        // Refuse the initial span recorded at stream start even when its byte is non-zero.
        if self.spans.first().is_some_and(|first| first.byte == candidate.byte) {
            return None;
        }
        if byte.abs_diff(candidate.byte) > BREAK_WINDOW_BYTES {
            return None;
        }
        if current_shift.is_some_and(|shift| shift == candidate.shift_ns) {
            return None;
        }
        Some(candidate)
    }

    /// The one behind a break between the last unit at `last` and the one at `byte` stamped `dts`,
    /// where all up to there was read, so a unit may come any way behind the break.
    pub fn crossed(&self, last: Option<u64>, byte: u64, dts: u64) -> Option<Span> {
        let first = self.spans.first()?.byte;
        self.line(byte, dts)
            .filter(|span| span.byte > first && last.is_none_or(|last| last < span.byte))
    }

    pub fn len(&self) -> usize {
        self.spans.len()
    }

    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }
}

#[cfg(kani)]
mod kani_proofs;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_seek_takes_the_span_its_byte_is_in() {
        let mut s = Spans::default();
        assert_eq!(s.at(0), None);
        let span = |byte, ticks| Span { byte, from: 0, ticks, shift_ns: ticks * 2 };
        s.note(span(1_000, 50));
        s.note(span(0, 10));
        s.note(span(500, 30));
        assert_eq!(
            (s.at(0), s.at(499), s.at(500)),
            (Some(span(0, 10)), Some(span(0, 10)), Some(span(500, 30)))
        );
        assert_eq!(s.at(u64::MAX), Some(span(1_000, 50)));
        s.note(span(500, 31));
        assert_eq!((s.len(), s.at(700)), (3, Some(span(500, 31))), "read again, replaced");
        for n in 0..2 * SPANS_MAX as u64 {
            s.note(span(2_000 + n, 0));
        }
        assert_eq!(s.len(), SPANS_MAX);
        s.clear();
        assert!(s.is_empty());
    }

    /// Pictures alone read past a clock that starts over at 1000 and again at 5000, each time
    /// noted at the first picture, then read again with a sound whose unit comes sooner.
    #[test]
    fn a_unit_read_again_takes_the_base_noted_for_its_stretch() {
        let mut s = Spans::default();
        let hour: i64 = 3600 * 90_000;
        let [first, second, third] = [(0, 0), (1_000, hour), (5_000, 0)]
            .map(|(byte, ticks)| Span { byte, from: 0, ticks, shift_ns: byte as i64 });
        [first, second, third].into_iter().for_each(|noted| s.note(noted));
        let (late, over) = (60 * 90_000, hour as u64 + 9);
        assert_eq!(s.again((400, late), None, 6_000, true), Some(first), "none before it");
        assert_eq!(s.again((900, late + 9), Some(400), 6_000, false), None);
        assert_eq!(s.again((950, 2 * over), Some(900), 6_000, true), Some(first), "none near");
        assert_eq!(s.again((980, over), Some(900), 999, true), Some(first), "not read then");
        assert_eq!(s.again((980, over), Some(900), 6_000, true), Some(second), "sooner");
        assert_eq!(s.again((980, over), Some(900), 6_000, false), None, "a step on");
        assert_eq!(s.again((1_200, over + 9), Some(980), 6_000, false), Some(second));
        assert_eq!(s.again((1_400, over + 18), Some(1_200), 6_000, false), None);
        assert_eq!(s.again((1_200, late), Some(980), 6_000, false), None, "still the old one");
        s.note(Span { byte: 5_800, from: 0, ..third });
        assert_eq!(s.again((5_600, 9), Some(4_900), 6_000, true), Some(third));
        assert_eq!(s.again((5_900, 9), Some(4_900), 6_000, true).unwrap().byte, 5_800);
    }

    /// A second time base from byte 1000 and 100 s on, whose first unit placed is a sound.
    #[test]
    fn a_unit_just_ahead_of_a_break_is_on_the_line_its_time_fits_best() {
        let sec: i64 = 90_000;
        let first = Span { byte: 0, from: 0, ticks: sec, shift_ns: 1_000_000_000 };
        for (ticks, shift_ns) in [(sec, -99_000_000_000), (900 * sec, 800_000_000_000)] {
            let second = Span { byte: 1_000, from: 980, ticks, shift_ns };
            let mut s = Spans::default();
            assert_eq!(s.line(0, 0), None);
            s.note(first);
            assert_eq!(s.line(990, ticks as u64), Some(first), "the only one");
            s.note(second);
            assert_eq!(s.line(990, ticks as u64), Some(second), "a picture that began sooner");
            assert_eq!(second.time(ticks as u64), 100_000_000_000);
            assert_eq!(s.line(20, 3 * sec as u64), Some(first), "the same stamp at the start");
            assert_eq!(s.line(990, 100 * sec as u64), Some(first), "the last of the first");
            assert_eq!(s.line(1_000, 3 * sec as u64), Some(second));
        }
    }

    /// A picture was the first unit of the second time base and came out behind a sound that began
    /// later, still on the first.
    #[test]
    fn a_unit_that_came_ahead_of_the_first_on_a_line_is_on_the_one_before() {
        let sec: i64 = 90_000;
        let first = Span { byte: 0, from: 0, ticks: sec, shift_ns: 1_000_000_000 };
        let second = Span { byte: 1_000, from: 1_010, ticks: 900 * sec, shift_ns: 800_000_000_000 };
        let mut s = Spans::default();
        [first, second].into_iter().for_each(|noted| s.note(noted));
        let (old, new) = (101 * sec as u64, 901 * sec as u64);
        assert_eq!(s.line(1_010, old), Some(first));
        assert_eq!(s.crossed(Some(990), 1_010, old), None);
        assert_eq!(s.line(1_010, new), Some(second));
        assert_eq!(s.crossed(Some(990), 1_010, new), Some(second));
        assert_eq!(s.line(1_020, old), Some(second), "none came behind it");
    }

    /// The units of one track come up to 1500 bytes behind the start of a second time base 100 s
    /// in, still on the first.
    #[test]
    fn a_track_behind_the_others_at_a_break_is_on_the_line_before_up_to_there() {
        let sec: i64 = 90_000;
        let first = Span { byte: 0, from: 0, ticks: sec, shift_ns: 1_000_000_000 };
        let second = Span { byte: 1_000, from: 990, ticks: 900 * sec, shift_ns: 800_000_000_000 };
        let mut s = Spans::default();
        s.lagged(500, 0);
        s.note(first);
        s.lagged(500, 0);
        s.note(second);
        for (byte, at) in [(1_200, 40), (900, 101), (1_200, 901), (1_000, 101)] {
            s.lagged(byte, at * sec as u64);
            assert_eq!(s.at(2_000), Some(second), "{at} s at {byte}");
        }
        s.lagged(1_500, 102 * sec as u64);
        s.lagged(1_300, 101 * sec as u64);
        assert_eq!(s.at(2_000).unwrap().from, 1_500);
        assert_eq!(s.line(1_400, 102 * sec as u64), Some(first));
        assert_eq!(s.line(1_600, 103 * sec as u64).unwrap().byte, 1_000);
        assert_eq!(s.line(1_400, 902 * sec as u64).unwrap().byte, 1_000);
    }

    #[test]
    fn a_break_is_where_the_stamps_read_in_file_order_step_far() {
        let sec = 90_000;
        let mut heard = Heard::default();
        for at in 0..100 {
            heard.on(at * 10, (TS_MODULUS - 50 * sec + at * sec) % TS_MODULUS);
        }
        assert!(!heard.broke(0, 990), "on across the wrap");
        heard.on(500, 0);
        assert!(!heard.broke(0, 990), "handed out late");
        heard.on(1_000, 20 * sec);
        assert!(heard.broke(990, 1_000) && heard.broke(0, 1_200));
        assert!(!heard.broke(1_000, 1_200) && !heard.broke(0, 990));
        let mut heard = Heard::default();
        heard.on(0, 5 * sec);
        heard.on(10, 900 * sec);
        assert!(heard.broke(0, 10), "far ahead");
    }

    #[test]
    fn a_stream_time_is_on_the_last_line_that_starts_ahead_of_it() {
        let mut s = Spans::default();
        assert_eq!(s.around(0), None);
        let first = Span { byte: 0, from: 0, ticks: 90_000, shift_ns: 1_000_000_000 };
        let second = Span { byte: 1_000, from: 980, ticks: 90_000, shift_ns: -99_000_000_000 };
        s.note(first);
        assert_eq!(s.around(500_000_000_000), Some((first, None)));
        s.note(second);
        assert_eq!(s.around(0), Some((first, Some(1_000))));
        assert_eq!(s.around(99_999_999_999), Some((first, Some(1_000))));
        assert_eq!(s.around(100_000_000_000), Some((second, None)));
        assert_eq!((first.since(5_000_000_000), second.since(105_000_000_000)), (450_000, 450_000));
    }

    #[test]
    fn the_congruent_value_is_at_or_past_the_floor() {
        let m = TS_MODULUS as i64;
        assert_eq!(congruent(0, 5), 5);
        assert_eq!(congruent(10, 5), m + 5);
        assert_eq!(congruent(-90_000, TS_MODULUS - 1), -1);
        assert_eq!(congruent(3 * m + 7, 7), 3 * m + 7);
        assert_eq!(congruent(3 * m + 8, 7), 4 * m + 7);
        assert_eq!(congruent(i64::MAX - 3, 0), i64::MAX);
    }

    #[test]
    fn forward_and_rollover() {
        let mut u = Unwrapper::for_timestamps();
        let start = TS_MODULUS - 9000;
        assert_eq!(u.unwrap(start), Unwrapped { ticks: start as i64, step: Step::First });
        assert_eq!(u.unwrap(start + 3000).step, Step::Forward);
        assert_eq!(u.unwrap(start + 6000).ticks, start as i64 + 6000);
        let r = u.unwrap(0);
        assert_eq!(r, Unwrapped { ticks: TS_MODULUS as i64, step: Step::Rollover });
        let r = u.unwrap(3000);
        assert_eq!(r, Unwrapped { ticks: TS_MODULUS as i64 + 3000, step: Step::Forward });
        assert_eq!(u.last(), Some(TS_MODULUS as i64 + 3000));
    }

    #[test]
    fn several_rollovers_stay_monotonic() {
        let mut u = Unwrapper::for_timestamps();
        let step = 3 * TS_HZ;
        let mut raw = 0u64;
        let mut prev = u.unwrap(raw).ticks;
        let mut rollovers = 0;
        for _ in 0..(3 * TS_MODULUS / step) {
            raw = (raw + step) % TS_MODULUS;
            let r = u.unwrap(raw);
            assert_eq!(r.ticks - prev, step as i64);
            assert_ne!(r.step, Step::Discontinuity);
            if r.step == Step::Rollover {
                rollovers += 1;
            }
            prev = r.ticks;
        }
        assert_eq!(rollovers, 2);
    }

    #[test]
    fn b_frame_reordering_is_not_a_rollover() {
        let pts = [138_000u64, 156_000, 144_000, 150_000, 174_000, 162_000, 168_000];
        let mut u = Unwrapper::for_timestamps();
        for (i, &p) in pts.iter().enumerate() {
            let r = u.unwrap(p);
            assert_eq!(r.ticks, p as i64);
            let expect = if i == 0 {
                Step::First
            } else if p < pts[i - 1] {
                Step::Backward
            } else {
                Step::Forward
            };
            assert_eq!(r.step, expect);
        }
    }

    #[test]
    fn reordering_across_the_modulus() {
        let mut u = Unwrapper::for_timestamps();
        let base = TS_MODULUS as i64;
        assert_eq!(u.unwrap(TS_MODULUS - 6000).step, Step::First);
        assert_eq!(u.unwrap(6000), Unwrapped { ticks: base + 6000, step: Step::Rollover });
        assert_eq!(
            u.unwrap(TS_MODULUS - 3000),
            Unwrapped { ticks: base - 3000, step: Step::Backward }
        );
        assert_eq!(u.unwrap(0), Unwrapped { ticks: base, step: Step::Rollover });
        assert_eq!(u.unwrap(12_000), Unwrapped { ticks: base + 12_000, step: Step::Forward });
    }

    #[test]
    fn backward_before_the_first_value_goes_negative() {
        let mut u = Unwrapper::for_timestamps();
        assert_eq!(u.unwrap(100).ticks, 100);
        assert_eq!(u.unwrap(TS_MODULUS - 200), Unwrapped { ticks: -200, step: Step::Backward });
        assert_eq!(u.unwrap(50), Unwrapped { ticks: 50, step: Step::Rollover });
    }

    #[test]
    fn a_restart_is_a_discontinuity_not_a_rollover() {
        let mut u = Unwrapper::for_timestamps();
        let hour = 3600 * TS_HZ;
        u.unwrap(hour);
        u.unwrap(hour + 3000);
        let r = u.unwrap(1000);
        assert_eq!(r.step, Step::Discontinuity);
        assert_eq!(r.ticks, 1000);
        assert_eq!(u.unwrap(4000), Unwrapped { ticks: 4000, step: Step::Forward });
        let r = u.unwrap(4000 + DEFAULT_MAX_STEP + 1);
        assert_eq!(r.step, Step::Discontinuity);
        let at = r.ticks as u64;
        assert_eq!(u.unwrap(at + DEFAULT_MAX_STEP).step, Step::Forward);
        assert_eq!(u.unwrap(at).step, Step::Backward);
    }

    #[test]
    fn reset_starts_over() {
        let mut u = Unwrapper::for_timestamps();
        u.unwrap(5);
        u.reset();
        assert_eq!(u.last(), None);
        assert_eq!(u.unwrap(7), Unwrapped { ticks: 7, step: Step::First });
    }

    #[test]
    fn pcr_scale() {
        let mut u = Unwrapper::new(PCR_MODULUS, 10 * PCR_HZ);
        let near_end = PCR_MODULUS - PCR_HZ;
        u.unwrap(near_end);
        let r = u.unwrap(PCR_HZ);
        assert_eq!(r, Unwrapped { ticks: (PCR_MODULUS + PCR_HZ) as i64, step: Step::Rollover });
        assert_eq!(pcr_to_90k(PCR_HZ), TS_HZ);
    }

    #[test]
    fn hostile_input_never_overflows() {
        let mut u = Unwrapper::new(u64::MAX, u64::MAX);
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        for _ in 0..200_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            u.unwrap(x);
        }
        let mut u = Unwrapper::new(0, 0);
        u.unwrap(1);
        u.unwrap(u64::MAX);
    }

    #[test]
    fn span_since_around_and_line_handle_extreme_values() {
        let max_neg = Span { byte: 0, from: 0, ticks: i64::MIN, shift_ns: i64::MAX };
        assert_eq!(max_neg.since(u64::MAX), i64::MAX);
        let max_pos = Span { byte: 0, from: 0, ticks: i64::MAX, shift_ns: i64::MIN };
        assert_eq!(max_pos.since(0), i64::MIN);

        let mut spans = Spans::default();
        let first = Span { byte: 0, from: 0, ticks: 0, shift_ns: 0 };
        let second = Span { byte: 100, from: 0, ticks: 90_000, shift_ns: 0 };
        spans.note(first);
        spans.note(second);
        assert_eq!(spans.around(u64::MAX), Some((second, None)));
        assert_eq!(spans.around(i64::MAX as u64 + 1), Some((second, None)));

        let mut extreme = Spans::default();
        let low = Span { byte: 0, from: 0, ticks: i64::MIN, shift_ns: i64::MAX };
        let high = Span { byte: u64::MAX, from: 0, ticks: 0, shift_ns: i64::MIN };
        extreme.note(low);
        extreme.note(high);
        assert!(extreme.line(u64::MAX - 1, 0).is_some());

        let mut reversed = Spans::default();
        let high_first = Span { byte: 0, from: 0, ticks: 0, shift_ns: i64::MIN };
        let low_second = Span { byte: u64::MAX, from: 0, ticks: 0, shift_ns: i64::MAX };
        reversed.note(high_first);
        reversed.note(low_second);
        assert!(reversed.line(u64::MAX - 1, 0).is_some());
    }

    #[test]
    fn break_at_distinguishes_recorded_breaks_from_unvisited_and_active_spans() {
        let mut spans = Spans::default();
        let initial = Span { byte: 0, from: 0, ticks: 1_926_000, shift_ns: 21_400_000_000 };
        let recorded = Span { byte: 21_244, from: 19_928, ticks: 127_920, shift_ns: 466_666_667 };
        spans.note(initial);

        // Unvisited break at 21_244 must not match initial span even if near or far.
        assert_eq!(spans.break_at(21_244, 127_920, None), None);
        assert_eq!(spans.break_at(21_244, 1_900_000, None), None);

        spans.note(recorded);
        // Exact landing on recorded break and nearby different-track landings both match.
        assert_eq!(spans.break_at(21_244, 127_920, None), Some(recorded));
        assert_eq!(spans.break_at(21_432, 126_000, None), Some(recorded));
        assert_eq!(spans.break_at(21_432, 126_000, Some(initial.shift_ns)), Some(recorded));
        // Already active span does not match a fresh discontinuity further along the stream.
        assert_eq!(spans.break_at(25_000, 150_000, Some(recorded.shift_ns)), None);
        // Unrelated timestamp at a later byte does not match recorded break.
        assert_eq!(spans.break_at(25_000, 3_000_000, None), None);
        // Distant byte beyond the interleaving window does not alias the earlier break.
        assert_eq!(spans.break_at(21_244 + BREAK_WINDOW_BYTES + 188, 127_920, None), None);

        // Read up to there, the break holds however far behind it the unit comes.
        let far = 21_244 + BREAK_WINDOW_BYTES + 188;
        assert_eq!(spans.crossed(None, far, 127_920), Some(recorded));
        assert_eq!(spans.crossed(Some(19_928), far, 3_000_000), Some(recorded));
        assert_eq!(spans.crossed(Some(21_244), far, 127_920), None, "on it already");
        assert_eq!(spans.crossed(None, 19_000, 1_900_000), None, "no break ahead of it");

        // Non-zero initial span (after PAT and PMT) is still refused as a break match.
        let mut nonzero_start = Spans::default();
        let start_span = Span { byte: 376, from: 376, ticks: 90_000, shift_ns: 1_000_000_000 };
        nonzero_start.note(start_span);
        assert_eq!(nonzero_start.break_at(376, 90_000, None), Some(start_span));
        assert_eq!(nonzero_start.break_at(564, 90_000, None), None);

        // prune_after keeps the initial span and contiguous spans while dropping tentative ones.
        let mut pruned = Spans::default();
        pruned.note(start_span);
        pruned.note(recorded);
        assert_eq!(pruned.prune_after(0), Some(recorded));
        assert_eq!(pruned.len(), 1);
        assert_eq!(pruned.at(376), Some(start_span));
        pruned.note(recorded);
        assert_eq!(pruned.prune_after(21_244), None);
        assert_eq!(pruned.len(), 2);

        // Passed over only from behind the one the read is on, up to the unit read, and only
        // where that is on another line.
        let line = start_span.shift_ns;
        assert_eq!(pruned.drop_passed(21_244, 90_000, line), None);
        assert_eq!(pruned.drop_passed(376, 21_243, line), None);
        assert_eq!(pruned.drop_passed(21_244, 376, line), None);
        assert_eq!(pruned.drop_passed(376, 21_244, recorded.shift_ns), None);
        assert_eq!(pruned.len(), 2);
        assert_eq!(pruned.drop_passed(376, 21_244, line), Some(recorded));
        assert_eq!((pruned.len(), pruned.at(90_000)), (1, Some(start_span)));
    }
}
