//! Where a seek lands in a transport stream read by range, by bisecting the decode stamps of the
//! key stream's PES packets. The landing is the last packet of the key stream starting a PES
//! packet at or before the target, between the index entries around it.
//!
//! Stamps ascend up to a clock break only. [`Bisect::checked`] looks over the way to the landing
//! for one, by stamps that step back and stretches with far more or less time than their bytes
//! are due, and stops at the first break ahead of the target.

use crate::mpegts::packet::{PACKET_LEN, PF_PAYLOAD, PF_UNIT_START, parse_packet, payload};
use crate::mpegts::pes::parse_pes_header;
use crate::mpegts::sync::{self, PacketSize, framed_len, only, sync_offset};
use crate::mpegts::time::DEFAULT_MAX_STEP;

/// The bytes of a probe, a few hundred packets.
pub const PROBE_LEN: u32 = 64 << 10;
/// The most a probe grows to while it reads on past windows without a start.
const PROBE_LEN_MAX: u32 = 1 << 20;
/// How far a probe reads on for a start, past the largest picture expected.
const READ_ON_MAX: u64 = 4 << 20;
/// Probes a seek takes at most before landing on the best packet found.
pub const PROBES_MAX: u32 = 96;
/// Sync bytes in a row that frame a probe, the demuxer's default.
const CONFIRM: usize = crate::mpegts::SYNC_CONFIRM_DEFAULT as usize;

const MODULUS: i64 = 1 << 33;

/// What a look into a long stretch reads first, one start will do.
const LOOK_LEN: u32 = 16 << 10;
/// Starts kept of the way to the landing, four a probe at most.
const SEEN_MAX: usize = 128;
/// Looks spent on stretches that seem uneven, as many halve a quarter of 16 GB down to a probe.
const SPARE: u32 = 16;
/// The way is looked at in this many stretches at least.
const SHARES: i128 = 4;
/// Further ahead than this the clock broke, and further back than the reorder of pictures.
const STEP: i64 = DEFAULT_MAX_STEP as i64;
const REORDER: i64 = 90_000 / 2;

/// Maps a raw 33-bit stamp to 90 kHz ticks since the file's first, the congruent value at or past
/// `slack` ticks ahead of the start, so a file starting near the wrap reads on across it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Base {
    pub origin: i64,
    pub slack: i64,
}

impl Base {
    pub fn ticks(&self, raw: u64) -> i64 {
        let origin = i128::from(self.origin);
        let floor = origin - i128::from(self.slack);
        let raw_mod = i128::from(raw % (MODULUS as u64));
        let offset = (raw_mod - floor).rem_euclid(i128::from(MODULUS));
        (floor + offset - origin).clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
    }
}

/// A PES packet start of the key stream, the byte of its transport packet and its decode time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Landing {
    pub at: u64,
    pub ticks: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Probe {
        at: u64,
        len: u32,
    },
    Land(Option<Landing>),
    /// The clock breaks ahead of the target, behind the unit `last` and at `next` the latest.
    Break {
        last: Landing,
        next: u64,
    },
}

/// Whether the clock breaks between two starts in a row.
fn breaks(before: i64, ticks: i64) -> bool {
    ticks.saturating_add(REORDER) < before || ticks.saturating_sub(before) > STEP
}

/// A start read on the way and the byte from which all up to it was read. One right behind the
/// start before it when that is all in between.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Seen {
    at: u64,
    ticks: i64,
    from: u64,
}

/// The starts kept, by byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Way {
    seen: [Seen; SEEN_MAX],
    len: usize,
}

impl Way {
    fn starts(&self) -> &[Seen] {
        &self.seen[..self.len]
    }

    /// False when it is full.
    fn keep(&mut self, seen: Seen) -> bool {
        let at = self.starts().partition_point(|other| other.at < seen.at);
        if let Some(same) = self.seen[..self.len].get_mut(at).filter(|other| other.at == seen.at) {
            same.from = same.from.min(seen.from);
            return true;
        }
        if self.len == SEEN_MAX {
            return false;
        }
        self.seen.copy_within(at..self.len, at + 1);
        self.seen[at] = seen;
        self.len += 1;
        true
    }

    /// Those from byte `from` on lie behind a break or the landing.
    fn cut(&mut self, from: u64) {
        self.len = self.starts().partition_point(|seen| seen.at < from);
    }

    /// The first break the starts tell of, with what lies between them read or not.
    fn broken(&self) -> Option<(Seen, Seen)> {
        let told = |pair: &&[Seen]| {
            let next = pair[0].at.saturating_add(1) == pair[1].from;
            pair[1].ticks.saturating_add(REORDER) < pair[0].ticks
                || next && breaks(pair[0].ticks, pair[1].ticks)
        };
        self.starts().windows(2).find(told).map(|pair| (pair[0], pair[1]))
    }

