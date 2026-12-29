//! The look back for the captions up where a fragmented movie restarts. No table names its
//! samples, so the heads of the fragments stored before the restart are read from the nearest
//! back, up to one that holds a sample of the track at or before the point. An empty sample or
//! one that ended says nothing is up. A read caption goes out before the walk goes on.

use profluens_core::memory::Memory;

use crate::mp4::boxes::{FourCc, boxtype};
use crate::mp4::frag::{self, FragmentRef, box_head};
use crate::mp4::list;
use crate::mp4::reader::{
    CAPTION_REACH_NS, MAX_MDATS, ResolvedSample, Sample, SamplePayload, Tables,
};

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

/// A sample found, the ticks it is stated to last, none at 0, and the place of its sample entry.
type Found = (Sample, i64, u16);

pub(crate) struct Look {
    pub(crate) track: usize,
    point: u64,
    /// What lies from here on is looked through.
    until: u64,
    /// The walk puts out what lies from here on.
    from: u64,
    /// A sample at or before the point was found, no fragment before it is looked through.
    decided: bool,
    left: u32,
    step: Step,
    /// A fragment listed is one whose data lies ahead of it, back to the one listed before.
    ahead: bool,
    /// An `mdat` no `moof` of the stretch came before, its first byte and its data.
    kept: Option<(u64, (u64, u64))>,
    /// The decode times the next `moof` of the stretch goes on from, none where one is not known.
    dts: Vec<u64>,
    /// A `moof` whose `mdat` fell past the end of the read that held it.
    moof_at: Option<u64>,
    moof_body: Vec<u8>,
    /// How many `mdat` boxes the `moof` in hand was read with.
    mdats: u32,
    /// The last sample found at or before the point, none where it says nothing is up.
    before: Option<Found>,
    /// The first shown of those behind the point, in that order. Behind the look all it puts out.
    found: Vec<Found>,
}

