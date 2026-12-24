//! Cutting PCM to the presentation point.

use profluens_core::ctx::Ctx;
use profluens_core::format::Value;
use profluens_core::id::SinkPad;
use profluens_core::time::Timestamp;

use crate::format::{AudioFormat, FIELD_DELAY};

const NANOS: u128 = 1_000_000_000;

fn sample_at_or_after(t: Timestamp, rate: u32) -> u128 {
    (u128::from(t.0) * u128::from(rate)).div_ceil(NANOS)
}

fn stamp(n: u128, rate: u32) -> Timestamp {
    let ns = n * NANOS / u128::from(rate);
    Timestamp(ns.min(u128::from(Timestamp::MAX.0)) as u64)
}

/// The grid sample a counting decoder is at after a seek to `time`, the first at or after it.
pub fn position_at(time: Timestamp, rate: u32) -> u64 {
    sample_at_or_after(time, rate) as u64
}

/// The stamp of grid sample `position`, the inverse of [`position_at`].
pub fn time_at(position: u64, rate: u32) -> Timestamp {
    if rate == 0 {
        return Timestamp::NONE;
    }
    stamp(u128::from(position), rate)
}

/// Stamp and duration of `frames` frames starting `offset` frames into a span stamped `pts`.
pub fn span_at(pts: Timestamp, offset: usize, frames: usize, rate: u32) -> (Timestamp, Timestamp) {
    if pts.is_none() || rate == 0 {
        return (Timestamp::NONE, Timestamp::NONE);
    }
    let first = sample_at_or_after(pts, rate) + offset as u128;
    let start = if offset == 0 { pts } else { stamp(first, rate) };
    (start, stamp(first + frames as u128, rate).saturating_sub(start))
}

/// Where a decoder that stamps by counting samples takes up its count.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Rebase {
    #[default]
    Open,
    At(Timestamp),
    Lost(Timestamp),
    Counting,
}

impl Rebase {
    pub fn input(&mut self, pts: Timestamp) {
        if matches!(*self, Rebase::Open | Rebase::Lost(_)) && pts.is_some() {
            *self = Rebase::At(pts);
        }
    }

    /// The input was used up without output, so its stamp is not the next frame's.
    pub fn dropped(&mut self) {
        if let Rebase::At(pts) = *self {
            *self = Rebase::Lost(pts);
        }
    }

    pub fn first_frame(&mut self, rate: u32) -> Option<u64> {
        let at = match *self {
            Rebase::At(pts) | Rebase::Lost(pts) if rate != 0 => Some(position_at(pts, rate)),
            _ => None,
        };
        *self = Rebase::Counting;
        at
    }

    /// [`first_frame`](Self::first_frame) placed by the delay the format on `pad` declares.
    pub fn place_first(&mut self, ctx: &Ctx, pad: SinkPad, rate: u32) -> Option<Place> {
        let stamped = self.first_frame(rate)?;
        Some(place(stamped, delay_frames(declared_delay(ctx, pad), rate)))
    }
}

/// Stamps a [`Follow`] looks back over.
const GRID_STAMPS: usize = 16;
/// Sound and picture this far apart pass for one.
const AGREE_NS: u64 = 20_000_000;
/// Past this a parting is a pause, an overlap or a wrong stamp, the next stamp says which.
const LARGE_NS: u64 = 100_000_000;
/// What two stamps rounded to the millisecond part by at most.
const STEADY_NS: u64 = 2_000_000;
/// The least step steady stamps are followed by.
const STEP_NS: u64 = 5_000_000;
/// Stamps in a row that have to part the same way for a small move.
const SAME_WAY: u8 = 4;

/// Where the count goes at a stamped packet.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Move {
    /// Frames the count moves by ahead of what is not put out yet, back below zero.
    pub by: i64,
    /// The sound of this packet waits for the next stamp.
    pub hold: bool,
}

/// How a decoder that counts samples follows the stamps of its packets. It takes how far each
/// stamp parts from the count, in frames.
///
/// Steady stamps part from the count by what they did before, so a step of [`STEP_NS`] in one is
/// a lost packet or an overlap. In jittery ones only a parting that lasts is followed. A step and
/// a large parting are held until the next stamp bears them out.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Follow {
    steps: [u64; GRID_STAMPS],
    next: usize,
    last: Option<Timestamp>,
    rate: u32,
    /// Stamps left before the stamps count as steady.
    unsteady: u8,
    before: i64,
    /// The least of the last `run` partings, all the same way.
    least: i64,
    run: u8,
    held: Option<i64>,
}

fn frames_in(ns: u64, rate: u32) -> u64 {
    (u128::from(ns) * u128::from(rate) / NANOS) as u64
}