    /// The last at or before `target` ahead of a break.
    fn last(&self, target: i64) -> Option<Landing> {
        let end = self.broken().map_or(u64::MAX, |pair| pair.1.at);
        let ahead = self.starts().iter().take_while(|seen| seen.at < end && seen.ticks <= target);
        ahead.last().map(|seen| Landing { at: seen.at, ticks: seen.ticks })
    }

    /// Whether all from the first to the one at `at` was read.
    fn read_to(&self, at: u64) -> bool {
        let mut upto = self.starts().windows(2).take_while(|pair| pair[1].at <= at);
        upto.all(|pair| pair[1].from <= pair[0].at.saturating_add(1))
    }

    /// Whether the way takes less than half the time its bytes are due by the stretches of it read,
    /// as where parts alike follow each other.
    fn short(&self) -> bool {
        let (Some(first), Some(last)) = (self.starts().first(), self.starts().last()) else {
            return false;
        };
        let took = |from: &Seen, upto: &Seen| {
            (i128::from(upto.ticks) - i128::from(from.ticks), i128::from(upto.at - from.at))
        };
        let read = self.starts().windows(2).filter(|pair| pair[1].from <= pair[0].at);
        let (ticks, bytes) = read.fold((0, 0), |sum, pair| {
            let of = took(&pair[0], &pair[1]);
            (sum.0 + of.0, sum.1 + of.1)
        });
        let (way, long) = took(first, last);
        bytes > 0 && ticks * long / bytes > (2 * way).max(way + i128::from(STEP))
    }

    /// The unread stretch whose time is furthest off what its bytes are due, by a step of the
    /// clock and a third of it, else one wider than one of `shares` of the way. Then one longer
    /// than a step with no start in most of it, stuffing between two parts may be as long as due.
    fn uneven(&self, shares: i128) -> Option<(Seen, Seen)> {
        let (first, last) = (self.starts().first()?, self.starts().last()?);
        let bytes = i128::from(last.at.checked_sub(first.at).filter(|bytes| *bytes > 0)?);
        let ticks = i128::from(last.ticks) - i128::from(first.ticks);
        let unread = || self.starts().windows(2).filter(|pair| pair[1].from > pair[0].at + 1);
        let off = |pair: &[Seen]| {
            let due = ticks * i128::from(pair[1].at - pair[0].at) / bytes;
            let off = (i128::from(pair[1].ticks) - i128::from(pair[0].ticks) - due).abs();
            (off > i128::from(STEP).max(due / 3)).then_some(off)
        };
        let wide = |pair: &&[Seen]| i128::from(pair[1].from - pair[0].at) > bytes / shares;
        let worst = unread().filter(|pair| off(pair).is_some()).max_by_key(|pair| off(pair));
        let hollow = |pair: &&[Seen]| {
            let left = pair[1].from - pair[0].at;
            breaks(pair[0].ticks, pair[1].ticks)
                && left <= (pair[1].at - pair[1].from).min(u64::from(PROBE_LEN_MAX))
        };
        let next = worst.or_else(|| unread().find(wide)).or_else(|| unread().find(hollow));
        next.map(|pair| (pair[0], pair[1]))
    }
}

/// A look into the unread stretch between two starts, its first probe at `from`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Look {
    from: u64,
    upto: u64,
    /// The start at the end of the stretch.
    next: Seen,
}

/// What a checked bisection keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Check {
    way: Way,
    look: Option<Look>,
    /// The start behind the best one, past the target or behind a break.
    after: Option<Seen>,
    spare: u32,
    over: Option<Step>,
}

/// A probe going on behind a window that held no start, a picture larger than it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReadOn {
    /// Where the first window began, the new upper bound when no start at or before the target
    /// follows.
    from: u64,
    at: u64,
    len: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bisect {
    base: Base,
    /// The lower bound it started from or a byte ahead of it, where a target ahead of every unit
    /// in bounds lands.
    floor: u64,
    pid: u16,
    size: PacketSize,
    target: i64,
    len: u64,
    lo: u64,
    hi: u64,
    best: Option<Landing>,
    probes: u32,
    read_on: Option<ReadOn>,
    check: Option<Check>,
}

