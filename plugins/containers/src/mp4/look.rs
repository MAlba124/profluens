//! The look back for the captions up where a fragmented movie restarts. No table names its
//! samples, so the heads of the fragments stored before the restart are read from the nearest
//! back, up to one that holds a sample of the track at or before the point. An empty sample or
//! one that ended says nothing is up. A read caption goes out before the walk goes on.

use profluens_core::memory::Memory;

use crate::mp4::boxes::{FourCc, boxtype};
use crate::mp4::frag::{self, FragmentRef, box_head};
use crate::mp4::list;
use crate::mp4::reader::{CAPTION_REACH_NS, ResolvedSample, Sample, SamplePayload, Tables};

/// The heads a look reads at most, some 200 ms of a disk that seeks in 12 ms. The caption reach
/// ends it first where fragments last over 1.3 s.
pub(crate) const HEADS: u32 = 16;
/// The first read of a head, most are whole in it.
pub(crate) const HEAD: u32 = 32 << 10;
/// The smallest first read, where the pool serves none larger.
const HEAD_LEAST: u64 = 1 << 10;
/// The largest head read again whole.
const HEAD_MAX: u64 = 1 << 20;
/// The captions a look puts out at most, the first shown. More than the one up are only found
/// where a track is stored ahead of its pictures.
const CAPTIONS: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Step {
    /// The fragment listed last before `until` is next.
    Back,
    /// A read of `len` bytes at `at`, a box between the fragment listed at `from` and `until`.
    Head { at: u64, len: u64, from: u64 },
    /// The `n`th caption found is read next.
    Caption(usize),
}

/// A sample found and the ticks it lasts, 0 where unknown.
type Found = (Sample, i64);

pub(crate) struct Look {
    pub(crate) track: usize,
    point: u64,
    /// What lies from here on is looked through, or read by the walk.
    until: u64,
    /// A sample at or before the point was found, no fragment before it is looked through.
    decided: bool,
    left: u32,
    step: Step,
    /// The decode times the next `moof` of the stretch goes on from, none where one is not known.
    dts: Vec<u64>,
    /// The last sample found at or before the point, none where it says nothing is up.
    before: Option<Found>,
    /// The first shown of those behind the point, in that order. Behind the look all it puts out.
    found: Vec<Found>,
}

impl Look {
    /// For the captions of track `track` up at `point`, ahead of a walk from byte `until`.
    // An empty Vec allocates nothing.
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn new(track: usize, point: u64, until: u64) -> Look {
        let (left, step) = (HEADS, Step::Back);
        let (dts, found) = (Vec::new(), Vec::new());
        Look { track, point, until, decided: false, left, step, dts, before: None, found }
    }

    /// The next read, its offset and length, the same until it is served or refused. None once
    /// the look is over. `walked` are the fragments read on past those the tables list.
    pub(crate) fn want(&mut self, tables: &Tables, walked: &[FragmentRef]) -> Option<(u64, u32)> {
        loop {
            match self.step {
                Step::Back => self.back(tables, walked),
                Step::Head { .. } if self.left == 0 => self.settle(),
                Step::Head { at, len, .. } => {
                    return Some((at, len.min(self.until - at) as u32));
                }
                Step::Caption(n) => {
                    return self.found.get(n).map(|(sample, _)| (sample.offset(), sample.size()));
                }
            }
        }
    }

    /// The track went off or restarts, what is read for it goes nowhere.
    pub(crate) fn end(&mut self) {
        self.found.clear();
        self.step = Step::Caption(0);
    }

    /// No buffer holds what was wanted. A caption is left out, a head ends the look back.
    pub(crate) fn refused(&mut self) {
        match self.step {
            Step::Caption(n) => self.step = Step::Caption(n + 1),
            // most heads are far smaller than the first read of one
            Step::Head { at, len, from } if len <= u64::from(HEAD) && len > HEAD_LEAST => {
                self.step = Step::Head { at, len: len / 2, from };
            }
            _ => self.settle(),
        }
    }

    /// Takes the bytes of what was wanted, the sample they are where they are a caption's.
    /// `found` holds the decode times of the fragments walked.
    pub(crate) fn served(
        &mut self,
        tables: &Tables,
        found: Option<&list::Found>,
        mem: Memory,
    ) -> Option<ResolvedSample> {
        let Step::Caption(n) = self.step else {
            self.left = self.left.saturating_sub(1);
            self.head(tables, found, mem.data());
            return None;
        };
        self.step = Step::Caption(n + 1);
        let &(s, ticks) = self.found.get(n)?;
        Some(ResolvedSample {
            track_index: s.track(),
            pts: s.pts(),
            dts: s.dts(),
            sync: s.sync(),
            hidden: s.hidden(),
            span: (ticks > 0).then_some(ticks),
            entry: 0,
            payload: SamplePayload::Slice(mem),
        })
    }