impl Follow {
    /// Takes a packet stamped `pts`, `apart` frames past the count at `rate`.
    pub fn stamp(&mut self, pts: Timestamp, apart: i64, rate: u32) -> Move {
        if pts.is_none() || rate == 0 {
            return Move { by: self.unstamped(), hold: false };
        }
        if self.rate != rate {
            self.rescale(rate);
        }
        let mut by = 0;
        if let Some(held) = self.held.take() {
            if apart.abs_diff(held) < self.bears_out(held).unwrap_or(apart.unsigned_abs()) {
                (by, self.before) = (held, 0);
            } else {
                self.unsteady = GRID_STAMPS as u8;
            }
        }
        // A stamp said again was rounded.
        if self.last == Some(pts) {
            self.unsteady = GRID_STAMPS as u8;
            return Move { by, hold: false };
        }
        if let Some(last) = self.last.replace(pts) {
            self.steps[self.next] = last.0.abs_diff(pts.0);
            self.next = (self.next + 1) % GRID_STAMPS;
        }
        let apart = apart - by;
        let (off, step) = (apart.unsigned_abs(), apart.abs_diff(self.before));
        let over = |ns: u64| off > frames_in(ns, rate);
        let stepped = self.unsteady == 0 && over(STEP_NS) && step > frames_in(STEP_NS, rate);
        if stepped || (over(LARGE_NS) && !self.rounded(off)) {
            (self.held, self.run) = (Some(apart), 0);
            return Move { by, hold: true };
        }
        self.unsteady = if step > frames_in(STEADY_NS, rate) {
            GRID_STAMPS as u8
        } else {
            self.unsteady.saturating_sub(1)
        };
        self.before = apart;
        if !over(AGREE_NS) || self.rounded(off) {
            self.run = 0;
            return Move { by, hold: false };
        }
        if self.run == 0 || (self.least > 0) != (apart > 0) {
            (self.least, self.run) = (apart, 0);
        }
        if off < self.least.unsigned_abs() {
            self.least = apart;
        }
        self.run += 1;
        if self.run == SAME_WAY {
            self.run = 0;
            self.before -= self.least;
            by += self.least;
        }
        Move { by, hold: false }
    }

    /// How near a stamp bears out the small parting `held` among the first ones, which may be of
    /// a coarse grid. `None` where nearer to it than to the count will do.
    fn bears_out(&self, held: i64) -> Option<u64> {
        let shown = self.steps[usize::from(SAME_WAY) - 1] != 0;
        let small = held.unsigned_abs() <= frames_in(LARGE_NS, self.rate);
        (small && !shown).then(|| frames_in(STEADY_NS, self.rate))
    }

    /// No stamp comes to bear the held parting out, so it is taken as it is.
    pub fn unstamped(&mut self) -> i64 {
        self.held.take().inspect(|_| self.before = 0).unwrap_or(0)
    }

    /// The count starts anew. What is known of the stamps stays.
    pub fn restart(&mut self) {
        (self.last, self.held) = (None, None);
        (self.before, self.run) = (0, 0);
    }

    /// Whether the rounding of the stamps explains a parting of `off` frames. The count stands
    /// on a rounded stamp too, so it is two of their common steps.
    #[cold]
    fn rounded(&self, off: u64) -> bool {
        let step = self.steps.iter().fold(0, |common, step| gcd(common, *step));
        self.unsteady > 0 && off < frames_in(step.saturating_mul(2), self.rate)
    }

    fn rescale(&mut self, rate: u32) {
        let old = i128::from(self.rate.max(1));
        let scale = |frames: i64| (i128::from(frames) * i128::from(rate) / old) as i64;
        (self.before, self.least) = (scale(self.before), scale(self.least));
        self.held = self.held.map(scale);
        self.rate = rate;
    }
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

/// The delay the format on `pad` declares ([`FIELD_DELAY`]), zero for none.
pub fn declared_delay(ctx: &Ctx, pad: SinkPad) -> Timestamp {
    let declared = ctx.field_id(FIELD_DELAY).and_then(|id| ctx.negotiated_sink(pad)?.get(id));
    match declared {
        Some(Value::Int(ns)) if ns > 0 => Timestamp(ns as u64),
        _ => Timestamp::ZERO,
    }
}

pub fn delay_frames(delay: Timestamp, rate: u32) -> u64 {
    if delay.is_none() {
        return 0;
    }
    ((u128::from(delay.0) * u128::from(rate) + NANOS / 2) / NANOS) as u64
}

/// Where a decoder stands on its first frame when its input is stamped `delay` frames ahead.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Place {
    pub position: u64,
    /// Frames ahead of it to cut, before time zero or put out once already.
    pub lead: u64,
}

/// Place a frame decoded from a packet stamped as grid sample `stamped`.
pub fn place(stamped: u64, delay: u64) -> Place {
    Place { position: stamped.saturating_sub(delay), lead: delay.saturating_sub(stamped) }
}

/// The longest overlap that is cut. Further back the stamps start over and the count with them.
const MAX_BACK_NS: u64 = 10_000_000_000;