impl Bisect {
    /// The landing for `target` ticks since the file's first, on PID `pid`, between bytes `lo`
    /// and `hi` of a file `len` bytes long.
    pub fn new(
        base: Base,
        pid: u16,
        size: PacketSize,
        target: i64,
        bounds: (u64, u64),
        len: u64,
    ) -> Self {
        let (lo, hi) = (bounds.0.min(len), bounds.1.min(len));
        let hi = hi.max(lo);
        let (best, probes, read_on) = (None, 0, None);
        let check = None;
        Bisect { base, floor: lo, pid, size, target, len, lo, hi, best, probes, read_on, check }
    }

    /// A target ahead of every unit in bounds lands at `floor`, no further than the lower bound.
    #[must_use]
    pub fn landing_from(mut self, floor: u64) -> Self {
        self.floor = floor.min(self.lo);
        self
    }

    /// Looks for a clock break on the way to the landing. It reads the lower bound first.
    #[must_use]
    pub fn checked(mut self) -> Self {
        let way = Way { seen: [Seen::default(); SEEN_MAX], len: 0 };
        self.check = Some(Check { way, look: None, after: None, spare: SPARE, over: None });
        self
    }

    pub fn floor(&self) -> u64 {
        self.floor
    }

    pub fn probes(&self) -> u32 {
        self.probes
    }

    pub fn step(&self) -> Step {
        // The lower bound starts the line the target is on, later parts may hold its stamps again.
        if self.target <= 0 {
            return Step::Land(None);
        }
        if let Some(check) = &self.check {
            match (check.over, check.look) {
                (Some(over), _) => return over,
                _ if self.probes >= PROBES_MAX => return Step::Land(check.way.last(self.target)),
                (None, Some(look)) => return self.look_at(look),
                (None, None) => {}
            }
        }
        if self.lo >= self.hi || self.probes >= PROBES_MAX {
            return Step::Land(self.best);
        }
        let probe = u64::from(PROBE_LEN);
        let (at, len) = match self.read_on {
            Some(on) => (
                on.at,
                u64::from(on.len).min(self.hi.saturating_sub(on.at).saturating_add(self.over())),
            ),
            None if self.hi - self.lo <= probe => {
                (self.lo, (self.hi - self.lo).saturating_add(self.over()).min(probe))
            }
            None if self.check.is_some() && self.probes == 0 => (self.lo, probe),
            None => (self.lo + (self.hi - self.lo) / 2, probe),
        };
        match len.min(self.len.saturating_sub(at)) {
            0 => Step::Land(self.best),
            n => Step::Probe { at, len: n as u32 },
        }
    }

    /// A packet starting just short of a bound and the packets that confirm its sync.
    fn over(&self) -> u64 {
        (CONFIRM * framed_len(self.size)) as u64
    }

    /// The window behind the one of `len` bytes at `at` that held no start, the packets that
    /// confirm a sync read again. None at the upper bound or [`READ_ON_MAX`] behind `from`.
    fn behind(&self, from: u64, at: u64, len: usize) -> Option<ReadOn> {
        let next = at.saturating_add(len as u64).saturating_sub(self.over());
        let grown = u32::try_from(len)
            .unwrap_or(u32::MAX)
            .saturating_mul(2)
            .clamp(PROBE_LEN, PROBE_LEN_MAX);
        let reads_on = next > at && next < self.hi && next.saturating_sub(from) < READ_ON_MAX;
        reads_on.then_some(ReadOn { from, at: next, len: grown })
    }

    fn look_at(&self, look: Look) -> Step {
        let wide = look.upto.saturating_sub(look.from) > u64::from(PROBE_LEN);
        let first = if wide { LOOK_LEN } else { PROBE_LEN };
        let (at, len) = self.read_on.map_or((look.from, first), |on| (on.at, on.len));
        let rest = look.upto.saturating_sub(at).saturating_add(self.over());
        let len = u64::from(len).min(rest).min(self.len.saturating_sub(at));
        Step::Probe { at, len: len as u32 }
    }

    /// The probe at byte `at` came back as `data`.
    pub fn served(&mut self, at: u64, data: &[u8]) {
        self.probes = self.probes.saturating_add(1);
        match self.check.as_ref().and_then(|check| check.look) {
            Some(look) => self.looked(look, at, data),
            None => {
                self.halve(at, data);
                if let Some(check) = self.check.as_mut() {
                    check.way.cut(self.hi);
                    // the window it is in was read up to it
                    let from = check.way.starts().last().map(|seen| seen.at);
                    if let Some((from, best)) = from.zip(self.best).filter(|(at, b)| *at < b.at) {
                        check.way.keep(Seen { at: best.at, ticks: best.ticks, from });
                    }
                }
            }
        }
        self.go_on();
    }