impl Look {
    /// For the captions of track `track` up at `point`, ahead of a walk from byte `from`. With
    /// `ahead` it passes over data of the fragments before `until`.
    // An empty Vec allocates nothing.
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn new(track: usize, point: u64, (from, until): (u64, u64), ahead: bool) -> Look {
        let (left, step) = (HEADS, Step::Back);
        let (dts, moof_body, found) = (Vec::new(), Vec::new(), Vec::new());
        Look {
            track,
            point,
            until,
            from,
            decided: false,
            left,
            step,
            ahead,
            kept: None,
            dts,
            moof_at: None,
            moof_body,
            mdats: 0,
            before: None,
            found,
        }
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
                    return self.found.get(n).map(|(sample, ..)| (sample.offset(), sample.size()));
                }
            }
        }
    }

    /// The track went off or restarts, what is read for it goes nowhere.
    pub(crate) fn end(&mut self) {
        (self.moof_at, self.kept) = (None, None);
        self.moof_body.clear();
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
        // one the file ends in is left out
        let &(s, ticks, entry) =
            self.found.get(n).filter(|(sample, ..)| mem.len() == sample.size() as usize)?;
        Some(ResolvedSample {
            track_index: s.track(),
            pts: s.pts(),
            dts: s.dts(),
            sync: s.sync(),
            hidden: s.hidden(),
            span: Some(ticks),
            entry,
            payload: SamplePayload::Slice(mem),
        })
    }

    /// Steps back to the fragment listed last before `until`, else to the samples the `moov`
    /// holds, those lie before every fragment.
    fn back(&mut self, tables: &Tables, walked: &[FragmentRef]) {
        // where the stretch of the last fragment before starts and where that is listed
        let before = |list: &[FragmentRef], ahead: bool| {
            let last = list.partition_point(|f| f.offset < self.until).checked_sub(1)?;
            let from = match ahead {
                true => last.checked_sub(1).map_or(tables.first_byte(), |prior| list[prior].offset),
                false => list[last].offset,
            };
            Some((from, list[last].offset))
        };
        // the samples of the fragment before start before this one
        let after =
            |list: &[FragmentRef]| list.iter().find(|f| f.offset == self.until).map(|f| f.time_ns);
        let next_ns = after(walked).or_else(|| after(tables.fragments()));
        let near = next_ns.is_none_or(|ns| ns.saturating_add(CAPTION_REACH_NS) >= self.point);
        match before(walked, false).or_else(|| before(tables.fragments(), self.ahead)) {
            _ if !near || self.decided => self.settle(),
            Some((at, from)) => self.step = Step::Head { at, len: u64::from(HEAD), from },
            None => {
                let until = self.until;
                let held = tables.lasting(self.track).filter(|(s, ..)| s.offset() < until);
                held.for_each(|found| self.sample(tables, found));
                self.settle();
            }
        }
    }

    /// Nothing more is looked through, the captions found are read in the order shown.
    fn settle(&mut self) {
        (self.moof_at, self.kept) = (None, None);
        self.moof_body.clear();
        self.before.take().into_iter().for_each(|up| self.found.insert(0, up));
        self.found.truncate(CAPTIONS);
        self.step = Step::Caption(0);
    }

    /// Goes through the boxes of `data`, read at the start of one, to the end of the stretch or
    /// of what was read.
    fn head(&mut self, tables: &Tables, found: Option<&list::Found>, data: &[u8]) {
        let Step::Head { at, len, from } = self.step else { return };
        let (mut here, mut moof) = (at, None);
        while here + 8 <= self.until {
            let rest = data.get((here - at) as usize..).unwrap_or_default();
            let left = self.until - here;
            let Some((kind, header, size)) = box_head(rest, left) else {
                // cut by the end of the read, else no box or a head parted from its data
                if here > at {
                    if let Some((start, body)) = moof {
                        self.moof_at = Some(start);
                        self.moof_body.clear();
                        self.moof_body.extend_from_slice(body);
                    }
                    self.step = Step::Head { at: here, len: u64::from(HEAD), from };
                } else {
                    self.settle();
                }
                return;
            };
            if kind == boxtype::MOOF {
                self.moof_at = None;
                self.moof_body.clear();
                self.mdats = 0;
                // whole, with the header of the `mdat` behind it that bounds its samples
                let want = (size + 16).min(left);
                if (rest.len() as u64) < want {
                    // asked whole already, the file ends in it
                    if want > HEAD_MAX || (here == at && want <= len) {
                        return self.settle();
                    }
                    self.step = Step::Head { at: here, len: want, from };
                    return;
                }
                let body = &rest[header as usize..size as usize];
                moof = Some((here, body));
                if let Some((at, mdat)) = self.kept.take() {
                    let place = frag::Place { moof: here, mdat, on: false, from: u64::MAX };
                    let came = self.dts.clone();
                    let Some((rows, _)) = self.read(tables, found, (at, body, place)) else {
                        return self.settle();
                    };
                    match rows.is_empty() {
                        true => self.dts = came,
                        false => moof = None,
                    }
                    self.take(tables, rows);
                }
            } else if kind == boxtype::MDAT {
                let own = moof.take();
                let body = std::mem::take(&mut self.moof_body);
                let matched = own.or(self.moof_at.take().map(|start| (start, body.as_slice())));
                let mdat = (here + header, here + size);
                // with those before it, the `moof` may lie behind more than one
                let first = self.kept.map_or((here, mdat.0), |(at, kept)| (at, kept.0));
                self.kept = Some((first.0, (first.1, mdat.1)));
                if let Some((start, held)) = matched {
                    let place =
                        frag::Place { moof: start, mdat, on: self.mdats > 0, from: u64::MAX };
                    let came = self.dts.clone();
                    let Some((rows, read)) = self.read(tables, found, (start, held, place)) else {
                        return self.settle();
                    };
                    self.mdats += 1;
                    if !rows.is_empty() || !read.ahead || read.later {
                        self.kept = None;
                    }
                    if read.later && self.mdats < MAX_MDATS {
                        // the next `mdat` is read from the times this one came with
                        self.dts = came;
                        match own {
                            Some(_) => moof = own,
                            None => (self.moof_at, self.moof_body) = (Some(start), body),
                        }
                    }
                    self.take(tables, rows);
                }
            }
            here += size;
        }
        (self.moof_at, self.kept) = (None, None);
        self.moof_body.clear();
        self.dts.clear();
        (self.until, self.step) = (from, Step::Back);
    }

    /// The samples of the `moof` `body` that lie in the `mdat` of `place`, read on from the decode
    /// times known. `at` is the first byte of the fragment.
    // Cold path, a few times per seek.
    #[allow(clippy::disallowed_methods)]
    fn read(
        &mut self,
        tables: &Tables,
        found: Option<&list::Found>,
        (at, body, place): (u64, &[u8], frag::Place),
    ) -> Option<(Vec<(Sample, frag::Rest)>, frag::Expansion)> {
        let tracks = tables.tracks().len();
        // a list may name it by its `moof`
        let clocks = |at| found.and_then(|found| found.clocks_at(at, tracks));
        if let Some(dts) = clocks(place.moof).or_else(|| clocks(at)) {
            self.dts.clear();
            self.dts.extend_from_slice(dts);
        }
        let known = !self.dts.is_empty();
        let (rows, read) = tables.expanded(body, place, Some(&mut self.dts))?;
        if !known && !rows.iter().any(|(sample, _)| sample.track() == self.track) {
            self.dts.clear();
        }
        Some((rows, read))
    }

    fn take(&mut self, tables: &Tables, rows: Vec<(Sample, frag::Rest)>) {
        rows.into_iter().for_each(|(sample, rest)| {
            self.sample(tables, (sample, i64::from(rest.ticks), rest.entry));
        });
    }

    /// Takes a sample of the track. One at or before the point takes the place of the one before,
    /// one behind it that of the last shown where there are too many.
    // Cold path, a few times per seek.
    #[allow(clippy::disallowed_methods)]
    fn sample(&mut self, tables: &Tables, (s, ticks, entry): Found) {
        let Some(track) = tables.tracks().get(self.track).filter(|_| s.track() == self.track)
        else {
            return;
        };
        let start = track.stamp_ns(s.pts());
        let ended = ticks > 0 && track.stamp_ns(s.pts().saturating_add(ticks)) <= self.point;
        let near = self.point.saturating_sub(start) <= CAPTION_REACH_NS;
        let up = !ended && near && s.offset() < self.from;
        let shown =
            (up && !is_gap(&track.entry_at(entry).kind, s.size())).then_some((s, ticks, entry));
        if start <= self.point {
            (self.decided, self.before) = (true, shown);
        } else if let Some(found) = shown {
            let at = self.found.partition_point(|(f, ..)| f.pts() <= s.pts());
            if at < CAPTIONS {
                self.found.truncate(CAPTIONS - 1);
                self.found.insert(at, found);
            }
        }
    }
}