impl Place {
    /// How far a packet stamped `pts`, `delay` frames ahead, parts from the count behind `ready`
    /// frames decoded and not put out.
    pub fn parting(&self, pts: Timestamp, rate: u32, delay: u64, ready: usize) -> i64 {
        let whole = |frames: u64| i64::try_from(frames).unwrap_or(i64::MAX);
        let stamped = whole(position_at(pts, rate)).saturating_sub(whole(delay));
        let counted = whole(self.position).saturating_sub(whole(self.lead));
        stamped.saturating_sub(counted.saturating_add(ready as i64))
    }

    /// Moves the count ahead of the next frame. Going back cuts the frames it has been past.
    pub fn shift(&mut self, by: i64, rate: u32) {
        let frames = by.unsigned_abs();
        if by < 0 {
            self.lead = self.lead.saturating_add(frames);
            if self.lead > frames_in(MAX_BACK_NS, rate) {
                self.position = self.position.saturating_sub(std::mem::take(&mut self.lead));
            }
            return;
        }
        let uncut = frames.min(self.lead);
        self.lead -= uncut;
        self.position = self.position.saturating_add(frames - uncut);
    }

    pub fn cut(&mut self, frames: usize, rate: u32, point: Option<Timestamp>) -> usize {
        let lead = self.lead.min(frames as u64) as usize;
        self.lead -= lead as u64;
        let before = frames_before(self.position, frames - lead, rate, point);
        self.position += before as u64;
        lead + before
    }
}

/// How many of `frames` frames at `rate`, starting at grid sample `position`, are before `point`.
pub fn frames_before(position: u64, frames: usize, rate: u32, point: Option<Timestamp>) -> usize {
    let Some(point) = point.filter(|p| p.is_some() && rate != 0) else {
        return 0;
    };
    let before = sample_at_or_after(point, rate).saturating_sub(u128::from(position));
    before.min(frames as u128) as usize
}

/// Where a span of PCM starts once what is before the presentation point is cut.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Trim {
    pub skip: usize,
    /// The stamp of the first frame kept, or of the end when none is.
    pub pts: Timestamp,
    pub duration: Timestamp,
}

/// Cut a span of `frames` frames at `rate`, stamped `pts`, to `point`.
pub fn trim_frames(pts: Timestamp, frames: usize, rate: u32, point: Option<Timestamp>) -> Trim {
    let whole = Trim { skip: 0, pts, duration: Timestamp::NONE };
    if pts.is_none() || rate == 0 {
        return whole;
    }
    let first = sample_at_or_after(pts, rate);
    let end = stamp(first + frames as u128, rate);
    let whole = Trim { duration: end.saturating_sub(pts), ..whole };
    let skip = frames_before(first as u64, frames, rate, point);
    if skip == 0 {
        return whole;
    }
    let pts = stamp(first + skip as u128, rate);
    Trim { skip, pts, duration: end.saturating_sub(pts) }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Trimmed<'a> {
    pub pcm: &'a [u8],
    pub pts: Timestamp,
    pub duration: Timestamp,
    pub skipped: usize,
}

/// Cut interleaved PCM in `format`, stamped `pts`, to `point`.
pub fn trim_pcm<'a>(
    pcm: &'a [u8],
    format: AudioFormat,
    pts: Timestamp,
    point: Option<Timestamp>,
) -> Trimmed<'a> {
    let stride = format.frame_stride();
    let frames = pcm.len().checked_div(stride).unwrap_or(0);
    let trim = trim_frames(pts, frames, format.sample_rate, point);
    let cut = trim.skip * stride;
    let pcm = if trim.skip == frames && trim.skip > 0 { &[][..] } else { &pcm[cut..] };
    Trimmed { pcm, pts: trim.pts, duration: trim.duration, skipped: trim.skip }
}

#[cfg(test)]
mod tests {
    // Test code. The allocation ban is for element hot paths.
    #![allow(clippy::disallowed_methods)]

    use super::*;
    use crate::format::SampleFormat;

    const HZ: u32 = 48_000;

    fn ms(millis: i64) -> i64 {
        millis * i64::from(HZ) / 1000
    }

    /// A decoder of packets `len` frames long that does what [`Follow`] says. Gives the frame of
    /// the film each packet is put out at, the packet and by how much it moved the count.
    struct Counting {
        follow: Follow,
        place: Place,
        ready: usize,
        moves: Vec<(usize, i64)>,
    }

    impl Counting {
        fn at(position: u64) -> Self {
            let place = Place { position, lead: 0 };
            Counting { follow: Follow::default(), place, ready: 0, moves: Vec::new() }
        }

        /// The start of this packet's sound if it went out now.
        fn take(&mut self, index: usize, pts: Timestamp, len: usize) -> i64 {
            let apart = self.place.parting(pts, HZ, 0, self.ready);
            let to = self.follow.stamp(pts, apart, HZ);
            if to.by != 0 {
                self.moves.push((index, to.by));
            }
            self.place.shift(to.by, HZ);
            for _ in 0..self.ready {
                self.place.cut(1, HZ, None);
                self.place.position += u64::from(self.place.lead == 0);
            }
            self.ready = 0;
            let start = self.place.position as i64 - self.place.lead as i64;
            if to.hold {
                self.ready = len;
                return start;
            }
            let cut = self.place.cut(len, HZ, None);
            self.place.position += (len - cut) as u64;
            start
        }
    }