    /// Keeps the starts of a window read from `from` on that lie in `bounds`, the first and last
    /// of each stretch on one clock. Whether it held one and came to the upper bound.
    fn keep(&mut self, at: u64, data: &[u8], from: u64, bounds: (u64, u64)) -> (bool, bool) {
        let (size, pid, base) = (self.size, self.pid, self.base);
        let Some(check) = self.check.as_mut() else { return (false, true) };
        let (mut first, mut last): (Option<Seen>, Option<Seen>) = (None, None);
        let (mut whole, mut room) = (false, true);
        let mut starts = Starts::new(data, size, pid);
        while let Some((pos, raw)) = starts.next() {
            let start = at.saturating_add(pos as u64);
            if start < bounds.0 {
                continue;
            }
            if start >= bounds.1 {
                whole = true;
                break;
            }
            let ticks = base.ticks(raw);
            let seen = match last {
                None => Seen { at: start, ticks, from },
                Some(before) if breaks(before.ticks, ticks) => {
                    room &= check.way.keep(before);
                    Seen { at: start, ticks, from: before.at.saturating_add(1) }
                }
                Some(before) => {
                    let from = first.map_or(before.at, |first| first.at);
                    last = Some(Seen { at: start, ticks, from });
                    continue;
                }
            };
            room &= check.way.keep(seen);
            (first, last) = (Some(seen), Some(seen));
        }
        room &= last.is_none_or(|last| check.way.keep(last));
        // more breaks than are kept
        check.spare = if room { check.spare } else { 0 };
        (last.is_some(), whole)
    }

    /// The window of a look came back.
    fn looked(&mut self, look: Look, at: u64, data: &[u8]) {
        let from = self.read_on.take().map_or(at, |on| on.from);
        let (found, whole) = self.keep(at, data, from, (look.from, look.upto));
        let end = at.saturating_add(data.len() as u64);
        let whole = whole || data.is_empty() || end >= look.upto.saturating_add(self.over());
        if !found && !whole {
            self.read_on = self.behind(from, at, data.len()).filter(|on| on.at < look.upto);
            if self.read_on.is_some() {
                return;
            }
        }
        let Some(check) = self.check.as_mut() else { return };
        check.look = None;
        // no start left between the last found and the next, or none from the look on
        let last = check.way.starts().iter().rev().find(|seen| seen.at < look.next.at);
        let last = last.map_or(0, |last| last.at.saturating_add(1));
        if !found || whole {
            let from = if found { last } else { look.from.max(last) };
            check.way.keep(Seen { from, ..look.next });
        }
    }

    /// What comes next once a probe was read, in a checked bisection.
    fn go_on(&mut self) {
        let (lo, hi, target, best, read_on) =
            (self.lo, self.hi, self.target, self.best, self.read_on.is_some());
        let Some(check) = self.check.as_mut().filter(|check| check.look.is_none()) else { return };
        let told = check.way.broken();
        // Read on from the lower bound up to a break, no other lies ahead of it.
        let found = told.filter(|(_, next)| check.way.read_to(next.at));
        if found.is_none() && (lo < hi || read_on) {
            return;
        }
        if let Some((last, next)) = told {
            if next.from > last.at.saturating_add(1) {
                return self.look(last, next);
            }
            check.after = Some(next);
            check.way.cut(next.at);
        } else if let Some(best) = best {
            check.way.cut(best.at.saturating_add(1));
        }
        // No start past the target up to the end, more likely it lies behind a break.
        let doubt = check.after.is_none() || check.way.short();
        let shares = if doubt { 4 * SHARES } else { SHARES };
        if check.spare > 0
            && let Some((last, next)) = check.way.uneven(shares)
        {
            check.spare -= 1;
            return self.look(last, next);
        }
        let Some(&last) = check.way.starts().last() else {
            check.over = Some(Step::Land(best));
            return;
        };
        let past = check.way.starts().iter().position(|seen| seen.ticks > target);
        if let Some(past) = past {
            // the target lies on the line ahead of the break
            let next = check.way.seen[past];
            let last = past.checked_sub(1).map(|before| check.way.seen[before]);
            check.way.cut(next.at);
            check.after = Some(next);
            self.best = last.map(|last| Landing { at: last.at, ticks: last.ticks });
            (self.lo, self.hi) = (last.map_or(self.floor, |last| last.at + 1), next.at);
            if self.lo < self.hi {
                return;
            }
            check.over = Some(Step::Land(self.best));
            return;
        }
        let landing = Landing { at: last.at, ticks: last.ticks };
        let far = target.saturating_sub(last.ticks) > STEP;
        let next = check.after.filter(|next| far && breaks(last.ticks, next.ticks));
        check.over = Some(match next {
            Some(next) => Step::Break { last: landing, next: next.at },
            None => Step::Land(Some(landing)),
        });
    }