    /// Steps back to the fragment listed last before `until`, else to the samples the `moov`
    /// holds, those lie before every fragment.
    fn back(&mut self, tables: &Tables, walked: &[FragmentRef]) {
        let before = |list: &[FragmentRef]| {
            let n = list.partition_point(|f| f.offset < self.until).checked_sub(1)?;
            list.get(n).copied()
        };
        // the samples of the fragment before start before this one
        let after =
            |list: &[FragmentRef]| list.iter().find(|f| f.offset == self.until).map(|f| f.time_ns);
        let next_ns = after(walked).or_else(|| after(tables.fragments()));
        let near = next_ns.is_none_or(|ns| ns.saturating_add(CAPTION_REACH_NS) >= self.point);
        match before(walked).or_else(|| before(tables.fragments())) {
            _ if !near || self.decided => self.settle(),
            Some(f) => {
                self.step = Step::Head { at: f.offset, len: u64::from(HEAD), from: f.offset }
            }
            None => {
                let until = self.until;
                let held = tables.lasting(self.track).filter(|(s, _)| s.offset() < until);
                held.for_each(|found| self.sample(tables, found));
                self.settle();
            }
        }
    }

    /// Nothing more is looked through, the captions found are read in the order shown.
    fn settle(&mut self) {
        self.before.take().into_iter().for_each(|up| self.found.insert(0, up));
        self.found.truncate(CAPTIONS);
        self.step = Step::Caption(0);
    }

    /// Goes through the boxes of `data`, read at the start of one, to the end of the stretch or
    /// of what was read.
    fn head(&mut self, tables: &Tables, found: Option<&list::Found>, data: &[u8]) {
        let Step::Head { at, from, .. } = self.step else { return };
        let (mut here, mut moof) = (at, None);
        while here + 8 <= self.until {
            let rest = data.get((here - at) as usize..).unwrap_or_default();
            let left = self.until - here;
            let Some((kind, header, size)) = box_head(rest, left) else {
                // cut by the end of the read, else no box or a head parted from its data
                return match here > at && moof.is_none() {
                    true => self.step = Step::Head { at: here, len: u64::from(HEAD), from },
                    false => self.settle(),
                };
            };
            if kind == boxtype::MOOF {
                // whole, with the header of the `mdat` behind it that bounds its samples
                let want = (size + 16).min(left);
                if (rest.len() as u64) < want {
                    if want > HEAD_MAX {
                        return self.settle();
                    }
                    self.step = Step::Head { at: here, len: want, from };
                    return;
                }
                moof = Some((here, &rest[header as usize..size as usize]));
            } else if let Some((start, body)) = moof.take_if(|_| kind == boxtype::MDAT) {
                let place = frag::Place { moof: start, mdat: (here + header, here + size) };
                if let Some(dts) =
                    found.and_then(|found| found.clocks_at(start, tables.tracks().len()))
                {
                    self.dts.clear();
                    self.dts.extend_from_slice(dts);
                }
                let known = !self.dts.is_empty();
                let Some(rows) = tables.expanded(body, place, Some(&mut self.dts)) else {
                    return self.settle();
                };
                if !known && !rows.iter().any(|(s, _)| s.track() == self.track) {
                    self.dts.clear();
                }
                rows.into_iter().for_each(|(s, ticks)| self.sample(tables, (s, i64::from(ticks))));
            }
            here += size;
        }
        self.dts.clear();
        (self.until, self.step) = (from, Step::Back);
    }

    /// Takes a sample of the track. One at or before the point takes the place of the one before,
    /// one behind it that of the last shown where there are too many.
    // Cold path, a few times per seek.
    #[allow(clippy::disallowed_methods)]
    fn sample(&mut self, tables: &Tables, (s, ticks): Found) {
        let Some(track) = tables.tracks().get(self.track).filter(|_| s.track() == self.track)
        else {
            return;
        };
        let start = track.stamp_ns(s.pts());
        let ended = ticks > 0 && track.stamp_ns(s.pts().saturating_add(ticks)) <= self.point;
        let up = !ended && self.point.saturating_sub(start) <= CAPTION_REACH_NS;
        let shown = (up && !is_gap(&track.entry.kind, s.size())).then_some((s, ticks));
        if start <= self.point {
            (self.decided, self.before) = (true, shown);
        } else if let Some(found) = shown {
            let at = self.found.partition_point(|(f, _)| f.pts() <= s.pts());
            if at < CAPTIONS {
                self.found.truncate(CAPTIONS - 1);
                self.found.insert(at, found);
            }
        }
    }
}

/// Whether a text sample of `size` bytes holds no text, a `tx3g` length alone or a `vtte` box.
fn is_gap(kind: &FourCc, size: u32) -> bool {
    let empty = match kind {
        b"tx3g" => 2,
        b"wvtt" => 8,
        _ => 0,
    };
    size <= empty
}

#[cfg(test)]
mod tests {
    use super::is_gap;

    #[test]
    fn a_text_length_of_none_and_an_empty_cue_box_are_gaps() {
        let sizes = |kind: &[u8; 4]| [0, 2, 3, 8, 9].map(|size| is_gap(kind, size));
        assert_eq!(sizes(b"tx3g"), [true, true, false, false, false]);
        assert_eq!(sizes(b"wvtt"), [true, true, true, true, false]);
        assert_eq!(sizes(b"stpp"), [true, false, false, false, false]);
    }
}