    /// Packets of `len` frames, stamped where they belong plus what `off` says in frames. The
    /// count starts on the first stamp. Gives the moves, and how far off the last packet stands.
    fn followed(len: usize, count: usize, off: impl Fn(usize) -> i64) -> (Vec<(usize, i64)>, i64) {
        let base = 480_000;
        let due = |index: usize| base + (index * len) as i64 + off(index);
        let mut decoder = Counting::at(due(0) as u64);
        let mut last = 0;
        for index in 0..count {
            let pts = stamp(due(index) as u128, HZ);
            last = decoder.take(index, pts, len) - due(index);
        }
        (decoder.moves, last)
    }

    #[test]
    fn a_step_the_next_stamp_bears_out_is_followed_whole_and_one_it_does_not_is_not() {
        let from = |at: usize, by: i64| move |index: usize| if index >= at { by } else { 0 };
        let only = |at: usize, by: i64| move |index: usize| if index == at { by } else { 0 };
        // The packet length, the step at packet 20, both ways and for each kind of step.
        for len in [40, 480, 512, 960, 1024, 1152, 1536, 4096, 65_535] {
            for millis in [6, 10, 21, 60, 85, 99, 101, 150, 700, 1_500, 5_000] {
                for by in [ms(millis), -ms(millis)] {
                    // A stamp said twice, ten milliseconds are let stand.
                    if by == -(len as i64) {
                        continue;
                    }
                    let label = format!("{len} frames, a step of {by}");
                    let (moves, last) = followed(len, 40, from(20, by));
                    assert_eq!(moves.len(), 1, "{label}");
                    assert_eq!(moves[0].0, 21, "{label}");
                    // Stamps are whole nanoseconds, a frame is lost to that.
                    assert!(moves[0].1.abs_diff(by) <= 1 && last.abs() <= 1, "{label}");
                    let (moves, last) = followed(len, 40, only(20, by));
                    assert!(moves.is_empty() && last.abs() <= 1, "{label} in one stamp");
                }
            }
        }
        assert_eq!(followed(1024, 40, from(20, ms(4))), (vec![], -ms(4)), "too little to hear");
    }

    #[test]
    fn a_loss_ahead_of_each_of_two_packets_is_followed_twice() {
        let lost = |index: usize| match index {
            0..20 => 0,
            20 => ms(200),
            _ => ms(400),
        };
        assert_eq!(followed(1024, 40, lost), (vec![(21, ms(200)), (22, ms(200))], 0));
    }

    #[test]
    fn a_wrong_first_stamp_is_left_with_the_second() {
        for by in [ms(80), ms(1_500), -ms(1_500)] {
            let first = |index: usize| if index == 0 { by } else { 0 };
            assert_eq!(followed(1024, 40, first), (vec![(2, -by)], 0));
        }
    }

    #[test]
    fn a_drift_is_followed_each_twenty_milliseconds() {
        for ppm in [-3_000, -1_000, 1_000, 3_000] {
            let drift = |index: usize| (index as i64 * 1024) * ppm / 1_000_000;
            let (moves, last) = followed(1024, 2250, drift);
            assert!(last.abs() < ms(21), "{ppm} ppm leave {last}");
            let due = (48 * ppm.abs() / 1000 / 20) as usize;
            assert!(moves.len().abs_diff(due) <= 1, "{ppm} ppm, {} moves", moves.len());
            assert!(moves.iter().all(|(_, by)| by.abs() <= ms(21)), "{moves:?}");
        }
    }