    /// Looks into the unread stretch between two starts, a small one is read through.
    fn look(&mut self, last: Seen, next: Seen) {
        let (lo, hi) = (last.at.saturating_add(1), next.from);
        let wide = hi.saturating_sub(lo) > u64::from(PROBE_LEN);
        let from = if wide { lo + (hi - lo) / 2 } else { lo };
        if let Some(check) = self.check.as_mut() {
            check.look = Some(Look { from, upto: hi, next });
        }
    }

    /// Narrows the bounds by a window at `at`.
    fn halve(&mut self, at: u64, data: &[u8]) {
        let from = self.read_on.take().map_or(at, |on| on.from);
        let mut found = false;
        self.keep(at, data, from, (self.lo, self.hi));
        let mut starts = Starts::new(data, self.size, self.pid);
        while let Some((pos, raw)) = starts.next() {
            let Some(start) = at.checked_add(pos as u64) else {
                break;
            };
            if start >= self.hi {
                break;
            }
            if start < self.lo {
                continue;
            }
            let ticks = self.base.ticks(raw);
            if ticks > self.target {
                self.hi = if found { start } else { from.max(self.lo) };
                if let Some(check) = self.check.as_mut() {
                    check.after = Some(Seen { at: start, ticks, from: self.hi });
                }
                return;
            }
            found = true;
            self.best = Some(Landing { at: start, ticks });
            self.lo = start.saturating_add(1);
        }
        if found {
            return;
        }
        self.read_on = self.behind(from, at, data.len());
        if self.read_on.is_none() {
            self.hi = self.hi.min(from.max(self.lo));
        }
    }
}

/// The PES packet starts of one PID in a window, each as the offset of its framed packet and its
/// raw decode stamp, else its presentation stamp. Framing is found again past a broken packet.
struct Starts<'a> {
    data: &'a [u8],
    /// Where the next sync byte is looked for while unframed.
    from: usize,
    /// The sync byte of the next packet once framed.
    framed: Option<usize>,
    size: PacketSize,
    pid: u16,
}

impl<'a> Starts<'a> {
    fn new(data: &'a [u8], size: PacketSize, pid: u16) -> Self {
        Starts { data, from: 0, framed: None, size, pid }
    }