/// Whether a text sample of `size` bytes holds no text, a length alone or a `vtte` box.
fn is_gap(kind: &FourCc, size: u32) -> bool {
    let empty = match kind {
        b"tx3g" | b"text" => 2,
        b"wvtt" => 8,
        _ => 0,
    };
    size <= empty
}

#[cfg(test)]
mod tests {
    use super::*;

    fn box_bytes(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + body.len());
        out.extend_from_slice(&((8 + body.len()) as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    fn full_box_body(version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
        let mut out = vec![version];
        out.extend_from_slice(&flags.to_be_bytes()[1..]);
        out.extend_from_slice(body);
        out
    }

    fn join_bytes(parts: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for part in parts {
            out.extend_from_slice(part);
        }
        out
    }

    fn identity_matrix(out: &mut Vec<u8>) {
        for value in [0x0001_0000_u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
            out.extend_from_slice(&value.to_be_bytes());
        }
    }

    fn text_tables() -> Tables {
        let mut mvhd_body = full_box_body(0, 0, &[]);
        for value in [0_u32, 0, 1_000_000_000, 0, 0x0001_0000] {
            mvhd_body.extend_from_slice(&value.to_be_bytes());
        }
        mvhd_body.extend_from_slice(&0x0100_u16.to_be_bytes());
        mvhd_body.extend_from_slice(&0_u16.to_be_bytes());
        mvhd_body.extend_from_slice(&[0_u8; 8]);
        identity_matrix(&mut mvhd_body);
        mvhd_body.extend_from_slice(&[0_u8; 24]);
        mvhd_body.extend_from_slice(&2_u32.to_be_bytes());
        let mvhd = box_bytes(b"mvhd", &mvhd_body);

        let mut tkhd_body = full_box_body(0, 3, &[]);
        for value in [0_u32, 0, 1, 0, 0] {
            tkhd_body.extend_from_slice(&value.to_be_bytes());
        }
        tkhd_body.extend_from_slice(&[0_u8; 8]);
        for value in [0_u16, 0, 0, 0] {
            tkhd_body.extend_from_slice(&value.to_be_bytes());
        }
        identity_matrix(&mut tkhd_body);
        tkhd_body.extend_from_slice(&[0_u8; 8]);
        let tkhd = box_bytes(b"tkhd", &tkhd_body);

        let mut mdhd_body = full_box_body(0, 0, &[]);
        for value in [0_u32, 0, 1_000_000_000, 0] {
            mdhd_body.extend_from_slice(&value.to_be_bytes());
        }
        mdhd_body.extend_from_slice(&0x55C4_u16.to_be_bytes());
        mdhd_body.extend_from_slice(&0_u16.to_be_bytes());
        let mdhd = box_bytes(b"mdhd", &mdhd_body);

        let mut hdlr_body = full_box_body(0, 0, &[]);
        hdlr_body.extend_from_slice(&0_u32.to_be_bytes());
        hdlr_body.extend_from_slice(b"text");
        hdlr_body.extend_from_slice(&[0_u8; 12]);
        hdlr_body.push(0);
        let hdlr = box_bytes(b"hdlr", &hdlr_body);

        let mut tx3g_body = vec![0_u8; 6];
        tx3g_body.extend_from_slice(&1_u16.to_be_bytes());
        tx3g_body.resize(8 + 64, 0);
        let tx3g = box_bytes(b"tx3g", &tx3g_body);

        let mut stsd_body = full_box_body(0, 0, &1_u32.to_be_bytes());
        stsd_body.extend_from_slice(&tx3g);
        let stsd = box_bytes(b"stsd", &stsd_body);
        let stts = box_bytes(b"stts", &full_box_body(0, 0, &0_u32.to_be_bytes()));
        let stsc = box_bytes(b"stsc", &full_box_body(0, 0, &0_u32.to_be_bytes()));
        let stsz = box_bytes(b"stsz", &full_box_body(0, 0, &[0_u8; 8]));
        let stco = box_bytes(b"stco", &full_box_body(0, 0, &0_u32.to_be_bytes()));
        let stbl = box_bytes(b"stbl", &join_bytes(&[&stsd, &stts, &stsc, &stsz, &stco]));

        let nmhd = box_bytes(b"nmhd", &full_box_body(0, 0, &[]));
        let url = box_bytes(b"url ", &full_box_body(0, 1, &[]));
        let mut dref_body = full_box_body(0, 0, &1_u32.to_be_bytes());
        dref_body.extend_from_slice(&url);
        let dinf = box_bytes(b"dinf", &box_bytes(b"dref", &dref_body));
        let minf = box_bytes(b"minf", &join_bytes(&[&nmhd, &dinf, &stbl]));
        let mdia = box_bytes(b"mdia", &join_bytes(&[&mdhd, &hdlr, &minf]));
        let trak = box_bytes(b"trak", &join_bytes(&[&tkhd, &mdia]));

        let mut trex_body = full_box_body(0, 0, &[]);
        for value in [1_u32, 1, 0, 0, 0] {
            trex_body.extend_from_slice(&value.to_be_bytes());
        }
        let mvex = box_bytes(b"mvex", &box_bytes(b"trex", &trex_body));
        let moov = box_bytes(b"moov", &join_bytes(&[&mvhd, &trak, &mvex]));

        let mut ftyp_body = b"isom".to_vec();
        ftyp_body.extend_from_slice(&0_u32.to_be_bytes());
        ftyp_body.extend_from_slice(b"isom");
        let head = join_bytes(&[&box_bytes(b"ftyp", &ftyp_body), &moov]);
        Tables::resolve(&head, &[], crate::mp4::reader::Limits::default()).expect("tables")
    }

    #[test]
    fn a_text_length_of_none_and_an_empty_cue_box_are_gaps() {
        let sizes = |kind: &[u8; 4]| [0, 2, 3, 8, 9].map(|size| is_gap(kind, size));
        assert_eq!(sizes(b"tx3g"), [true, true, false, false, false]);
        assert_eq!(sizes(b"text"), sizes(b"tx3g"));
        assert_eq!(sizes(b"wvtt"), [true, true, true, true, false]);
        assert_eq!(sizes(b"stpp"), [true, false, false, false, false]);
    }

    /// Straight play puts the 0 ticks a `trun` states out as they are too.
    #[test]
    fn a_caption_stated_to_last_nothing_is_served_so() {
        let tables = text_tables();
        let mut look = Look::new(0, 1_000, (4096, 4096), false);
        let caption = Sample::new(0, 64, 5, 0, 0, true).expect("a sample");
        look.sample(&tables, (caption, 0, 0));
        look.settle();
        assert_eq!(look.want(&tables, &[]), Some((64, 5)));
        let pool = profluens_core::memory::Pool::new(64);
        let mut mem = pool.acquire_exact(5).expect("exact");
        mem.set_len(5);
        let served = look.served(&tables, None, mem).expect("the caption");
        assert_eq!((served.pts, served.span), (0, Some(0)));
    }

    /// A box between `moof` and `mdat` that ends on a read boundary still fetches the `mdat`
    /// header and recovers the caption sample.
    #[test]
    fn head_follows_moof_across_an_intervening_box_to_mdat() {
        let tables = text_tables();
        let point = 1_000_000_000_u64;

        let tfhd = box_bytes(b"tfhd", &full_box_body(0, 0x0002_0000, &1_u32.to_be_bytes()));
        let tfdt = box_bytes(b"tfdt", &full_box_body(1, 0, &point.to_be_bytes()));
        let mut trun_body = full_box_body(0, 0x0000_0301, &[]);
        trun_body.extend_from_slice(&1_u32.to_be_bytes());
        trun_body.extend_from_slice(&1048_i32.to_be_bytes());
        trun_body.extend_from_slice(&1_u32.to_be_bytes());
        trun_body.extend_from_slice(&16_u32.to_be_bytes());
        let trun = box_bytes(b"trun", &trun_body);
        let traf = box_bytes(b"traf", &join_bytes(&[&tfhd, &tfdt, &trun]));
        let moof_pad = box_bytes(b"free", &vec![0_u8; 936]);
        let moof = box_bytes(b"moof", &join_bytes(&[&traf, &moof_pad]));

        // free(31736), moof(1024), free(16), mdat(24), trailing padding to 40000.
        let mut file = box_bytes(b"free", &vec![0_u8; 31_728]);
        file.extend_from_slice(&moof);
        file.extend_from_slice(&box_bytes(b"free", &[0_u8; 8]));
        file.extend_from_slice(&box_bytes(b"mdat", &[0_u8; 16]));
        file.extend_from_slice(&box_bytes(b"free", &vec![0_u8; 7_192]));

        let walked = [
            FragmentRef { time_ns: point - 1, offset: 0 },
            FragmentRef { time_ns: point, offset: 40_000 },
        ];
        let mut look = Look::new(0, point, (40_000, 40_000), false);

        assert_eq!(look.want(&tables, &walked), Some((0, HEAD)));
        look.head(&tables, None, &file[..32_768]);
        assert_eq!(look.want(&tables, &walked), Some((31_736, 1040)));
        look.head(&tables, None, &file[31_736..32_776]);

        let next = look.want(&tables, &walked);
        assert!(matches!(next, Some((32_776, len)) if len >= 8), "next read {next:?}");
        let (offset, len) = next.unwrap();
        look.head(&tables, None, &file[offset as usize..(offset as usize + len as usize)]);

        assert_eq!(look.want(&tables, &walked), Some((32_784, 16)));
    }
}