    /// Off by up to `most` frames each way, the same on every run.
    fn jitter(most: i64) -> impl Fn(usize) -> i64 {
        move |index| {
            // splitmix64
            let mixed = (index as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let mixed = (mixed ^ mixed >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            let mixed = (mixed ^ mixed >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
            ((mixed ^ mixed >> 31) >> 1) as i64 % (2 * most + 1) - most
        }
    }

    #[test]
    fn jitter_is_not_followed() {
        for len in [40, 512, 960, 1024, 1152, 1536] {
            for millis in [2, 5, 10] {
                let (moves, _) = followed(len, 2_000, jitter(ms(millis)));
                let early = moves.iter().all(|(at, by)| *at < 8 && by.abs() <= ms(20));
                assert!(early && moves.len() <= 1, "{len} frames, {millis} ms: {moves:?}");
            }
        }
    }

    #[test]
    fn a_pause_and_a_lasting_step_are_followed_under_jitter() {
        for (by, within) in [(ms(700), 2), (-ms(700), 2), (ms(60), 40), (-ms(60), 40)] {
            let noise = jitter(ms(10));
            let stamps = |index: usize| noise(index) + if index >= 100 { by } else { 0 };
            let (moves, last) = followed(1024, 400, stamps);
            assert!(last.abs() <= ms(40), "{by} leaves {last}");
            let first = moves.iter().find(|(at, _)| *at >= 100).expect("followed");
            assert!(first.0 <= 100 + within, "{by} at {first:?}");
        }
    }

    #[test]
    fn a_held_packet_goes_where_its_stamp_says_when_no_other_comes() {
        let mut follow = Follow::default();
        let second = Timestamp::from_secs(1);
        assert_eq!(follow.stamp(second, 0, HZ), Move::default());
        let held = follow.stamp(Timestamp::from_secs(3), ms(2_000), HZ);
        assert_eq!(held, Move { by: 0, hold: true });
        assert_eq!(follow.unstamped(), ms(2_000));
        assert_eq!(follow.unstamped(), 0, "once");
        let _ = follow.stamp(Timestamp::from_secs(9), ms(5_000), HZ);
        let next = follow.stamp(Timestamp::NONE, 0, HZ);
        assert_eq!(next, Move { by: ms(5_000), hold: false }, "a packet without a stamp");
        let _ = follow.stamp(Timestamp::from_secs(20), ms(5_000), HZ);
        follow.restart();
        assert_eq!(follow.unstamped(), 0, "a flush drops it");
        assert_eq!(follow.stamp(second, 5, 0), Move::default(), "no rate yet");
    }

    #[test]
    fn a_held_parting_is_carried_over_a_change_of_rate() {
        let mut follow = Follow::default();
        let _ = follow.stamp(Timestamp::from_secs(1), 48_000, 48_000);
        let to = follow.stamp(Timestamp::from_millis(1_021), 24_000, 24_000);
        assert_eq!(to, Move { by: 24_000, hold: false });
    }

    #[test]
    fn a_count_moved_back_cuts_what_it_has_been_past_and_starts_over_far_back() {
        let mut place = Place { position: 48_000, lead: 0 };
        place.shift(-1_000, HZ);
        assert_eq!(place, Place { position: 48_000, lead: 1_000 });
        place.shift(400, HZ);
        assert_eq!(place, Place { position: 48_000, lead: 600 });
        assert_eq!(place.parting(Timestamp::from_secs(1), HZ, 0, 0), 600);
        assert_eq!(place.cut(1024, HZ, None), 600);
        place.shift(1_000, HZ);
        assert_eq!(place, Place { position: 49_000, lead: 0 });
        let mut late = Place { position: 3_600 * 48_000, lead: 0 };
        late.shift(-3_599 * 48_000, HZ);
        assert_eq!(late, Place { position: 48_000, lead: 0 }, "a clock that starts over");
        let mut hostile = Place { position: u64::MAX, lead: u64::MAX };
        hostile.shift(i64::MIN, HZ);
        hostile.shift(i64::MAX, HZ);
        let _ = hostile.parting(Timestamp::MAX, MAX_RATE, u64::MAX, usize::MAX);
    }

    /// Stamps of frames `frame` samples long at 48 kHz, one every `per` frames, on a grid of
    /// `grid_ns` (`round` 0 to nearest, 1 down, 2 down and up in turn), `lost.1` frames gone
    /// ahead of stamp `lost.0`. The count starts at the first stamp. Gives the moves.
    fn on_grid(
        frame: u64,
        per: u64,
        grid_ns: u64,
        round: u8,
        phase: u64,
        lost: (u64, u64),
    ) -> Vec<(usize, i64)> {
        let stamped = |sample: u64, k: u64| {
            let ns = sample * 1_000_000_000 / 48_000;
            if grid_ns == 0 {
                return Timestamp(ns);
            }
            let up = match round {
                0 => grid_ns / 2,
                1 => 0,
                _ => (k % 2) * (grid_ns - 1),
            };
            Timestamp((ns + up) / grid_ns * grid_ns)
        };
        let mut decoder = Counting::at(position_at(stamped(phase * frame, 0), HZ));
        for k in 0..400u64 {
            let gone = if k >= lost.0 { lost.1 } else { 0 };
            let pts = stamped((phase + k * per + gone) * frame, k);
            decoder.take(k as usize, pts, (per * frame) as usize);
        }
        decoder.moves
    }

    #[test]
    fn stamps_rounded_past_half_a_short_frame_agree_with_the_count() {
        // TrueHD frames of 40 samples under millisecond stamps, 48 samples apart.
        for per in [1, 2, 3, 5, 6, 7, 24] {
            for phase in 0..6 {
                for round in 0..3 {
                    let got = on_grid(40, per, 1_000_000, round, phase, (u64::MAX, 0));
                    assert!(got.is_empty(), "per {per} phase {phase} round {round}: {got:?}");
                }
            }
        }
    }

    #[test]
    fn stamps_in_steps_of_up_to_a_second_agree_with_the_count() {
        for grid_ms in [5, 10, 20, 40, 120, 200, 1_000] {
            for (frame, per) in [(512, 1), (960, 1), (1024, 1), (1152, 1), (1536, 1), (40, 24)] {
                for round in 0..2 {
                    let got = on_grid(frame, per, grid_ms * 1_000_000, round, 0, (u64::MAX, 0));
                    let early = got.iter().all(|(at, _)| *at < 24);
                    assert!(
                        got.len() <= 1 && early,
                        "{grid_ms} ms, {frame} round {round}: {got:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_first_stamps_of_a_coarse_grid_move_nothing() {
        for (frame, grid_ms) in [(4096, 40), (4096, 20), (1024, 40), (960, 40), (1152, 40)] {
            let got = on_grid(frame, 1, grid_ms * 1_000_000, 0, 0, (u64::MAX, 0));
            assert_eq!(got, [], "{frame} frames, {grid_ms} ms");
        }
        let mut decoder = Counting::at(0);
        for index in 0..100 {
            decoder.take(index, Timestamp::ZERO, 1024);
        }
        assert_eq!(decoder.moves, [], "a stream stamped 0 throughout");
    }

    #[test]
    fn a_frame_lost_under_steady_stamps_is_followed_at_the_next() {
        // AC-3 frames of 1536 samples, two a stamp, the stamps exact.
        for grid_ns in [0, 11_111] {
            assert_eq!(on_grid(1536, 2, grid_ns, 1, 0, (u64::MAX, 0)), [], "grid {grid_ns}");
            let got = on_grid(1536, 2, grid_ns, 1, 0, (100, 1));
            assert!(matches!(got[..], [(101, 1535..=1537)]), "grid {grid_ns}: {got:?}");
        }
        // Under millisecond stamps, AC-3, DTS and AAC.
        for (frame, round) in [(1536, 0), (512, 0), (512, 2), (1024, 0), (1024, 1), (1024, 2)] {
            assert_eq!(on_grid(frame, 1, 1_000_000, round, 0, (u64::MAX, 0)), []);
            let got = on_grid(frame, 1, 1_000_000, round, 0, (100, 1));
            let near = got.iter().all(|(_, by)| by.abs_diff(frame as i64) <= 96);
            assert!(got.len() == 1 && got[0].0 == 101 && near, "{frame} round {round}: {got:?}");
        }
        // A stretch of TrueHD.
        let got = on_grid(40, 3, 1_000_000, 2, 0, (100, 30));
        assert!(got.len() == 1 && got[0].0 == 101, "{got:?}");
    }

    fn grid(n: u64, rate: u32) -> Timestamp {
        Timestamp((u128::from(n) * NANOS / u128::from(rate)) as u64)
    }

    fn brute(first: u64, frames: usize, rate: u32, point: Timestamp) -> usize {
        (0..frames).find(|&k| grid(first + k as u64, rate) >= point).unwrap_or(frames)
    }

    const RATES: [u32; 7] = [8_000, 11_025, 22_050, 44_100, 48_000, 96_000, 192_000];

    #[test]
    fn a_span_is_cut_to_the_first_sample_at_or_after_the_point() {
        for rate in RATES {
            for first in [0u64, 1, 7, 44_099, 1_000_003] {
                let frames = 12;
                let pts = grid(first, rate);
                for k in 0..=frames as u64 + 1 {
                    let on = grid(first + k, rate);
                    for point in [on.saturating_sub(Timestamp(1)), on, Timestamp(on.0 + 1)] {
                        let trim = trim_frames(pts, frames, rate, Some(point));
                        let skip = brute(first, frames, rate, point);
                        assert_eq!(trim.skip, skip, "rate {rate} first {first} point {point:?}");
                        assert_eq!(frames_before(first, frames, rate, Some(point)), skip);
                        let start = first + skip as u64;
                        let end = grid(first + frames as u64, rate);
                        assert_eq!(trim.pts, if skip == 0 { pts } else { grid(start, rate) });
                        assert_eq!(trim.duration, end.saturating_sub(grid(start, rate)));
                        assert!(skip == frames || trim.pts >= point, "what is kept is not before");
                    }
                }
            }
        }
    }

    #[test]
    fn a_seek_to_the_stamp_of_a_sample_lands_on_that_sample() {
        for rate in RATES {
            for n in [0u64, 1, 2, 7, 1151, 44_099, 66_157, 1_000_003, 400_000_000_000] {
                let on = grid(n, rate);
                assert_eq!(position_at(on, rate), n, "rate {rate} sample {n}");
                assert_eq!(frames_before(position_at(on, rate), 64, rate, Some(on)), 0);
                let after = position_at(Timestamp(on.0 + 1), rate);
                assert!(grid(after, rate) > on && after <= n + 1);
            }
        }
    }

    #[test]
    fn a_count_restarts_from_the_stamp_of_the_input_the_first_frame_came_from() {
        let (rate, pts) = (44_100, grid(66_157, 44_100));
        let mut r = Rebase::default();
        r.input(Timestamp::NONE);
        r.input(pts);
        r.input(grid(70_000, rate));
        assert_eq!(r.first_frame(rate), Some(66_157));
        r.input(grid(1, rate));
        assert_eq!((r, r.first_frame(rate)), (Rebase::Counting, None));
        let mut r = Rebase::Open;
        r.input(Timestamp::NONE);
        assert_eq!(r.first_frame(rate), None);
        let mut r = Rebase::Open;
        r.input(pts);
        r.dropped();
        r.input(grid(67_309, rate));
        assert_eq!(r.first_frame(rate), Some(67_309));
        let mut r = Rebase::At(pts);
        assert_eq!(r.first_frame(0), None);
    }

    #[test]
    fn a_delay_is_the_count_of_samples_it_was_written_from() {
        for rate in RATES {
            for n in [0u64, 1, 312, 1024, 1105, 2112, 5186] {
                let exact = u128::from(n) * NANOS;
                let rate_wide = u128::from(rate);
                let (down, up) = ((exact / rate_wide) as u64, exact.div_ceil(rate_wide) as u64);
                for ns in [down, up] {
                    assert_eq!(delay_frames(Timestamp(ns), rate), n, "rate {rate}, {ns} ns");
                }
            }
        }
        assert_eq!(delay_frames(Timestamp::NONE, 48_000), 0, "no delay");
        assert_eq!(delay_frames(Timestamp::MAX, 1), (u64::MAX / 1_000_000_000) + 1);
        assert!(delay_frames(Timestamp::MAX, MAX_RATE) > 1 << 50);
    }

    #[test]
    fn a_packet_stands_its_delay_before_its_stamp_and_what_falls_before_zero_is_cut() {
        assert_eq!(place(0, 1105), Place { position: 0, lead: 1105 });
        assert_eq!(place(1000, 1105), Place { position: 0, lead: 105 });
        assert_eq!(place(1152, 1105), Place { position: 47, lead: 0 });
        assert_eq!(place(96_000, 0), Place { position: 96_000, lead: 0 });
        let mut at = place(0, 1105);
        assert_eq!(at.cut(1152, 48_000, None), 1105);
        assert_eq!(at, Place { position: 0, lead: 0 });
        let mut at = place(0, 1500);
        assert_eq!((at.cut(1152, 48_000, None), at.cut(1152, 48_000, None)), (1152, 348));
        assert_eq!(at, Place { position: 0, lead: 0 });
        let mut at = place(0, 100);
        assert_eq!(at.cut(200, 48_000, Some(grid(50, 48_000))), 150);
        assert_eq!(at, Place { position: 50, lead: 0 });
    }

    #[test]
    fn a_delay_longer_than_the_stream_cuts_all_of_it_and_overflows_nothing() {
        for delay in [delay_frames(Timestamp::from_secs(7_200), 48_000), u64::MAX] {
            let mut at = place(5, delay);
            for _ in 0..4 {
                assert_eq!(at.cut(1152, 48_000, Some(Timestamp::from_secs(1))), 1152);
            }
            assert_eq!(at.position, 0);
            assert_eq!(at.lead, delay - 5 - 4 * 1152);
        }
        assert_eq!(place(u64::MAX, u64::MAX), Place::default());
    }

    #[test]
    fn a_span_cut_into_buffers_is_stamped_as_one_count() {
        for rate in RATES {
            for first in [0u64, 7, 44_099, 1_000_003, 400_000_000_000] {
                let pts = grid(first, rate);
                assert_eq!(time_at(first, rate), pts);
                for (offset, frames) in [(0usize, 1usize), (0, 1024), (1, 1), (333, 691), (4096, 0)]
                {
                    let (at, lasts) = span_at(pts, offset, frames, rate);
                    let start = first + offset as u64;
                    assert_eq!(at, grid(start, rate), "rate {rate} first {first} offset {offset}");
                    assert_eq!(at.saturating_add(lasts), grid(start + frames as u64, rate));
                    assert_eq!(position_at(at, rate), start, "the next element counts on");
                }
            }
        }
        let pts = Timestamp::from_millis(23);
        assert_eq!(span_at(pts, 0, 1024, 44_100).0, pts);
        assert_eq!(span_at(pts, 5, 10, 44_100).0, grid(1020, 44_100));
        let none = (Timestamp::NONE, Timestamp::NONE);
        assert_eq!(span_at(Timestamp::NONE, 5, 10, 44_100), none, "no pts");
        assert_eq!(span_at(pts, 5, 10, 0), none, "no rate");
        assert_eq!(time_at(5, 0), Timestamp::NONE);
    }

    #[test]
    fn the_point_before_inside_at_the_end_and_after() {
        let (rate, frames) = (48_000, 480);
        let pts = Timestamp::from_millis(100);
        let ten_ms = Timestamp::from_millis(10);
        let cut =
            |point_us: u64| trim_frames(pts, frames, rate, Some(Timestamp::from_micros(point_us)));
        assert_eq!(cut(0), Trim { skip: 0, pts, duration: ten_ms }, "long before");
        assert_eq!(cut(100_000), Trim { skip: 0, pts, duration: ten_ms }, "at the start");
        let half = Trim {
            skip: 240,
            pts: Timestamp::from_millis(105),
            duration: Timestamp::from_millis(5),
        };
        assert_eq!(cut(105_000), half, "in the middle");
        let end = Timestamp::from_millis(110);
        assert_eq!(
            cut(110_000),
            Trim { skip: 480, pts: end, duration: Timestamp::ZERO },
            "at the end"
        );
        assert_eq!(cut(500_000), Trim { skip: 480, pts: end, duration: Timestamp::ZERO }, "after");
    }

    #[test]
    fn a_span_that_cannot_be_placed_is_kept_whole() {
        let point = Some(Timestamp::from_secs(9));
        let pts = Timestamp::from_secs(1);
        assert_eq!(trim_frames(Timestamp::NONE, 480, 48_000, point).skip, 0, "no pts");
        assert_eq!(
            trim_frames(pts, 480, 0, point),
            Trim { skip: 0, pts, duration: Timestamp::NONE }
        );
        assert_eq!(trim_frames(pts, 480, 48_000, None).skip, 0, "no point");
        assert_eq!(trim_frames(pts, 480, 48_000, Some(Timestamp::NONE)).skip, 0, "an unset point");
        assert_eq!(trim_frames(pts, 0, 48_000, point).skip, 0, "no frames");
        assert_eq!(frames_before(0, 480, 48_000, None), 0);
        assert_eq!(frames_before(0, 480, 0, point), 0);
        assert_eq!(frames_before(0, 480, 48_000, Some(Timestamp::NONE)), 0);
        assert_eq!(frames_before(u64::MAX, 480, 48_000, point), 0, "far past the point");
    }

    #[test]
    fn a_pts_off_the_grid_is_placed_on_the_next_sample() {
        let pts = Timestamp::from_millis(23);
        let trim = trim_frames(pts, 1024, 44_100, Some(grid(1020, 44_100)));
        assert_eq!((trim.skip, trim.pts), (5, grid(1020, 44_100)));
        assert_eq!(trim.duration, grid(1015 + 1024, 44_100).saturating_sub(grid(1020, 44_100)));
    }

    #[test]
    fn stamps_at_the_end_of_time_do_not_overflow() {
        let pts = Timestamp(Timestamp::MAX.0 - 5);
        let trim = trim_frames(pts, 1 << 20, MAX_RATE, Some(Timestamp::MAX));
        assert!(trim.pts.is_some() && trim.duration.is_some());
    }

    const MAX_RATE: u32 = crate::format::MAX_SAMPLE_RATE;

    fn pcm(frames: usize, format: AudioFormat) -> Vec<u8> {
        (0..frames).flat_map(|k| vec![k as u8; format.frame_stride()]).collect()
    }

    #[test]
    fn bytes_are_cut_in_whole_frames_for_every_format_and_layout() {
        let formats = [
            SampleFormat::U8,
            SampleFormat::S16,
            SampleFormat::S24,
            SampleFormat::S32,
            SampleFormat::F32,
        ];
        for sample in formats {
            for channels in [1u16, 2, 6] {
                let format = AudioFormat::new(48_000, channels, sample);
                let (frames, stride) = (10usize, format.frame_stride());
                let buf = pcm(frames, format);
                let pts = grid(96, 48_000);
                for k in 0..=frames + 2 {
                    let point = grid(96 + k as u64, 48_000);
                    let got = trim_pcm(&buf, format, pts, Some(point));
                    let skip = k.min(frames);
                    assert_eq!(got.skipped, skip, "{sample:?} x{channels} at frame {k}");
                    assert_eq!(got.pcm, &buf[skip * stride..]);
                    assert_eq!(got.pcm.first().copied(), (skip < frames).then_some(skip as u8));
                    assert_eq!(got.pts, grid(96 + skip as u64, 48_000));
                    assert_eq!(got.duration, grid(106, 48_000).saturating_sub(got.pts));
                }
                let whole = trim_pcm(&buf, format, pts, None);
                assert_eq!((whole.pcm, whole.pts, whole.skipped), (&buf[..], pts, 0));
            }
        }
    }

    #[test]
    fn a_partial_frame_stays_with_the_tail_and_goes_with_a_whole_cut() {
        let format = AudioFormat::new(48_000, 2, SampleFormat::S16);
        let mut buf = pcm(4, format);
        buf.extend([0xEE, 0xEE]);
        let pts = grid(0, 48_000);
        let inside = trim_pcm(&buf, format, pts, Some(grid(3, 48_000)));
        assert_eq!(inside.pcm, &[3, 3, 3, 3, 0xEE, 0xEE]);
        let after = trim_pcm(&buf, format, pts, Some(grid(4, 48_000)));
        assert!(after.pcm.is_empty() && after.skipped == 4);
        let none = AudioFormat::new(48_000, 0, SampleFormat::S16);
        assert_eq!(trim_pcm(&buf, none, pts, Some(grid(4, 48_000))).pcm, &buf[..]);
    }
}