    fn next(&mut self) -> Option<(usize, u64)> {
        let (stride, lead) = (framed_len(self.size), sync_offset(self.size));
        loop {
            let pos = match self.framed {
                Some(pos) => pos,
                None => {
                    let s =
                        sync::scan(self.data, self.from, CONFIRM, only(self.size), self.data.len());
                    s.size?;
                    s.at
                }
            };
            let raw: &[u8; PACKET_LEN] = self.data.get(pos..pos + PACKET_LEN)?.try_into().ok()?;
            let Ok(pkt) = parse_packet(raw) else {
                (self.framed, self.from) = (None, pos + 1);
                continue;
            };
            self.framed = Some(pos + stride);
            let start = pkt.flags & (PF_UNIT_START | PF_PAYLOAD) == PF_UNIT_START | PF_PAYLOAD;
            if pkt.pid != self.pid || !start || pos < lead {
                continue;
            }
            let stamp =
                parse_pes_header(payload(raw, &pkt)).ok().flatten().and_then(|h| h.dts.or(h.pts));
            if let Some(raw) = stamp {
                return Some((pos - lead, raw));
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // test vectors
mod tests {
    use super::*;

    const PID: u16 = 0x100;

    /// One transport packet of `pid` opening a PES packet stamped `dts`, or carrying its rest.
    fn packet(pid: u16, dts: Option<u64>) -> [u8; PACKET_LEN] {
        let mut p = [0xFFu8; PACKET_LEN];
        let unit = if dts.is_some() { 0x40 } else { 0 };
        p[..4].copy_from_slice(&[0x47, unit | (pid >> 8) as u8, pid as u8, 0x10]);
        if let Some(dts) = dts {
            let stamp = |prefix: u8, t: u64| {
                [
                    prefix << 4 | ((t >> 29) as u8 & 0x0E) | 1,
                    (t >> 22) as u8,
                    ((t >> 14) as u8 & 0xFE) | 1,
                    (t >> 7) as u8,
                    ((t << 1) as u8) | 1,
                ]
            };
            // a video PES header with PTS a frame past the DTS
            p[4..13].copy_from_slice(&[0, 0, 1, 0xE0, 0, 0, 0x80, 0xC0, 10]);
            p[13..18].copy_from_slice(&stamp(3, (dts + 3600) % (1 << 33)));
            p[18..23].copy_from_slice(&stamp(1, dts));
        }
        p
    }

    /// `units` PES packets of PID 0x100 a frame apart from `first`, each two packets with an
    /// audio packet of PID 0x101 between, framed as `size`.
    fn file(units: u64, first: u64, size: PacketSize) -> Vec<u8> {
        let mut f = Vec::new();
        let mut put = |p: [u8; PACKET_LEN]| {
            if size == PacketSize::M2ts192 {
                f.extend_from_slice(&[0; 4]);
            }
            f.extend_from_slice(&p);
            if size == PacketSize::Fec204 {
                f.extend_from_slice(&[0; 16]);
            }
        };
        for n in 0..units {
            put(packet(PID, Some((first + n * 3600) % (1 << 33))));
            put(packet(0x101, Some((first + n * 3600) % (1 << 33))));
            put(packet(PID, None));
        }
        f
    }

    fn land(
        f: &[u8],
        base: Base,
        size: PacketSize,
        target: i64,
        bounds: (u64, u64),
    ) -> (Option<Landing>, u32) {
        let mut b = Bisect::new(base, PID, size, target, bounds, f.len() as u64);
        loop {
            match b.step() {
                Step::Probe { at, len } => {
                    let end = (at + u64::from(len)).min(f.len() as u64);
                    b.served(at, &f[at as usize..end as usize]);
                }
                Step::Land(l) => return (l, b.probes()),
                Step::Break { .. } => panic!("not looked for"),
            }
        }
    }

    #[test]
    fn lands_on_the_last_unit_of_the_pid_at_or_before_the_target() {
        for size in [PacketSize::Ts188, PacketSize::M2ts192, PacketSize::Fec204] {
            let unit = 3 * framed_len(size) as u64;
            let f = file(20_000, 50_000, size);
            let base = Base { origin: 50_000, slack: 90_000 };
            for target in [1, 3599, 3600, 10_000_000, 19_999 * 3600, 4_000_000_000] {
                let (l, probes) = land(&f, base, size, target, (0, f.len() as u64));
                let n = (target as u64 / 3600).min(19_999);
                let want = Landing { at: n * unit, ticks: n as i64 * 3600 };
                assert_eq!(l, Some(want), "{size:?} target {target}");
                assert!(probes < 24, "{size:?} {probes} probes");
            }
            for target in [-1, 0] {
                let at_floor = land(&f, base, size, target, (0, f.len() as u64));
                assert_eq!(at_floor, (None, 0), "no further than the start");
            }
        }
    }

    /// `units` PES packets a frame apart from 0, each a stamped packet and `rest` without a start.
    fn large_units(
        units: u64,
        rest: impl Fn(u64) -> usize,
        size: PacketSize,
    ) -> (Vec<u8>, Vec<u64>) {
        let (mut f, mut starts) = (Vec::new(), Vec::new());
        let put = |f: &mut Vec<u8>, p: [u8; PACKET_LEN]| {
            if size == PacketSize::M2ts192 {
                f.extend_from_slice(&[0; 4]);
            }
            f.extend_from_slice(&p);
        };
        for n in 0..units {
            starts.push(f.len() as u64);
            put(&mut f, packet(PID, Some(n * 3600)));
            (0..rest(n)).for_each(|_| put(&mut f, packet(PID, None)));
        }
        (f, starts)
    }

    #[test]
    fn units_larger_than_a_probe_land_at_the_last_at_or_before_the_target() {
        // some 100 KiB a unit and a 1 MiB one every 24th
        let rest = |n: u64| if n.is_multiple_of(24) { 5_600 } else { 540 };
        for size in [PacketSize::Ts188, PacketSize::M2ts192] {
            let (f, starts) = large_units(400, rest, size);
            let base = Base { origin: 0, slack: 90_000 };
            let len = f.len() as u64;
            for n in (0..400).step_by(7).chain([23, 24, 25, 399]) {
                let target = n as i64 * 3600 + 1800;
                let (l, probes) = land(&f, base, size, target, (0, len));
                let want = Landing { at: starts[n], ticks: n as i64 * 3600 };
                assert_eq!(l, Some(want), "{size:?} unit {n}");
                assert!(probes < PROBES_MAX / 2, "{size:?} unit {n} {probes} probes");
            }
        }
    }

    #[test]
    fn a_stretch_without_a_unit_is_not_read_through() {
        let size = PacketSize::Ts188;
        // ten units, then 56 MB of nothing the stream starts in
        let (f, starts) = large_units(10, |n| if n == 9 { 300_000 } else { 540 }, size);
        let base = Base { origin: 0, slack: 90_000 };
        let mut b = Bisect::new(base, PID, size, 90_000, (0, f.len() as u64), f.len() as u64);
        let mut read = 0;
        let l = loop {
            match b.step() {
                Step::Probe { at, len } => {
                    read += len as usize;
                    b.served(at, &f[at as usize..at as usize + len as usize]);
                }
                Step::Land(l) => break l,
                Step::Break { .. } => panic!("not looked for"),
            }
        };
        assert_eq!(l, Some(Landing { at: starts[9], ticks: 9 * 3600 }));
        assert!(b.probes() < PROBES_MAX, "{} probes", b.probes());
        assert!(read < f.len() / 2, "{read} of {} bytes", f.len());
    }

    #[test]
    fn a_stamp_rate_that_varies_lands_where_the_stamps_say() {
        // past the first thousand units each takes two packets, not three
        let size = PacketSize::Ts188;
        let mut f = file(1000, 0, size);
        let slow = file(10_000, 1000 * 3600, size);
        f.extend(slow.iter().enumerate().filter(|(i, _)| (i / 188) % 3 != 2).map(|(_, b)| *b));
        let base = Base { origin: 0, slack: 90_000 };
        let target = 4000 * 3600;
        let (l, _) = land(&f, base, size, target, (0, f.len() as u64));
        let l = l.expect("a landing");
        assert_eq!(l.ticks, target, "the unit stamped at the target");
        assert_eq!(l.at, 1000 * 3 * 188 + 3000 * 2 * 188);
    }

    #[test]
    fn the_bounds_keep_the_landing_inside_them() {
        let size = PacketSize::Ts188;
        let f = file(5000, 0, size);
        let base = Base { origin: 0, slack: 90_000 };
        let unit = 3 * 188;
        let (l, probes) = land(&f, base, size, 3000 * 3600, (2000 * unit, 4000 * unit));
        assert_eq!(l.map(|l| l.at), Some(3000 * unit));
        assert!(probes < 16, "{probes} probes");
        let (l, _) = land(&f, base, size, 1000 * 3600, (2000 * unit, 4000 * unit));
        assert_eq!(l, None, "the target behind the lower bound");
    }

    #[test]
    fn framing_is_found_again_past_a_broken_packet_and_a_cut_start() {
        let size = PacketSize::Ts188;
        let mut f = file(400, 0, size);
        // a broken sync byte in the 100th unit and a probe that starts mid packet
        f[100 * 3 * 188] = 0x00;
        let base = Base { origin: 0, slack: 90_000 };
        let mut s = Starts::new(&f[77..], size, PID);
        let mut seen = Vec::new();
        while let Some((pos, raw)) = s.next() {
            seen.push((pos + 77, base.ticks(raw)));
        }
        assert_eq!(seen.len(), 398, "every unit but the cut first and the broken one");
        assert_eq!(seen[0], (3 * 188, 3600));
        assert!(!seen.iter().any(|&(_, t)| t == 100 * 3600));
        assert_eq!(seen[99], (101 * 3 * 188, 101 * 3600));
    }

    #[test]
    fn the_clock_reads_on_across_the_wrap() {
        let first = (1 << 33) - 900_000;
        let size = PacketSize::Ts188;
        let f = file(2000, first, size);
        let base = Base { origin: first as i64, slack: 90_000 };
        assert_eq!(base.ticks(first), 0);
        assert_eq!(base.ticks(100), 900_100);
        let (l, _) = land(&f, base, size, 1_500_000, (0, f.len() as u64));
        assert_eq!(l.map(|l| l.at), Some(416 * 3 * 188));
    }

    #[test]
    fn extreme_base_and_bounds_never_overflow() {
        let min_origin = Base { origin: i64::MIN, slack: i64::MAX };
        let _ = min_origin.ticks(u64::MAX);
        let _ = min_origin.ticks(0);
        let max_origin = Base { origin: i64::MAX, slack: i64::MIN };
        let _ = max_origin.ticks(u64::MAX);
        let _ = max_origin.ticks(0);

        let sample = file(10, 0, PacketSize::Ts188);
        let mut bisect = Bisect::new(
            min_origin,
            PID,
            PacketSize::Ts188,
            i64::MAX,
            (u64::MAX - 4096, u64::MAX),
            u64::MAX,
        );
        for _ in 0..=PROBES_MAX {
            match bisect.step() {
                Step::Probe { at, len } => {
                    assert!(len > 0);
                    bisect.served(at, &sample);
                }
                Step::Land(_) | Step::Break { .. } => return,
            }
        }
        panic!("extreme bisect did not land");
    }

    /// Parts of a film one behind the other, of `units` a frame apart from `first` each, and the
    /// byte each starts at.
    fn parts(of: &[(u64, u64)], size: PacketSize) -> (Vec<u8>, Vec<u64>) {
        let (mut film, mut starts) = (Vec::new(), Vec::new());
        for &(units, first) in of {
            starts.push(film.len() as u64);
            film.extend(file(units, first, size));
        }
        (film, starts)
    }

    fn checked(film: &[u8], target: i64) -> (Step, u32) {
        let (size, len) = (PacketSize::Ts188, film.len() as u64);
        let base = Base { origin: 0, slack: STEP };
        let mut bisect = Bisect::new(base, PID, size, target, (0, len), len).checked();
        loop {
            match bisect.step() {
                Step::Probe { at, len } => {
                    let end = (at as usize + len as usize).min(film.len());
                    bisect.served(at, &film[at as usize..end]);
                }
                over => return (over, bisect.probes()),
            }
        }
    }

    /// A target ahead of the break lands there, whatever the parts behind hold. One behind it is
    /// told the units around the break.
    #[test]
    fn a_checked_bisection_stops_at_the_first_break_ahead_of_the_target() {
        const MINUTE: u64 = 1_500;
        let unit = 3 * 188;
        for (what, second) in [("alike", 0), ("ahead", 1_000_000_000), ("a bit back", 1_200)] {
            for (first, rest) in [(4, 4), (3, 9), (9, 2)].map(|(a, b)| (a * MINUTE, b * MINUTE)) {
                let (film, starts) =
                    parts(&[(first, 0), (rest, second * 3600 % (1 << 33))], PacketSize::Ts188);
                for at in (1..first + rest).step_by(311) {
                    let (step, probes) = checked(&film, at as i64 * 3600);
                    let case = format!("{what}, {first} and {rest} units, to {at}");
                    let last = Landing { at: (first - 1) * unit, ticks: (first as i64 - 1) * 3600 };
                    let want = match at {
                        at if at < first => {
                            Step::Land(Some(Landing { at: at * unit, ticks: at as i64 * 3600 }))
                        }
                        at if (at + 1 - first) * 3600 <= STEP as u64 => Step::Land(Some(last)),
                        _ => Step::Break { last, next: starts[1] },
                    };
                    assert_eq!(step, want, "{case}");
                    assert!(probes < 60, "{case}, {probes} probes");
                }
            }
        }
    }

    /// Stuffing between two parts takes the bytes the step of the clock is due, so no stretch is
    /// uneven.
    #[test]
    fn a_checked_bisection_reads_the_stuffing_ahead_of_a_break_as_long_as_due() {
        let mut wrong = Vec::new();
        for (units, stuffed) in [45, 100, 400]
            .into_iter()
            .flat_map(|units| (600..1_800).step_by(100).map(move |stuffed| (units, stuffed)))
        {
            let mut film = file(units, 0, PacketSize::Ts188);
            let ticks = (units as i64 - 1) * 3600;
            let last = Landing { at: (units - 1) * 564, ticks };
            film.extend(packet(0x1FFF, None).repeat(stuffed));
            let next = film.len() as u64;
            film.extend(file(units, ticks as u64 + 951_000, PacketSize::Ts188));
            for at in [22, 30, 44] {
                let (step, probes) = checked(&film, ticks + 951_000 + at * 3600);
                if step != (Step::Break { last, next }) || probes > 60 {
                    wrong.push((units, stuffed, at, step, probes));
                }
            }
        }
        assert!(wrong.is_empty(), "{} {wrong:?}", wrong.len());
    }

    /// A film without a break costs few probes more, also where its rate varies.
    #[test]
    fn a_checked_bisection_of_one_clock_lands_where_the_plain_one_does() {
        let size = PacketSize::Ts188;
        let even = file(60_000, 0, size);
        let slow = file(20_000, 0, size);
        let kept = |at: usize| (at / 188) % 3 != 1 || (at / 188 / 9_000) % 2 == 0;
        let uneven: Vec<u8> =
            slow.iter().enumerate().filter(|(at, _)| kept(*at)).map(|(_, byte)| *byte).collect();
        let base = Base { origin: 0, slack: STEP };
        for (film, units) in [(&even, 60_000), (&uneven, 20_000)] {
            for at in (1..units).step_by(777) {
                let target = at * 3600 + 5;
                let (plain, few) = land(film, base, size, target, (0, film.len() as u64));
                let (step, probes) = checked(film, target);
                assert_eq!(step, Step::Land(plain), "unit {at} of {units}");
                assert!(probes <= few + 1 + SPARE, "{probes} probes, not {few}");
            }
        }
    }
}
