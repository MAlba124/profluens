//! Movie fragments (ISO/IEC 14496-12 8.8), `sidx` (8.16.3) and `mfra` (8.8.9).
//! A `trun` can declare four billion samples in twenty octets, so rows are bounded by the `mdat`
//! octets and [`MAX_FRAGMENT_SAMPLES`].

use std::convert::Infallible;

use profluens_core::fetch::{Fetch, Need, Step};

use crate::mp4::boxes::{self, BoxError, Cursor, boxtype, read_full_box_head};
use crate::mp4::cmov;
use crate::mp4::reader::{MAX_TRACKS, Mp4Error, Sample, Tally, Track, ticks_to_ns};

pub const MAX_FRAGMENT_SAMPLES: usize = 1 << 20;

pub(crate) const MAX_FRAGMENT_HEAD: u64 = 16 << 20;

const EMPTY_ROWS: u32 = 4096;

/// `sample_is_non_sync_sample` and a `sample_depends_on` of 1, no I picture (8.8.3.1, 8.6.4.3).
/// Some muxers write the second alone, FFmpeg takes either.
const NON_SYNC: u32 = 0x0101_0000;

fn is_sync(flags: u32) -> bool {
    flags & NON_SYNC == 0
}

/// Outside semver, for the tests.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Trex {
    pub track_id: u32,
    /// The `stsd` entry of its samples, counted from 1.
    pub entry: u32,
    pub duration: u32,
    pub size: u32,
    pub flags: u32,
}

/// Outside semver, for the tests.
#[doc(hidden)]
pub fn parse_trex(body: &[u8]) -> Result<Trex, BoxError> {
    let mut r = Cursor::new(body);
    read_full_box_head(&mut r)?;
    let track_id = r.u32("trex track_ID")?;
    let entry = r.u32("trex default_sample_description_index")?;
    let duration = r.u32("trex default_sample_duration")?;
    let size = r.u32("trex default_sample_size")?;
    let flags = r.u32("trex default_sample_flags")?;
    Ok(Trex { track_id, entry, duration, size, flags })
}

/// Outside semver, for the tests.
#[doc(hidden)]
pub fn parse_mehd(body: &[u8]) -> Result<u64, BoxError> {
    let mut r = Cursor::new(body);
    match read_full_box_head(&mut r)?.version {
        0 => Ok(u64::from(r.u32("mehd fragment_duration")?)),
        1 => r.u64("mehd fragment_duration"),
        _ => Err(BoxError::Malformed("unsupported mehd version")),
    }
}

/// Outside semver, for the tests.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tfhd {
    pub track_id: u32,
    pub base_data_offset: Option<u64>,
    pub entry: Option<u32>,
    pub duration: Option<u32>,
    pub size: Option<u32>,
    pub flags: Option<u32>,
    pub empty: bool,
    pub base_is_moof: bool,
}

/// Outside semver, for the tests.
#[doc(hidden)]
pub fn parse_tfhd(body: &[u8]) -> Result<Tfhd, BoxError> {
    let mut r = Cursor::new(body);
    let flags = read_full_box_head(&mut r)?.flags;
    let track_id = r.u32("tfhd track_ID")?;
    let mut out = Tfhd {
        track_id,
        empty: flags & 0x01_0000 != 0,
        base_is_moof: flags & 0x02_0000 != 0,
        ..Tfhd::default()
    };
    if flags & 0x01 != 0 {
        out.base_data_offset = Some(r.u64("tfhd base_data_offset")?);
    }
    if flags & 0x02 != 0 {
        out.entry = Some(r.u32("tfhd sample_description_index")?);
    }
    if flags & 0x08 != 0 {
        out.duration = Some(r.u32("tfhd default_sample_duration")?);
    }
    if flags & 0x10 != 0 {
        out.size = Some(r.u32("tfhd default_sample_size")?);
    }
    if flags & 0x20 != 0 {
        out.flags = Some(r.u32("tfhd default_sample_flags")?);
    }
    Ok(out)
}

/// Outside semver, for the tests.
#[doc(hidden)]
pub fn parse_tfdt(body: &[u8]) -> Result<u64, BoxError> {
    let mut r = Cursor::new(body);
    match read_full_box_head(&mut r)?.version {
        0 => Ok(u64::from(r.u32("tfdt baseMediaDecodeTime")?)),
        1 => r.u64("tfdt baseMediaDecodeTime"),
        _ => Err(BoxError::Malformed("unsupported tfdt version")),
    }
}

/// Outside semver, for the tests.
#[doc(hidden)]
pub struct Trun<'a> {
    rows: Cursor<'a>,
    flags: u32,
    pub count: u32,
    pub data_offset: Option<i32>,
    pub first_flags: Option<u32>,
}

/// Outside semver, for the tests.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TrunRow {
    pub duration: Option<u32>,
    pub size: Option<u32>,
    pub flags: Option<u32>,
    pub offset: i64,
}

/// Outside semver, for the tests.
#[doc(hidden)]
pub fn parse_trun(body: &[u8]) -> Result<Trun<'_>, BoxError> {
    let mut r = Cursor::new(body);
    let head = read_full_box_head(&mut r)?;
    let count = r.u32("trun sample_count")?;
    let data_offset = match head.flags & 0x01 != 0 {
        true => Some(r.i32("trun data_offset")?),
        false => None,
    };
    let first_flags = match head.flags & 0x04 != 0 {
        true => Some(r.u32("trun first_sample_flags")?),
        false => None,
    };
    Ok(Trun { rows: r, flags: head.flags, count, data_offset, first_flags })
}

impl Trun<'_> {
    // the walk of every sample, a call costs more than the read
    #[inline(always)]
    pub fn row(&mut self) -> Result<TrunRow, BoxError> {
        let mut row = TrunRow::default();
        if self.flags & 0x100 != 0 {
            row.duration = Some(self.rows.u32("trun sample_duration")?);
        }
        if self.flags & 0x200 != 0 {
            row.size = Some(self.rows.u32("trun sample_size")?);
        }
        if self.flags & 0x400 != 0 {
            row.flags = Some(self.rows.u32("trun sample_flags")?);
        }
        if self.flags & 0x800 != 0 {
            // Unsigned in version 0 by the spec, read signed in both as FFmpeg does, muxers
            // write negative ones in version 0 too.
            row.offset = i64::from(self.rows.i32("trun sample_composition_time_offset")?);
        }
        Ok(row)
    }

    /// The octets and the ticks of the rows not read, `size` and `ticks` each where they do not
    /// say. None past 64 bits, where the box cuts a row or without a size.
    fn extent(mut self, size: Option<u32>, ticks: u32) -> Option<(u64, u64)> {
        if self.flags & 0x300 == 0 {
            // every row the same, none read
            let all = |one: u32| u64::from(one).checked_mul(u64::from(self.count));
            return Some((all(size?)?, all(ticks)?));
        }
        // each row holds a field, so the box bounds them
        let mut sums = (0u64, 0u64);
        for _ in 0..self.count {
            let row = self.row().ok()?;
            sums.0 = sums.0.checked_add(u64::from(row.size.or(size)?))?;
            sums.1 = sums.1.checked_add(u64::from(row.duration.unwrap_or(ticks)))?;
        }
        Some(sums)
    }
}

/// Outside semver, for the tests.
#[doc(hidden)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sidx {
    /// The track_ID of the stream the index times.
    pub reference_id: u32,
    pub timescale: u32,
    pub earliest: u64,
    pub first_offset: u64,
    pub refs: Vec<SidxRef>,
}

/// Outside semver, for the tests.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SidxRef {
    pub index: bool,
    pub size: u32,
    pub duration: u32,
    pub starts_with_sap: bool,
    /// The type of the first access point, 0 where none is stated, and the ticks it is shown
    /// past the first picture.
    pub sap_type: u8,
    pub sap_delta: u32,
}

/// Outside semver, for the tests.
#[doc(hidden)]
// Cold path, once per index.
#[allow(clippy::disallowed_methods)]
pub fn parse_sidx(body: &[u8]) -> Result<Sidx, BoxError> {
    let mut r = Cursor::new(body);
    let version = read_full_box_head(&mut r)?.version;
    let reference_id = r.u32("sidx reference_ID")?;
    let timescale = r.u32("sidx timescale")?;
    let (earliest, first_offset) = match version {
        0 => (
            u64::from(r.u32("sidx earliest_presentation_time")?),
            u64::from(r.u32("sidx first_offset")?),
        ),
        1 => (r.u64("sidx earliest_presentation_time")?, r.u64("sidx first_offset")?),
        _ => return Err(BoxError::Malformed("unsupported sidx version")),
    };
    r.skip(2, "sidx reserved")?;
    let count = usize::from(r.u16("sidx reference_count")?);
    let mut refs = Vec::with_capacity(r.rows(count, 12));
    for _ in 0..count {
        let reference = r.u32("sidx reference")?;
        let duration = r.u32("sidx subsegment_duration")?;
        let sap = r.u32("sidx SAP")?;
        refs.push(SidxRef {
            index: reference >> 31 != 0,
            size: reference & 0x7FFF_FFFF,
            duration,
            starts_with_sap: sap >> 31 != 0,
            sap_type: ((sap >> 28) & 7) as u8,
            sap_delta: sap & 0x0FFF_FFFF,
        });
    }
    Ok(Sidx { reference_id, timescale, earliest, first_offset, refs })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct FragmentRef {
    pub time_ns: u64,
    pub offset: u64,
}

/// The fragments a `sidx` anchored at `anchor` indexes, stamped as `track`'s samples are.
/// Outside semver, for the tests.
#[doc(hidden)]
pub fn sidx_fragments(sidx: &Sidx, anchor: u64, track: Option<&Track>, out: &mut Vec<FragmentRef>) {
    out.extend(
        sidx_places(sidx, anchor)
            .map(|(_, time, offset)| FragmentRef { time_ns: sidx_ns(sidx, track, time), offset }),
    );
}

/// The references of a `sidx` anchored at `anchor` to media, each with the tick and the byte it
/// starts at.
pub(crate) fn sidx_places(sidx: &Sidx, anchor: u64) -> impl Iterator<Item = (&SidxRef, u64, u64)> {
    let mut at = (sidx.earliest, anchor.saturating_add(sidx.first_offset));
    let places = sidx.refs.iter().map(move |entry| {
        let (time, offset) = at;
        at.0 = time.saturating_add(u64::from(entry.duration));
        at.1 = offset.saturating_add(u64::from(entry.size));
        (entry, time, offset)
    });
    places.filter(|(entry, ..)| !entry.index)
}

/// Where a chain that went on at `next` does behind a `sidx` read from `at` to `anchor`, past what
/// it indexes. One that references others (8.16.3) goes on at the first of them, and each of those
/// ends where the next one starts, so a tree reads as a chain does and never back.
fn sidx_next(next: Option<u64>, sidx: &Sidx, (at, anchor): (u64, u64)) -> u64 {
    let next = next.filter(|next| *next > at);
    let Some(first) = sidx.refs.iter().position(|entry| entry.index) else {
        return next.unwrap_or(0).max(sidx_past(sidx, anchor));
    };
    let before = sidx.refs[..first].iter().map(|entry| u64::from(entry.size)).sum::<u64>();
    let place = anchor.saturating_add(sidx.first_offset).saturating_add(before);
    next.map_or(place, |next| next.min(place))
}

/// `ticks` of a `sidx` in ns, a presentation time the edit list is already applied to (8.16.3),
/// stamped as the samples of `track` are where it is the stream the index times in its own
/// timescale.
pub(crate) fn sidx_ns(sidx: &Sidx, track: Option<&Track>, ticks: u64) -> u64 {
    let t = ticks.min(i64::MAX as u64) as i64;
    let named = |tr: &&Track| tr.track_id == sidx.reference_id && tr.timescale == sidx.timescale;
    match track.filter(named) {
        Some(tr) => tr.stamp_ns(t),
        None => ticks_to_ns(t, sidx.timescale),
    }
}

/// The byte past what a `sidx` anchored at `anchor` indexes.
pub(crate) fn sidx_past(sidx: &Sidx, anchor: u64) -> u64 {
    let span = sidx.refs.iter().fold(0u64, |n, r| n.saturating_add(u64::from(r.size)));
    anchor.saturating_add(sidx.first_offset).saturating_add(span)
}

/// The end of a `sidx`'s last reference in its ticks.
fn sidx_end(sidx: &Sidx) -> u64 {
    sidx.refs.iter().fold(sidx.earliest, |t, r| t.saturating_add(u64::from(r.duration)))
}

/// The length [`sidx_end`] states in ns, audio's without its priming.
pub(crate) fn sidx_end_ns(sidx: &Sidx) -> u64 {
    ticks_to_ns(sidx_end(sidx).min(i64::MAX as u64) as i64, sidx.timescale)
}

/// Outside semver, for the tests.
#[doc(hidden)]
// Cold path, once per index.
#[allow(clippy::disallowed_methods)]
pub fn parse_tfra(body: &[u8]) -> Result<(u32, Vec<(u64, u64)>), BoxError> {
    let mut r = Cursor::new(body);
    let version = read_full_box_head(&mut r)?.version;
    let track_id = r.u32("tfra track_ID")?;
    let lengths = r.u32("tfra lengths")?;
    // The three numbers behind each row are one to four octets each.
    let tail = (((lengths >> 4) & 3) + ((lengths >> 2) & 3) + (lengths & 3) + 3) as usize;
    let count = r.u32("tfra number_of_entry")? as usize;
    let width = if version == 1 { 16 } else { 8 } + tail;
    let mut rows = Vec::with_capacity(r.rows(count, width));
    for _ in 0..count {
        let row = match version {
            0 => (u64::from(r.u32("tfra time")?), u64::from(r.u32("tfra moof_offset")?)),
            1 => (r.u64("tfra time")?, r.u64("tfra moof_offset")?),
            _ => return Err(BoxError::Malformed("unsupported tfra version")),
        };
        r.skip(tail, "tfra numbers")?;
        rows.push(row);
    }
    Ok((track_id, rows))
}

/// The `mfra` size from the closing `mfro` (8.8.11) in the file's last octets.
pub fn mfra_size(tail: &[u8]) -> Option<u64> {
    let mfro = tail.len().checked_sub(16).and_then(|at| tail.get(at..))?;
    if mfro[..8] != [0, 0, 0, 16, b'm', b'f', b'r', b'o'] {
        return None;
    }
    Some(u64::from(u32::from_be_bytes([mfro[12], mfro[13], mfro[14], mfro[15]])))
}

pub(crate) const OUTSIDE: Mp4Error = Mp4Error::Inconsistent("a sample outside its mdat");

const NOTHING: Mp4Error = Mp4Error::Inconsistent("a run of samples of no octets");

/// Outside semver, for the tests.
#[doc(hidden)]
pub struct Movie<'a> {
    pub tracks: &'a [Track],
    pub trex: &'a [Trex],
}

/// Outside semver, for the tests.
#[doc(hidden)]
#[derive(Clone, Copy)]
pub struct Place {
    pub moof: u64,
    pub mdat: (u64, u64),
    /// Another `mdat` was read with the `moof`, the runs ahead of this one lie there.
    pub on: bool,
    /// What lies before was not read, nor are the runs there.
    pub from: u64,
}

/// What a row of a run states of its sample beside a [`Sample`].
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rest {
    /// The ticks it lasts.
    pub ticks: u32,
    /// The place of its sample entry, see [`Track::entry_at`].
    pub entry: u16,
    /// The ticks its stamps were put off by to where an edit starts.
    pub moved: i64,
}

/// Outside semver, for the tests.
#[doc(hidden)]
#[derive(Debug)]
pub struct Expansion {
    pub first: Option<u64>,
    pub independent: bool,
    /// A run starts behind the `mdat`, in one still to come.
    pub later: bool,
    /// The first byte such a run starts at.
    pub next: u64,
    /// One starts ahead of it.
    pub ahead: bool,
    /// What does not hold together in the first `traf` that does not, the others are read.
    pub broken: Option<Mp4Error>,
}

/// The samples a `moof` may still put out, and those of no octets it held. One budget for the
/// whole `moof`, a run of 16 octet truns is as cheap as one.
struct Budget {
    room: usize,
    empty: u32,
}

/// A `traf` of a track read.
struct Traf<'a> {
    body: &'a [u8],
    tfhd: Tfhd,
    trex: Trex,
    track: &'a Track,
    index: u16,
    base: u64,
}

/// The samples of the `moof` body `moof` that lie in the `mdat` of `place`. A run is one stretch of
/// octets (8.8.8), so all of it lies in the `mdat` it starts in.
/// Outside semver, for the tests.
#[doc(hidden)]
pub fn expand(
    moof: &[u8],
    movie: &Movie<'_>,
    place: Place,
    next_dts: &mut [u64],
    out: &mut Vec<(Sample, Rest)>,
) -> Expansion {
    let mut read = Expansion {
        first: None,
        independent: true,
        later: false,
        next: u64::MAX,
        ahead: false,
        broken: None,
    };
    // A sample holds an octet at least, and they are disjoint.
    let room = place.mdat.1.saturating_sub(place.mdat.0).min(MAX_FRAGMENT_SAMPLES as u64) as usize;
    let mut budget = Budget { room, empty: 0 };
    // the traf before, its default size and its base, the next may start where its data ends
    let mut before: Option<(&[u8], Option<u32>, Option<u64>)> = None;
    let mut at = 0usize;
    while at + 8 <= moof.len() {
        let h = match boxes::read_box_header(moof, at) {
            Ok(h) => h,
            Err(e) => {
                read.broken.get_or_insert(e.into());
                break;
            }
        };
        at = h.end;
        if h.kind != boxtype::TRAF {
            continue;
        }
        let body = h.body(moof);
        let tfhd = match tfhd_of(body) {
            Ok(tfhd) => tfhd,
            Err(e) => {
                read.broken.get_or_insert(e);
                before = Some((body, None, None));
                continue;
            }
        };
        let base = match (tfhd.base_data_offset, tfhd.base_is_moof, before) {
            (Some(base), _, _) => Some(base),
            (None, true, _) | (None, false, None) => Some(place.moof),
            // 8.8.7.1
            (None, false, Some((traf, size, base))) => {
                base.and_then(|base| traf_end(traf, size, base))
            }
        };
        let Some(index) = movie.tracks.iter().position(|t| t.track_id == tfhd.track_id) else {
            // a size it leaves to a trex the reader does not hold is not known
            before = Some((body, tfhd.size, base));
            continue;
        };
        let trex = movie.trex.get(index).copied().unwrap_or_default();
        before = Some((body, tfhd.size.or(Some(trex.size)), base));
        let Some(base) = base else {
            read.broken.get_or_insert(Mp4Error::Inconsistent("a traf after one of unknown length"));
            continue;
        };
        let track = &movie.tracks[index];
        let traf = Traf { body, tfhd, trex, track, index: index as u16, base };
        let mut dts = next_dts.get(index).copied().unwrap_or(0);
        let whole = traf.expand(place, &mut dts, &mut budget, (&mut read, out));
        if let Some(next) = next_dts.get_mut(index) {
            *next = dts;
        }
        if let Err(e) = whole {
            read.broken.get_or_insert(e);
        }
        if budget.empty > EMPTY_ROWS || out.len() > budget.room {
            break;
        }
    }
    read
}

fn tfhd_of(traf: &[u8]) -> Result<Tfhd, Mp4Error> {
    let tfhd = boxes::find_child(traf, boxtype::TFHD)?.ok_or(Mp4Error::Missing("tfhd"))?;
    Ok(parse_tfhd(tfhd.body(traf))?)
}

impl Traf<'_> {
    /// Puts the samples in the `mdat` of `place` into `out`, the first decoded at `dts` where the
    /// traf does not state when. Leaves `dts` behind the last.
    // a call costs a fragment of one sample more than the copy does
    #[inline(always)]
    fn expand(
        &self,
        place: Place,
        dts: &mut u64,
        budget: &mut Budget,
        (read, out): (&mut Expansion, &mut Vec<(Sample, Rest)>),
    ) -> Result<(), Mp4Error> {
        let Traf { body, tfhd, trex, track, index, base } = self;
        match boxes::find_child(body, boxtype::TFDT)? {
            Some(tfdt) => *dts = parse_tfdt(tfdt.body(body))?,
            None => read.independent = false,
        }
        if tfhd.empty {
            return Ok(());
        }
        let start =
            crate::mp4::reader::ticks_to_ns((*dts).min(i64::MAX as u64) as i64, track.timescale);
        read.first = Some(read.first.map_or(start, |first| first.min(start)));
        let entry = track.place_of(tfhd.entry.unwrap_or(trex.entry));
        let (hidden_to, shown_from) = (track.late_priming(), track.shown_from());
        let (all_size, all_ticks) =
            (tfhd.size.unwrap_or(trex.size), tfhd.duration.unwrap_or(trex.duration));
        let mut offset = *base;
        let mut child = 0usize;
        while child + 8 <= body.len() {
            let h = boxes::read_box_header(body, child)?;
            child = h.end;
            if h.kind != boxtype::TRUN {
                continue;
            }
            let mut run = parse_trun(h.body(body))?;
            if let Some(by) = run.data_offset {
                offset = base
                    .checked_add_signed(i64::from(by))
                    .ok_or(Mp4Error::Inconsistent("trun data offset"))?;
            }
            let ahead = offset < place.mdat.0;
            let later = offset >= place.mdat.1;
            if run.count > 0 && (ahead || later) {
                let count = run.count;
                let (octets, ticks) = run
                    .extent(Some(all_size), all_ticks)
                    .ok_or(Mp4Error::Inconsistent("a run past what 64 bits hold"))?;
                // samples of no octets lie nowhere
                if later && octets > 0 {
                    (read.later, read.next) = (true, read.next.min(offset));
                }
                read.ahead |= ahead && octets > 0;
                if ahead && octets > 0 && !place.on && offset >= place.from {
                    return Err(OUTSIDE);
                }
                if ahead && octets == 0 && !place.on {
                    budget.empty = budget.empty.saturating_add(count);
                    if budget.empty > EMPTY_ROWS {
                        return Err(NOTHING);
                    }
                }
                (offset, *dts) = offset
                    .checked_add(octets)
                    .zip(dts.checked_add(ticks))
                    .ok_or(Mp4Error::Inconsistent("a run past what 64 bits hold"))?;
                continue;
            }
            for n in 0..run.count {
                let row = run.row()?;
                let size = row.size.unwrap_or(all_size);
                let ticks = row.duration.unwrap_or(all_ticks);
                let flags = match (row.flags, n, run.first_flags) {
                    (Some(flags), _, _) | (None, 0, Some(flags)) => flags,
                    _ => tfhd.flags.unwrap_or(trex.flags),
                };
                let raw = i128::from(*dts) - i128::from(track.ahead());
                let stamp = |t: i128| t.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
                *dts = dts
                    .checked_add(u64::from(ticks))
                    .ok_or(Mp4Error::Inconsistent("decode time overflow"))?;
                if size == 0 {
                    budget.empty += 1;
                    if budget.empty > EMPTY_ROWS {
                        return Err(NOTHING);
                    }
                    continue;
                }
                let end = offset
                    .checked_add(u64::from(size))
                    .ok_or(Mp4Error::Inconsistent("sample offset overflow"))?;
                if offset < place.mdat.0 || end > place.mdat.1 {
                    return Err(OUTSIDE);
                }
                if out.len() >= budget.room {
                    budget.room = 0;
                    return Err(Mp4Error::TooManySamples { limit: out.len() });
                }
                let pts = stamp(raw + i128::from(row.offset));
                let mut sample =
                    Sample::new(*index, offset, size, stamp(raw), pts, is_sync(flags))?;
                let shown_to = pts.saturating_add(i64::from(ticks));
                if hidden_to.is_some_and(|to| shown_to <= to) {
                    sample.hide();
                }
                let mut moved = 0;
                if let Some(from) = shown_from.filter(|&from| pts < from) {
                    // the picture up where the edit starts is shown from there
                    if shown_to <= from {
                        sample.hide();
                    }
                    sample.present_at(from);
                    moved = from.saturating_sub(pts);
                }
                out.push((sample, Rest { ticks, entry, moved }));
                offset = end;
            }
        }
        Ok(())
    }
}

/// Tells `lacks` each track of `tracks` whose `traf` in the `moof` body states no decode time.
pub(crate) fn untimed(moof: &[u8], tracks: &[Track], mut lacks: impl FnMut(usize)) {
    let _ = boxes::for_each_child(moof, |child| {
        let traf = child.body(moof);
        if child.kind == boxtype::TRAF
            && boxes::find_child(traf, boxtype::TFDT)?.is_none()
            && let Some(tfhd) = boxes::find_child(traf, boxtype::TFHD)?
        {
            let id = parse_tfhd(tfhd.body(traf))?.track_id;
            tracks.iter().position(|track| track.track_id == id).into_iter().for_each(&mut lacks);
        }
        Ok(())
    });
}

/// Where the data of a traf ends whose samples are `size` octets where a run does not say. None
/// where neither does, or a box does not parse.
fn traf_end(traf: &[u8], size: Option<u32>, base: u64) -> Option<u64> {
    let mut offset = base;
    let mut child = 0usize;
    while child + 8 <= traf.len() {
        let h = boxes::read_box_header(traf, child).ok()?;
        child = h.end;
        if h.kind != boxtype::TRUN {
            continue;
        }
        let run = parse_trun(h.body(traf)).ok()?;
        if let Some(by) = run.data_offset {
            offset = base.checked_add_signed(i64::from(by))?;
        }
        offset = offset.checked_add(run.extent(size, 0)?.0)?;
    }
    Some(offset)
}

/// None for a head through `moov` that is not a fragmented movie, else whether its `mehd`
/// states the length.
pub fn length_stated(head: &[u8]) -> Option<bool> {
    let mut at = 0usize;
    while let Ok(h) = boxes::read_box_header(head, at) {
        if h.kind == boxtype::MOOV {
            let moov = &*cmov::movie(h.body(head)).ok()?;
            let mvex = boxes::find_child(moov, boxtype::MVEX).ok().flatten()?;
            let mvex = mvex.body(moov);
            let mehd = boxes::find_child(mvex, boxtype::MEHD).ok().flatten();
            return Some(mehd.and_then(|m| parse_mehd(m.body(mvex)).ok()).is_some_and(|d| d != 0));
        }
        at = h.end;
    }
    None
}

/// Distinct `reference_ID`s of `sidx` atoms behind the `moov` of a head, the first
/// [`MAX_TRACKS`].
// Cold path, once per open.
#[allow(clippy::disallowed_methods)]
pub fn sidx_tracks(head: &[u8]) -> Vec<u32> {
    let mut at = 0usize;
    let mut moov = false;
    let mut tracks = Vec::new();
    while let Ok(h) = boxes::read_box_header(head, at) {
        match h.kind {
            boxtype::MOOV => moov = true,
            boxtype::MOOF | boxtype::MDAT => break,
            boxtype::SIDX if moov && tracks.len() < MAX_TRACKS => {
                if let Ok(sidx) = parse_sidx(h.body(head))
                    && !tracks.contains(&sidx.reference_id)
                {
                    tracks.push(sidx.reference_id);
                }
            }
            _ => {}
        }
        at = h.end;
    }
    tracks
}

/// Fragmented track IDs declared by `moov` (`mvex -> trex`, falling back to `trak -> tkhd`),
/// the first [`MAX_TRACKS`].
// Cold path, once per open.
#[allow(clippy::disallowed_methods)]
pub fn movie_tracks(head: &[u8]) -> Vec<u32> {
    let mut at = 0usize;
    let mut tracks = Vec::new();
    while let Ok(header) = boxes::read_box_header(head, at) {
        if header.kind == boxtype::MOOV {
            let Ok(moov) = cmov::movie(header.body(head)) else { break };
            let moov = &*moov;
            if let Ok(Some(mvex)) = boxes::find_child(moov, boxtype::MVEX) {
                let mvex_body = mvex.body(moov);
                let _ = boxes::for_each_child(mvex_body, |child| {
                    if tracks.len() < MAX_TRACKS
                        && child.kind == boxtype::TREX
                        && let Ok(trex) = parse_trex(child.body(mvex_body))
                        && !tracks.contains(&trex.track_id)
                    {
                        tracks.push(trex.track_id);
                    }
                    Ok(())
                });
            }
            if tracks.is_empty() {
                let _ = boxes::for_each_child(moov, |child| {
                    if tracks.len() < MAX_TRACKS
                        && child.kind == boxtype::TRAK
                        && let Ok(Some(tkhd)) = boxes::find_child(child.body(moov), boxtype::TKHD)
                        && let Some(track_id) = parse_tkhd_id(tkhd.body(child.body(moov)))
                        && !tracks.contains(&track_id)
                    {
                        tracks.push(track_id);
                    }
                    Ok(())
                });
            }
            break;
        }
        at = header.end;
    }
    tracks
}

fn parse_tkhd_id(body: &[u8]) -> Option<u32> {
    let mut cursor = Cursor::new(body);
    let version = read_full_box_head(&mut cursor).ok()?.version;
    match version {
        0 => {
            cursor.skip(8, "tkhd times").ok()?;
            cursor.u32("tkhd track_ID").ok()
        }
        1 => {
            cursor.skip(16, "tkhd times").ok()?;
            cursor.u32("tkhd track_ID").ok()
        }
        _ => None,
    }
}

/// The byte the `sidx` atoms behind the `moov` of a head point past, where the chain goes on,
/// None without one.
pub fn sidx_chain(head: &[u8]) -> Option<u64> {
    let mut at = 0usize;
    let mut moov = false;
    let mut next = None;
    while let Ok(h) = boxes::read_box_header(head, at) {
        match h.kind {
            boxtype::MOOV => moov = true,
            boxtype::MOOF | boxtype::MDAT => break,
            boxtype::SIDX if moov => {
                if let Ok(sidx) = parse_sidx(h.body(head)) {
                    next = Some(sidx_next(next, &sidx, (at as u64, h.end as u64)));
                }
            }
            _ => {}
        }
        at = h.end;
    }
    next
}

/// The presentation and the decode time of a sample in media ticks.
pub(crate) type Stamp = (i64, i64);

/// What a `moof` states of a track in media ticks, from 0 on where no `tfdt` places it.
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct Brief {
    /// A `traf` holds samples of the track, each with a `tfdt` or not all.
    pub(crate) held: bool,
    pub(crate) timed: bool,
    /// The entry of the `stsd` the first `traf` names, counted from 1.
    pub(crate) entry: u32,
    pub(crate) first: Option<Stamp>,
    /// The first sync sample.
    pub(crate) key: Option<Stamp>,
    /// The earliest presentation and the last end.
    pub(crate) least: Option<i64>,
    pub(crate) end: Option<i64>,
}

/// What the body of one `moof` states of each track into `briefs` and its rows' durations into
/// `deltas`. Rows past [`MAX_FRAGMENT_SAMPLES`] are not read.
pub(crate) fn summarize(
    moof: &[u8],
    movie: &Movie<'_>,
    briefs: &mut [Brief],
    deltas: &mut [Tally],
) -> Result<(), BoxError> {
    let mut rows = 0usize;
    let mut at = 0usize;
    while at + 8 <= moof.len() {
        let h = boxes::read_box_header(moof, at)?;
        at = h.end;
        if h.kind != boxtype::TRAF {
            continue;
        }
        let traf = h.body(moof);
        let Some(tfhd) = boxes::find_child(traf, boxtype::TFHD)? else { continue };
        let tfhd = parse_tfhd(tfhd.body(traf))?;
        let Some(index) = movie.tracks.iter().position(|t| t.track_id == tfhd.track_id) else {
            continue;
        };
        let trex = movie.trex.get(index).copied().unwrap_or_default();
        let Some(brief) = briefs.get_mut(index) else { continue };
        let tfdt = match boxes::find_child(traf, boxtype::TFDT)? {
            Some(tfdt) => Some(i128::from(parse_tfdt(tfdt.body(traf))?)),
            None => None,
        };
        if !brief.held {
            brief.entry = tfhd.entry.unwrap_or(trex.entry);
        }
        (brief.timed, brief.held) = (tfdt.is_some() && (brief.timed || !brief.held), true);
        let mut dts = tfdt.unwrap_or(0);
        let mut child = 0usize;
        while child + 8 <= traf.len() && !tfhd.empty {
            let h = boxes::read_box_header(traf, child)?;
            child = h.end;
            if h.kind != boxtype::TRUN {
                continue;
            }
            let mut run = parse_trun(h.body(traf))?;
            for n in 0..run.count {
                rows += 1;
                if rows > MAX_FRAGMENT_SAMPLES {
                    return Ok(());
                }
                let row = run.row()?;
                let duration = row.duration.or(tfhd.duration).unwrap_or(trex.duration);
                if let Some(t) = deltas.get_mut(index) {
                    t.add(duration, 1);
                }
                let ticks = |time: i128| time.clamp(0, i128::from(i64::MAX)) as i64;
                let shown = dts + i128::from(row.offset);
                let (stamp, end) =
                    ((ticks(shown), ticks(dts)), ticks(shown + i128::from(duration)));
                let flags = match (row.flags, n, run.first_flags) {
                    (Some(flags), _, _) | (None, 0, Some(flags)) => flags,
                    _ => tfhd.flags.unwrap_or(trex.flags),
                };
                if is_sync(flags) {
                    brief.key.get_or_insert(stamp);
                }
                brief.first.get_or_insert(stamp);
                brief.least = Some(brief.least.map_or(stamp.0, |least| least.min(stamp.0)));
                brief.end = Some(brief.end.map_or(end, |last| last.max(end)));
                dts += i128::from(duration);
            }
        }
    }
    Ok(())
}

/// The most an `mfra` is read to, as `profluens_probe::sniff` reads it.
const MAX_MFRA: u64 = 16 << 20;
/// The first read at the last `moof`, most hold the whole atom.
const MOOF_FIRST: u64 = 64 << 10;
/// The most reads the `sidx` chain is followed for, one a fragment, about an hour of 4 s
/// fragments. A walk stopped there scales the length it reached by bytes.
pub const MAX_SIDX_READS: u32 = 1024;
/// A read at a fragment, its `sidx` atoms and the head of its `moof`.
const SIDX_READ: u64 = 4 << 10;
/// The largest `sidx` read whole.
const MAX_SIDX: u64 = 1 << 20;
/// The first read of the scan back from the end of the file for its last `moof`.
const SCAN_FIRST: u64 = 256 << 10;
/// The scan reads this many times what it holds each time it finds none.
const SCAN_GROW: u64 = 3;
/// The most the scan reads where no `sidx` tells how large a fragment is.
const SCAN_PLAIN: u64 = 16 << 20;
/// The scan reads to this many of the first fragment's bytes, within these bounds. Past them
/// the `sidx` chain is the fewer bytes.
const SCAN_FRAGMENTS: u64 = 4;
const SCAN_MIN: u64 = 4 << 20;
const SCAN_MAX: u64 = 64 << 20;
/// Atoms that lie between the last `moof` and the end of a file.
const BEHIND_MOOF: [&[u8; 4]; 10] =
    [b"moof", b"mdat", b"sidx", b"styp", b"free", b"skip", b"emsg", b"prft", b"mfra", b"uuid"];
/// Atoms a chain from a `moof` is followed for before it is no fragment's.
const MAX_BEHIND: usize = 4096;
/// The most `sidx` atoms taken ahead of the last `moof`, one a track.
const MAX_LEADING: usize = 32;

/// What [`TailAt`] read, each empty where the file has none.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Tail {
    pub mfra: Vec<u8>,
    /// The last `moof` atom the `mfra` names, header and all.
    pub moof: Vec<u8>,
    /// The `moof` the second row of the track [`TailAt::keyed`] is told names, and that row's
    /// byte.
    pub second: Vec<u8>,
    pub second_at: u64,
    /// The `sidx` atoms the chain behind the head reached without an `mfra`, back to back.
    pub sidx: Vec<u8>,
    /// The file offset each of `sidx` ends at, its anchor.
    pub sidx_ends: Vec<u64>,
    /// The byte the walk stopped at for [`MAX_SIDX_READS`], short of the chain's end.
    pub capped_at: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TailStep {
    Start,
    Mfro,
    Mfra,
    /// The first read at `at`, the `moof` there or behind the atoms a segment leads with.
    Moof {
        at: u64,
    },
    Whole,
    /// A read at `at` in the `sidx` chain.
    Sidx {
        at: u64,
    },
    /// A read of the scan back from the end, into the front of the window.
    Scan,
}

/// Reads the `mfra` a fragmented file of `len` bytes ends in (8.8.9), then the last `moof` its
/// rows name, where the length of a movie its `mehd` does not state ends. Without an `mfra` it
/// follows the `sidx` chain from `sidx_at` (see [`sidx_chain`]) by the sizes each names.
///
/// [`TailAt::length_only`] scans back from the end of the file for the last `moof` first, a few
/// reads however many fragments the file has, and takes the steps above where the scan finds
/// none. It gives what those steps end on, so the length is the same either way. That is the
/// last `moof` of a file that ends in an `mfra` or whose fragments no `sidx` leads, else the
/// `sidx` atoms that lead the last fragment.
#[derive(Debug)]
pub struct TailAt {
    len: u64,
    step: TailStep,
    mfro: [u8; 16],
    tail: Tail,
    got: usize,
    sidx_at: Option<u64>,
    /// The fragment the `sidx` atoms of the read in flight point past, None before the first.
    next: Option<u64>,
    reads: u32,
    win: Vec<u8>,
    /// The caller wants the movie's length and not its fragments.
    length_only: bool,
    /// See [`Self::keyed`], and the `moof` read for it once the last one is.
    keyed: Option<u32>,
    second: Second,
    /// Track IDs seen in head `sidx` atoms that the tail scan must cover before stopping early.
    sidx_tracks: Vec<u32>,
    /// Fragmented track IDs declared in `moov` that must appear in tail `sidx` or `moof`.
    movie_tracks: Vec<u32>,
    /// The file offset the scan's window starts at, it ends with the file.
    scan_at: u64,
    /// Bytes at the front of the window the read in flight fills.
    fresh: usize,
    /// What the scan spent weighing the atoms its window holds.
    work: Work,
}

/// Where the read of [`Tail::second`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Second {
    Off,
    Wanted(u64),
    Read,
}

/// Atoms stepped and rows read by the scan, `spent` of at most `limit`.
#[derive(Clone, Copy, Debug, Default)]
struct Work {
    spent: usize,
    limit: usize,
}

/// Takes `cost` from what `work` has left, false and all of it where less is left.
fn spend(work: &mut Work, cost: usize) -> bool {
    match work.spent.checked_add(cost).filter(|&total| total <= work.limit) {
        Some(total) => {
            work.spent = total;
            true
        }
        None => {
            work.spent = work.limit;
            false
        }
    }
}

impl TailAt {
    // Cold path, once per open.
    #[allow(clippy::disallowed_methods)]
    pub fn new(len: u64, sidx_at: Option<u64>) -> Self {
        TailAt {
            len,
            step: TailStep::Start,
            mfro: [0; 16],
            tail: Tail::default(),
            got: 0,
            sidx_at,
            next: None,
            reads: 0,
            win: Vec::new(),
            length_only: false,
            keyed: None,
            second: Second::Off,
            sidx_tracks: Vec::new(),
            movie_tracks: Vec::new(),
            scan_at: 0,
            fresh: 0,
            work: Work::default(),
        }
    }

    /// For a caller that wants the movie's length alone, see [`TailAt`]. The `mfra` and the
    /// `sidx` chain are read only where the scan for the last fragment finds none.
    pub fn length_only(mut self) -> Self {
        self.length_only = true;
        self
    }

    /// The track whose `tfra` rows are taken for keys. The `moof` its second row names is read
    /// too, it says whether the rows of a file cut by time or size are.
    pub fn keyed(mut self, track: Option<u32>) -> Self {
        self.keyed = track;
        self
    }

    /// Track IDs indexed by leading `sidx` atoms in the head. The backward scan expands or falls
    /// back to the full walk if any of these tracks is absent from the tail window.
    pub fn with_sidx_tracks(mut self, tracks: Vec<u32>) -> Self {
        self.sidx_tracks = tracks;
        self
    }

    /// Fragmented track IDs declared in `moov`. A track absent from both the tail `sidx` chain and
    /// the last `moof` forces the backward scan to expand or fall back to the full walk.
    pub fn with_movie_tracks(mut self, tracks: Vec<u32>) -> Self {
        self.movie_tracks = tracks;
        self
    }

    /// The most the scan reads, a few fragments of the size the first one has.
    fn scan_cap(&self) -> u64 {
        let cap = match self.sidx_at {
            Some(first) => first.saturating_mul(SCAN_FRAGMENTS).clamp(SCAN_MIN, SCAN_MAX),
            None => SCAN_PLAIN,
        };
        cap.min(self.len)
    }

    /// The next read of the scan, `grow` bytes ahead of what the window holds.
    // Cold path, a few reads per open.
    #[allow(clippy::disallowed_methods)]
    fn scan_read(&mut self, grow: u64) -> Step<Tail> {
        let held = std::mem::take(&mut self.win);
        self.win = vec![0; grow as usize + held.len()];
        self.win[grow as usize..].copy_from_slice(&held);
        (self.scan_at, self.fresh) = (self.len - self.win.len() as u64, grow as usize);
        self.step = TailStep::Scan;
        Step::Need(Need { at: self.scan_at, len: grow as usize })
    }

    /// The last fragment of what the scan holds, or its next read, or the other steps past its
    /// cap.
    // Cold path, a few reads per open.
    #[allow(clippy::disallowed_methods)]
    fn scan_step(&mut self) -> Step<Tail> {
        let held = self.win.len() as u64;
        let grow = (held * SCAN_GROW).min(self.scan_cap().saturating_sub(held));
        // a byte read pays for one unit of weighing what the window holds, a grow and all
        self.work.limit = self.win.len();
        if self.got == self.fresh
            && let Some(moof) = last_moof_in(&self.win, &mut self.work)
        {
            // the atoms that lead a moof at the window's start are not held yet
            if moof.start < SIDX_READ as usize && grow > 0 {
                return self.scan_read(grow);
            }
            // the mfra a file ends in names the moof, the chain of one without ends on a sidx
            let indexed = mfra_size(&self.win).is_some();
            let leading = if indexed {
                Vec::new()
            } else {
                sidx_chain_in_win(&self.win, self.scan_at, moof.start, &mut self.work)
            };
            // a chain the work ran out on is not whole
            let cut = self.work.spent >= self.work.limit;
            let needs_sidx_coverage = !indexed && (!leading.is_empty() || self.sidx_at.is_some());
            if cut || (needs_sidx_coverage && !self.tracks_covered(&leading)) {
                if grow > 0 {
                    return self.scan_read(grow);
                }
                self.win.clear();
                return self.mfro_read();
            }
            for atom in &leading {
                self.tail.sidx.extend_from_slice(&self.win[atom.clone()]);
                self.tail.sidx_ends.push(self.scan_at + atom.end as u64);
            }
            if leading.is_empty() {
                self.tail.moof = self.win[moof].to_vec();
            }
            self.win.clear();
            return self.done();
        }
        if self.got == self.fresh && grow > 0 {
            return self.scan_read(grow);
        }
        self.win.clear();
        match self.length_only {
            true => self.mfro_read(),
            false => self.done(),
        }
    }

    /// Whether every track the head names has a `sidx` in `leading`, each atom's reference_ID
    /// read once. Not where the work runs out.
    // Cold path, once a window.
    #[allow(clippy::disallowed_methods)]
    fn tracks_covered(&mut self, leading: &[std::ops::Range<usize>]) -> bool {
        let tracks = self.sidx_tracks.len() + self.movie_tracks.len();
        if !spend(&mut self.work, leading.len() + tracks) {
            return false;
        }
        // the chain parsed each, reference_ID follows the version and flags
        let mut ids: Vec<u32> = leading
            .iter()
            .filter_map(|atom| {
                let (_, header, _) = box_head(&self.win[atom.clone()], atom.len() as u64)?;
                let id_at = atom.start + header as usize + 4;
                let id = self.win.get(id_at..id_at + 4)?;
                Some(u32::from_be_bytes([id[0], id[1], id[2], id[3]]))
            })
            .collect();
        ids.sort_unstable();
        self.sidx_tracks
            .iter()
            .chain(&self.movie_tracks)
            .all(|track_id| ids.binary_search(track_id).is_ok())
    }

    fn mfro_read(&mut self) -> Step<Tail> {
        self.step = TailStep::Mfro;
        Step::Need(Need { at: self.len - 16, len: 16 })
    }

    /// The read of `want` bytes at `at` in the `sidx` chain, the end without one or past the
    /// cap.
    // Cold path, the window grows to the largest read once.
    #[allow(clippy::disallowed_methods)]
    fn sidx_from(&mut self, at: Option<u64>, want: u64) -> Step<Tail> {
        match at {
            Some(at) if at < self.len && self.reads >= MAX_SIDX_READS => {
                self.tail.capped_at = Some(at);
                self.done()
            }
            Some(at) if at < self.len => {
                let len = want.min(self.len - at) as usize;
                self.reads += 1;
                self.win.resize(len, 0);
                self.step = TailStep::Sidx { at };
                Step::Need(Need { at, len })
            }
            _ => self.done(),
        }
    }

    /// Keeps the `sidx` atoms the read at `at` holds, then reads where they point past.
    // Cold path, once per fragment.
    #[allow(clippy::disallowed_methods)]
    fn sidx_hop(&mut self, at: u64) -> Step<Tail> {
        let got = self.got.min(self.win.len());
        let mut p = 0usize;
        loop {
            let here = at + p as u64;
            let Some((kind, header, size)) =
                self.win[..got].get(p..).and_then(|b| box_head(b, self.len - here))
            else {
                // a header the read cut is read again from its start
                let cut = p > 0 && got - p < 16 && here + 8 <= self.len;
                return if cut { self.sidx_from(Some(here), SIDX_READ) } else { self.done() };
            };
            let end = p as u64 + size;
            match &kind {
                b"sidx" if end > got as u64 => {
                    let room = (self.win.len() - p) as u64;
                    if size > MAX_SIDX || room >= size {
                        return self.done();
                    }
                    return self.sidx_from(Some(here), size + SIDX_READ);
                }
                b"sidx" => {
                    let atom = &self.win[p..end as usize];
                    if let Ok(sidx) = parse_sidx(&atom[header as usize..]) {
                        self.next = Some(sidx_next(self.next, &sidx, (here, here + size)));
                        self.tail.sidx.extend_from_slice(atom);
                        self.tail.sidx_ends.push(here + size);
                    }
                    p = end as usize;
                }
                b"styp" | b"free" | b"skip" | b"emsg" | b"prft" if self.next.is_none() => {
                    if end >= got as u64 {
                        return self.sidx_from(Some(at + end), SIDX_READ);
                    }
                    p = end as usize;
                }
                _ => {
                    return match self.next.take() {
                        Some(next) if next > here => self.sidx_from(Some(next), SIDX_READ),
                        _ => self.done(),
                    };
                }
            }
        }
    }

    // Cold path, once per open.
    #[allow(clippy::disallowed_methods)]
    fn read(&mut self, step: TailStep, at: u64, len: u64, into_moof: bool) -> Step<Tail> {
        let buf = vec![0; len as usize];
        match into_moof {
            true => self.tail.moof = buf,
            false => self.tail.mfra = buf,
        }
        self.step = step;
        Step::Need(Need { at, len: len as usize })
    }

    fn done(&mut self) -> Step<Tail> {
        (self.step, self.next, self.reads) = (TailStep::Start, None, 0);
        self.second = Second::Off;
        Step::Done(std::mem::take(&mut self.tail))
    }

    /// The `moof` in hand is read, or there is none. The last goes ahead of the second.
    fn moof_done(&mut self) -> Step<Tail> {
        if let Second::Wanted(at) = self.second {
            self.second = Second::Read;
            self.tail.second_at = at;
            self.tail.second = std::mem::take(&mut self.tail.moof);
            return self.read(TailStep::Moof { at }, at, MOOF_FIRST.min(self.len - at), true);
        }
        if self.second == Second::Read {
            std::mem::swap(&mut self.tail.moof, &mut self.tail.second);
        }
        self.done()
    }

    /// The `moof` the first read at `at` holds, whole or read again by its size.
    // Cold path, once per open.
    #[allow(clippy::disallowed_methods)]
    fn moof_at(&mut self, at: u64) -> Step<Tail> {
        let held = std::mem::take(&mut self.tail.moof);
        let mut from = 0usize;
        while let Some((kind, header, size)) =
            held.get(from..).and_then(|rest| box_head(rest, self.len - at - from as u64))
        {
            if kind == boxtype::MOOF {
                if size - header > MAX_FRAGMENT_HEAD {
                    break;
                }
                let end = from as u64 + size;
                if end <= held.len() as u64 {
                    self.tail.moof = held[from..end as usize].to_vec();
                    return self.moof_done();
                }
                return self.read(TailStep::Whole, at + from as u64, size, true);
            }
            from = match usize::try_from(size).ok().and_then(|n| from.checked_add(n)) {
                Some(next) => next,
                None => break,
            };
        }
        self.moof_done()
    }
}

/// The type, header length and size of the atom `b` starts with, `left` the bytes to the end of
/// the file. None where the header is cut or does not hold together.
pub(crate) fn box_head(b: &[u8], left: u64) -> Option<(boxes::FourCc, u64, u64)> {
    let h = b.get(..8)?;
    let kind = [h[4], h[5], h[6], h[7]];
    let (header, size) = match u32::from_be_bytes([h[0], h[1], h[2], h[3]]) {
        0 => (8, left),
        1 => (16, u64::from_be_bytes(b.get(8..16)?.try_into().ok()?)),
        n => (8, u64::from(n)),
    };
    (size >= header && size <= left).then_some((kind, header, size))
}

/// The last `moof` in `win`, bytes that end where the file does. It is one whose atoms run on to
/// the end of the file exactly, each of a kind that lies behind a `moof`, and that holds a
/// `traf` with a `tfdt`, the time a length is told by. Sample data that spells `moof` fails one
/// of those. None too where `work` runs out.
fn last_moof_in(win: &[u8], work: &mut Work) -> Option<std::ops::Range<usize>> {
    let mut end = win.len();
    while let Some(kind_at) = win[..end].windows(4).rposition(|kind| kind == b"moof") {
        end = kind_at + 3;
        let Some(at) = kind_at.checked_sub(4) else { break };
        if let Some(size) = moof_to_end(&win[at..], work) {
            return Some(at..at + size);
        }
        if work.spent >= work.limit {
            break;
        }
    }
    None
}

/// Whether `win` bridges from `from` to `target` solely via segment-prefix metadata atoms.
fn bridges_to(win: &[u8], from: usize, target: usize, work: &mut Work) -> bool {
    let mut cursor = from;
    for _ in 0..MAX_LEADING {
        if cursor == target {
            return true;
        }
        if cursor > target || !spend(work, 1) {
            return false;
        }
        let Some((kind, _, size)) = box_head(&win[cursor..], (target - cursor) as u64) else {
            return false;
        };
        if !matches!(&kind, b"styp" | b"free" | b"skip" | b"emsg" | b"prft") {
            return false;
        }
        let Ok(step) = usize::try_from(size) else { return false };
        cursor = match cursor.checked_add(step) {
            Some(next) => next,
            None => return false,
        };
    }
    false
}

/// All `sidx` atoms in `win` forming a verified chain reaching `moof`, in file order, cut short
/// where `work` runs out.
// Cold path, once per open.
#[allow(clippy::disallowed_methods)]
fn sidx_chain_in_win(
    win: &[u8],
    scan_at: u64,
    moof: usize,
    work: &mut Work,
) -> Vec<std::ops::Range<usize>> {
    let mut groups: Vec<Vec<std::ops::Range<usize>>> = Vec::new();
    let first = sidx_ahead(win, moof, work);
    let mut target = first.first().map_or(moof, |atom| atom.start);
    if !first.is_empty() {
        groups.push(first);
    }
    let mut total = groups.first().map_or(0, Vec::len);
    while total < MAX_BEHIND && target > 0 {
        let mut cursor = target;
        let mut linked = None;
        while let Some(kind_at) = win[..cursor].windows(4).rposition(|kind| kind == b"sidx") {
            cursor = kind_at + 3;
            let Some(at) = kind_at.checked_sub(4) else { break };
            let Some((_, header, size)) = box_head(&win[at..], (target - at) as u64) else {
                continue;
            };
            let Ok(end) = usize::try_from(at as u64 + size) else { continue };
            // a row is twelve octets
            if !spend(work, 1 + (end - at) / 12) {
                break;
            }
            let Ok(sidx) = parse_sidx(&win[at + header as usize..end]) else { continue };
            let past = sidx_past(&sidx, scan_at + end as u64);
            let Some(past_in_win) =
                past.checked_sub(scan_at).and_then(|off| usize::try_from(off).ok())
            else {
                continue;
            };
            if past_in_win <= target && bridges_to(win, past_in_win, target, work) {
                linked = Some(at..end);
                break;
            }
        }
        let Some(atom) = linked else { break };
        let mut group = sidx_ahead(win, atom.start, work);
        group.push(atom);
        let next_target = group[0].start;
        total += group.len();
        groups.push(group);
        if next_target >= target {
            break;
        }
        target = next_target;
    }
    groups.reverse();
    groups.into_iter().flatten().collect()
}

/// The `sidx` atoms of `win` that lead the fragment whose `moof` starts at `moof`, back to back
/// up to it, in file order.
// Cold path, once per open.
#[allow(clippy::disallowed_methods)]
fn sidx_ahead(win: &[u8], moof: usize, work: &mut Work) -> Vec<std::ops::Range<usize>> {
    let mut atoms = Vec::new();
    let mut start = moof;
    while atoms.len() < MAX_LEADING {
        let kind_at = win[..start].windows(4).rposition(|kind| kind == b"sidx");
        let Some(at) = kind_at.and_then(|kind_at| kind_at.checked_sub(4)) else { break };
        let whole = box_head(&win[at..], (win.len() - at) as u64)
            .filter(|&(_, header, size)| {
                at as u64 + size == start as u64
                    && spend(work, 1 + (start - at) / 12)
                    && parse_sidx(&win[at + header as usize..start]).is_ok()
            })
            .is_some();
        if !whole {
            break;
        }
        atoms.push(at..start);
        start = at;
    }
    atoms.reverse();
    atoms
}

/// The size of the `moof` `b` starts with when the atoms from it end with `b`, see
/// [`last_moof_in`].
fn moof_to_end(b: &[u8], work: &mut Work) -> Option<usize> {
    let (_, header, size) = box_head(b, b.len() as u64).filter(|h| h.0 == boxtype::MOOF)?;
    if size - header > MAX_FRAGMENT_HEAD {
        return None;
    }
    let mut at = 0usize;
    for _ in 0..MAX_BEHIND {
        if !spend(work, 1) {
            return None;
        }
        if at == b.len() {
            let body = &b[header as usize..size as usize];
            // its children and theirs, eight octets the least each
            if !spend(work, body.len() / 4) {
                return None;
            }
            let mut timed = false;
            boxes::for_each_child(body, |child| {
                let traf = child.body(body);
                timed |= child.kind == boxtype::TRAF
                    && boxes::find_child(traf, boxtype::TFDT)?.is_some();
                Ok(())
            })
            .ok()?;
            return timed.then_some(size as usize);
        }
        let (kind, _, size) = box_head(&b[at..], (b.len() - at) as u64)?;
        if !BEHIND_MOOF.contains(&&kind) {
            return None;
        }
        at += usize::try_from(size).ok()?;
    }
    None
}

/// The largest `moof` offset any `tfra` of an `mfra` atom names, below `len`.
fn last_moof(mfra: &[u8], len: u64) -> Option<u64> {
    let h = boxes::read_box_header(mfra, 0).ok().filter(|h| h.kind == boxtype::MFRA)?;
    let body = h.body(mfra);
    let mut last = None;
    let _ = boxes::for_each_child(body, |child| {
        if child.kind == boxtype::TFRA {
            let (_, rows) = parse_tfra(child.body(body))?;
            let most = rows.iter().map(|r| r.1).filter(|&at| at < len).max();
            last = last.max(most);
        }
        Ok(())
    });
    last
}

/// The second `moof` offset the `tfra` of track `id` names, where that is below `last`.
fn second_moof(mfra: &[u8], id: u32, last: u64) -> Option<u64> {
    let h = boxes::read_box_header(mfra, 0).ok()?;
    let body = h.body(mfra);
    let (mut first, mut second) = (u64::MAX, u64::MAX);
    let _ = boxes::for_each_child(body, |child| {
        if child.kind == boxtype::TFRA {
            let (track, rows) = parse_tfra(child.body(body))?;
            for (_, at) in rows.into_iter().filter(|_| track == id) {
                if at < first {
                    (first, second) = (at, first);
                } else if at > first {
                    second = second.min(at);
                }
            }
        }
        Ok(())
    });
    (second < last).then_some(second)
}

impl Fetch for TailAt {
    type Out = Tail;
    type Err = Infallible;

    fn poll(&mut self) -> Result<Step<Tail>, Infallible> {
        let len = self.len;
        Ok(match self.step {
            TailStep::Start if len < 16 => Step::Done(Tail::default()),
            TailStep::Start if self.length_only => {
                self.work = Work::default();
                self.scan_read(SCAN_FIRST.min(len))
            }
            TailStep::Start => self.mfro_read(),
            TailStep::Mfro => match mfra_size(&self.mfro[..self.got]) {
                Some(size) if (16..=MAX_MFRA.min(len)).contains(&size) => {
                    self.read(TailStep::Mfra, len - size, size, false)
                }
                _ => self.sidx_from(self.sidx_at, SIDX_READ),
            },
            TailStep::Scan => self.scan_step(),
            TailStep::Mfra => {
                self.tail.mfra.truncate(self.got);
                match last_moof(&self.tail.mfra, len) {
                    Some(at) => {
                        let second = self.keyed.and_then(|id| second_moof(&self.tail.mfra, id, at));
                        self.second = second.map_or(Second::Off, Second::Wanted);
                        self.read(TailStep::Moof { at }, at, MOOF_FIRST.min(len - at), true)
                    }
                    None => self.done(),
                }
            }
            TailStep::Moof { at } => {
                self.tail.moof.truncate(self.got);
                self.moof_at(at)
            }
            TailStep::Whole => {
                if self.got < self.tail.moof.len() {
                    self.tail.moof.clear();
                }
                self.moof_done()
            }
            TailStep::Sidx { at } => self.sidx_hop(at),
        })
    }

    fn buf(&mut self) -> &mut [u8] {
        match self.step {
            TailStep::Mfro => &mut self.mfro,
            TailStep::Mfra => &mut self.tail.mfra,
            TailStep::Moof { .. } | TailStep::Whole => &mut self.tail.moof,
            TailStep::Sidx { .. } => &mut self.win,
            TailStep::Scan => &mut self.win[..self.fresh],
            TailStep::Start => &mut [],
        }
    }

    fn filled(&mut self, n: usize) {
        self.got = n.min(self.buf().len());
    }
}

#[cfg(test)]
// Test code builds its inputs on the heap.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    fn be32(values: &[u32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_be_bytes()).collect()
    }

    #[test]
    fn a_track_fragment_header_carries_what_its_flags_say() {
        let mut body = be32(&[0x0002_0029, 7]);
        body.extend(0x1234u64.to_be_bytes());
        body.extend(be32(&[512, 0x0101_0000]));
        let tfhd = parse_tfhd(&body).expect("a whole tfhd");
        assert_eq!(tfhd.track_id, 7);
        assert_eq!(tfhd.base_data_offset, Some(0x1234));
        assert_eq!((tfhd.duration, tfhd.size, tfhd.flags), (Some(512), None, Some(0x0101_0000)));
        assert!(tfhd.base_is_moof && !tfhd.empty);
        assert!(parse_tfhd(&body[..10]).is_err());
    }

    #[test]
    fn a_run_yields_the_fields_it_carries_and_ends_with_its_box() {
        let mut body = be32(&[0x0100_0A05, 2, 100, 0x0200_0000]);
        body.extend(be32(&[10]));
        body.extend((-3i32).to_be_bytes());
        body.extend(be32(&[20, 5]));
        let mut run = parse_trun(&body).expect("a whole trun");
        assert_eq!(
            (run.count, run.data_offset, run.first_flags),
            (2, Some(100), Some(0x0200_0000))
        );
        assert_eq!(
            run.row(),
            Ok(TrunRow { duration: None, size: Some(10), flags: None, offset: -3 })
        );
        assert_eq!(
            run.row(),
            Ok(TrunRow { duration: None, size: Some(20), flags: None, offset: 5 })
        );
        assert!(run.row().is_err(), "a third row is past the box");
    }

    #[test]
    fn a_version_0_composition_offset_is_read_signed() {
        let mut body = be32(&[0x0000_0800, 1]);
        body.extend((-1000i32).to_be_bytes());
        let mut run = parse_trun(&body).expect("a whole trun");
        assert_eq!(run.row().map(|r| r.offset), Ok(-1000));
    }

    #[test]
    fn a_segment_index_names_each_fragment_by_time_and_offset() {
        let mut body = be32(&[0, 1, 1000, 500, 16]);
        body.extend([0, 0, 0, 2]);
        body.extend(be32(&[300, 2000, 0x9000_0000, 400, 1000, 0x9000_0000]));
        let sidx = parse_sidx(&body).expect("a whole sidx");
        let mut out = Vec::new();
        sidx_fragments(&sidx, 1000, None, &mut out);
        assert_eq!(
            out,
            [
                FragmentRef { time_ns: 500_000_000, offset: 1016 },
                FragmentRef { time_ns: 2_500_000_000, offset: 1316 },
            ]
        );
    }

    #[test]
    fn the_last_octets_of_a_file_say_where_its_index_starts() {
        let mut tail = vec![9u8; 5];
        tail.extend([0, 0, 0, 16]);
        tail.extend(b"mfro");
        tail.extend(be32(&[0, 77]));
        assert_eq!(mfra_size(&tail), Some(77));
        assert_eq!(mfra_size(&tail[..20]), None);
    }

    fn atom(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = be32(&[8 + body.len() as u32]);
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    /// A head of 20000 `trex` and `sidx` atoms, each of its own track, names the first
    /// [`MAX_TRACKS`] of each and holds no more.
    #[test]
    fn a_head_of_many_tracks_names_a_bounded_number_of_them() {
        const FLOOD: u32 = 20_000;
        let of = |kind: &[u8; 4], body: fn(u32) -> Vec<u32>| -> Vec<u8> {
            (1..=FLOOD).flat_map(|track_id| atom(kind, &be32(&body(track_id)))).collect()
        };
        let trex = of(b"trex", |track_id| vec![0, track_id, 1, 0, 0, 0]);
        let sidx = of(b"sidx", |track_id| vec![0, track_id, 1000, 0, 0, 0]);
        let head = [atom(b"ftyp", b"iso5"), atom(b"moov", &atom(b"mvex", &trex)), sidx].concat();
        for named in [movie_tracks(&head), sidx_tracks(&head)] {
            assert_eq!((named.len(), named[MAX_TRACKS - 1]), (MAX_TRACKS, MAX_TRACKS as u32));
            assert!(named.capacity() <= MAX_TRACKS, "{} held", named.capacity());
        }
    }

    /// A version 0 `sidx` of track 1 at 1000 ticks a second, `refs` as size and duration.
    fn sidx(earliest: u32, refs: &[(u32, u32)]) -> Vec<u8> {
        let mut body = be32(&[0, 1, 1000, earliest, 0, refs.len() as u32]);
        for &(size, duration) in refs {
            body.extend(be32(&[size, duration, 0x9000_0000]));
        }
        atom(b"sidx", &body)
    }

    fn walk(file: &[u8], from: u64) -> (Tail, usize) {
        let mut log = Vec::new();
        let mut at = TailAt::new(file.len() as u64, Some(from));
        let tail = profluens_core::fetch::drive_slice_log(&mut at, file, &mut log).unwrap();
        (tail, log.len())
    }

    #[test]
    fn the_sidx_chain_is_followed_a_read_a_fragment_up_to_its_cap() {
        let mdat = atom(b"mdat", &[0; 8]);
        let fragment = |n: u32| [sidx(n * 1000, &[(mdat.len() as u32, 1000)]), mdat.clone()];
        let file: Vec<u8> = (0..5).flat_map(fragment).flatten().collect();
        let (tail, reads) = walk(&file, 0);
        assert_eq!((reads, tail.sidx_ends.len(), tail.capped_at), (6, 5, None), "the mfro, five");
        assert_eq!(tail.sidx_ends[4], file.len() as u64 - mdat.len() as u64);

        let n = MAX_SIDX_READS + 50;
        let file: Vec<u8> = (0..n).flat_map(fragment).flatten().collect();
        let (tail, reads) = walk(&file, 0);
        let step = (file.len() / n as usize) as u64;
        assert_eq!(reads, 1 + MAX_SIDX_READS as usize);
        assert_eq!(tail.sidx_ends.len(), MAX_SIDX_READS as usize);
        assert_eq!(tail.capped_at, Some(u64::from(MAX_SIDX_READS) * step));
    }

    #[test]
    fn a_sidx_the_read_cuts_is_read_again_whole_and_the_chain_goes_on() {
        let moof = atom(b"moof", &[0; 8]);
        // both index the moof behind them, the big one a byte a reference
        let refs: Vec<(u32, u32)> = (0..400).map(|n| (u32::from(n < 16), 10)).collect();
        let (small, big) = (sidx(0, &[(moof.len() as u32, 4000)]), sidx(0, &refs));
        assert!(small.len() + big.len() > SIDX_READ as usize);
        let first = [small.clone(), big.clone(), moof.clone()].concat();
        let file = [first.clone(), sidx(4000, &[(moof.len() as u32, 1000)]), moof].concat();
        let (tail, reads) = walk(&file, 0);
        assert_eq!(reads, 4, "the mfro, the first, the big sidx again, the second fragment");
        assert_eq!(tail.sidx_ends, [44, (44 + big.len()) as u64, (first.len() + 44) as u64]);
        assert_eq!(&tail.sidx[..small.len()], &small[..]);
    }

    /// A `moof` of one `traf` whose `tfdt` states `time`.
    fn timed_moof(time: u32) -> Vec<u8> {
        let traf = [atom(b"tfhd", &be32(&[0, 1])), atom(b"tfdt", &be32(&[0, time]))].concat();
        atom(b"moof", &atom(b"traf", &traf))
    }

    /// The `sidx` that leads fragment `n` of [`fragments`], of `data` sample bytes.
    fn leading(n: u32, data: usize) -> Vec<u8> {
        sidx(n * 1000, &[((timed_moof(0).len() + 8 + data) as u32, 1000)])
    }

    /// `count` fragments of a `moof` and `data` bytes of samples, a `sidx` ahead of each where
    /// `led`, a head in front.
    fn fragments(count: u32, data: usize, led: bool) -> Vec<u8> {
        let mut file = atom(b"ftyp", b"iso5");
        for n in 0..count {
            if led {
                file.extend(leading(n, data));
            }
            file.extend(timed_moof(n * 1000));
            file.extend(atom(b"mdat", &vec![n as u8; data]));
        }
        file
    }

    fn length_of(file: &[u8], sidx_at: Option<u64>) -> (Tail, Vec<Need>) {
        let mut log = Vec::new();
        let mut at = TailAt::new(file.len() as u64, sidx_at).length_only();
        let tail = profluens_core::fetch::drive_slice_log(&mut at, file, &mut log).unwrap();
        let end = |need: &Need| need.at + need.len as u64;
        assert!(log.iter().all(|need| need.len > 0 && end(need) <= file.len() as u64));
        (tail, log)
    }

    /// Where the last fragment of [`fragments`] starts in a file of `len` bytes.
    fn last_at(len: usize, data: usize, led: bool) -> usize {
        len - 8 - data - timed_moof(0).len() - if led { leading(0, data).len() } else { 0 }
    }

    #[test]
    fn the_length_alone_reads_the_last_fragment_however_many_there_are() {
        for count in [1, 7, 400] {
            let file = fragments(count, 100_000, false);
            let (tail, log) = length_of(&file, None);
            assert_eq!(tail.moof, timed_moof((count - 1) * 1000), "{count} fragments");
            assert!(tail.sidx_ends.is_empty() && tail.mfra.is_empty());
            assert_eq!(log.len(), 1, "{count} fragments: {log:?}");
            assert_eq!(log[0].len as u64, SCAN_FIRST.min(file.len() as u64));

            // a sidx ahead of each fragment, the chain's last is what the scan gives
            let file = fragments(count, 100_000, true);
            let (tail, log) = length_of(&file, Some(12));
            let last = leading(count - 1, 100_000);
            let end = last_at(file.len(), 100_000, true) + last.len();
            assert!(tail.sidx.ends_with(&last), "{count} fragments");
            assert_eq!(tail.sidx_ends.last().copied(), Some(end as u64), "{count} fragments");
            assert!(tail.moof.is_empty() && log.len() == 1, "{count} fragments: {log:?}");
        }
        // a fragment larger than the first read is reached by the reads ahead of it
        let file = fragments(3, 700_000, true);
        let (tail, log) = length_of(&file, Some(12));
        assert!(tail.sidx.ends_with(&leading(2, 700_000)));
        assert!(tail.moof.is_empty());
        assert_eq!(log.len(), 2, "{log:?}");
        assert_eq!(log[1].at + log[1].len as u64, log[0].at, "back to back, nothing read twice");
    }

    /// The `sidx` ahead of a `moof` that starts the scan's window is read for, not left out.
    #[test]
    fn a_moof_at_the_start_of_what_is_held_has_its_sidx_read() {
        let data = SCAN_FIRST as usize - 8 - timed_moof(0).len() - 10;
        let file = fragments(2, data, true);
        assert_eq!(file.len() - last_at(file.len(), data, false), SCAN_FIRST as usize - 10);
        let (tail, log) = length_of(&file, Some(12));
        assert!(tail.sidx.ends_with(&leading(1, data)));
        assert!(tail.moof.is_empty());
        assert_eq!(log.len(), 2, "{log:?}");
    }

    /// Earlier fragments carrying `sidx` atoms for other tracks with later ends are retained by
    /// the tail shortcut, matching the forward walk's duration.
    #[test]
    fn tail_shortcut_retains_longer_earlier_track_sidx() {
        let sidx_for = |track_id: u32, earliest: u32, refs: &[(u32, u32)]| -> Vec<u8> {
            let mut body = be32(&[0, track_id, 1000, earliest, 0, refs.len() as u32]);
            for &(size, duration) in refs {
                body.extend(be32(&[size, duration, 0x9000_0000]));
            }
            atom(b"sidx", &body)
        };
        let timed_for = |track_id: u32, time: u32| -> Vec<u8> {
            let traf =
                [atom(b"tfhd", &be32(&[0, track_id])), atom(b"tfdt", &be32(&[0, time]))].concat();
            atom(b"moof", &atom(b"traf", &traf))
        };
        let max_sidx_end = |tail: &Tail| -> u64 {
            let (mut at, mut best) = (0usize, 0u64);
            while at < tail.sidx.len() {
                let header = boxes::read_box_header(&tail.sidx, at).unwrap();
                at = header.end;
                let parsed = parse_sidx(header.body(&tail.sidx)).unwrap();
                best = best.max(sidx_end(&parsed));
            }
            best
        };

        // Case 1: both fragments fit in SCAN_FIRST, no track hints supplied.
        let mdat_small = atom(b"mdat", &[1; 2000]);
        let moof_one = timed_for(1, 10_000);
        let moof_two = timed_for(2, 2_000);
        let frag_one = [
            sidx_for(1, 10_000, &[((moof_one.len() + mdat_small.len()) as u32, 1_000)]),
            moof_one,
            mdat_small.clone(),
        ]
        .concat();
        let frag_two = [
            sidx_for(2, 2_000, &[((moof_two.len() + mdat_small.len()) as u32, 1_000)]),
            moof_two,
            mdat_small,
        ]
        .concat();
        let file = [atom(b"ftyp", b"iso5"), frag_one, frag_two].concat();
        let (walked, _) = walk(&file, 12);
        let (shortcut, _) = length_of(&file, Some(12));
        assert_eq!(max_sidx_end(&walked), 11_000);
        assert_eq!(max_sidx_end(&shortcut), 11_000);

        // Case 2: track 1 ended before SCAN_FIRST, track hints force expansion to cover track 1.
        let mdat_big = atom(b"mdat", &[2; 300_000]);
        let moof_one = timed_for(1, 10_000);
        let moof_two = timed_for(2, 2_000);
        let frag_one = [
            sidx_for(1, 10_000, &[((moof_one.len() + mdat_big.len()) as u32, 1_000)]),
            moof_one,
            mdat_big.clone(),
        ]
        .concat();
        let frag_two = [
            sidx_for(2, 2_000, &[((moof_two.len() + mdat_big.len()) as u32, 1_000)]),
            moof_two,
            mdat_big,
        ]
        .concat();
        let file = [atom(b"ftyp", b"iso5"), frag_one, frag_two].concat();
        let mut at =
            TailAt::new(file.len() as u64, Some(12)).with_sidx_tracks(vec![1, 2]).length_only();
        let mut log = Vec::new();
        let expanded = profluens_core::fetch::drive_slice_log(&mut at, &file, &mut log).unwrap();
        assert_eq!(max_sidx_end(&expanded), 11_000);
        assert!(log.len() >= 2);
    }

    /// A track declared in `moov` that first appears after the head forces the tail shortcut to
    /// expand past the final fragment so its longer duration is not missed.
    #[test]
    fn tail_shortcut_expands_for_track_first_appearing_after_head() {
        let sidx_for = |track_id: u32, earliest: u32, refs: &[(u32, u32)]| -> Vec<u8> {
            let mut body = be32(&[0, track_id, 1000, earliest, 0, refs.len() as u32]);
            for &(size, duration) in refs {
                body.extend(be32(&[size, duration, 0x9000_0000]));
            }
            atom(b"sidx", &body)
        };
        let timed_for = |track_id: u32, time: u32| -> Vec<u8> {
            let traf =
                [atom(b"tfhd", &be32(&[0, track_id])), atom(b"tfdt", &be32(&[0, time]))].concat();
            atom(b"moof", &atom(b"traf", &traf))
        };
        let max_sidx_end = |tail: &Tail| -> u64 {
            let (mut at, mut best) = (0usize, 0u64);
            while at < tail.sidx.len() {
                let header = boxes::read_box_header(&tail.sidx, at).unwrap();
                at = header.end;
                let parsed = parse_sidx(header.body(&tail.sidx)).unwrap();
                best = best.max(sidx_end(&parsed));
            }
            best
        };
        let trex = |track_id: u32| atom(b"trex", &be32(&[0, track_id, 1, 0, 0, 0]));
        let moov = atom(b"moov", &atom(b"mvex", &[trex(1), trex(2)].concat()));
        let mdat_mid = atom(b"mdat", &[3; 300_000]);
        let moof_a = timed_for(2, 0);
        let moof_b = timed_for(1, 10_000);
        let moof_c = timed_for(2, 2_000);
        let frag_a = [
            sidx_for(2, 0, &[((moof_a.len() + mdat_mid.len()) as u32, 1_000)]),
            moof_a,
            mdat_mid.clone(),
        ]
        .concat();
        let frag_b = [
            sidx_for(1, 10_000, &[((moof_b.len() + mdat_mid.len()) as u32, 1_000)]),
            moof_b,
            mdat_mid.clone(),
        ]
        .concat();
        let frag_c = [
            sidx_for(2, 2_000, &[((moof_c.len() + mdat_mid.len()) as u32, 1_000)]),
            moof_c,
            mdat_mid,
        ]
        .concat();
        let head = [atom(b"ftyp", b"iso5"), moov, frag_a].concat();
        assert_eq!(sidx_tracks(&head), vec![2]);
        assert_eq!(movie_tracks(&head), vec![1, 2]);
        let sidx_at = sidx_chain(&head);
        let file = [head, frag_b, frag_c].concat();
        let (walked, _) = walk(&file, sidx_at.unwrap());
        assert_eq!(max_sidx_end(&walked), 11_000);
        let mut at = TailAt::new(file.len() as u64, sidx_at)
            .with_sidx_tracks(vec![2])
            .with_movie_tracks(vec![1, 2])
            .length_only();
        let mut log = Vec::new();
        let shortcut = profluens_core::fetch::drive_slice_log(&mut at, &file, &mut log).unwrap();
        assert_eq!(max_sidx_end(&shortcut), 11_000);
        assert!(log.len() >= 2);
    }

    /// A final `moof` mentioning track 1 does not suppress expansion when `leading` only has a
    /// `sidx` for track 2, because the shortcut discards `moof` whenever `leading` is non-empty.
    #[test]
    fn tail_shortcut_does_not_trust_discarded_moof_for_missing_sidx_track() {
        let sidx_for = |track_id: u32, earliest: u32, refs: &[(u32, u32)]| -> Vec<u8> {
            let mut body = be32(&[0, track_id, 1000, earliest, 0, refs.len() as u32]);
            for &(size, duration) in refs {
                body.extend(be32(&[size, duration, 0x9000_0000]));
            }
            atom(b"sidx", &body)
        };
        let traf_for = |track_id: u32, time: u32| -> Vec<u8> {
            atom(
                b"traf",
                &[atom(b"tfhd", &be32(&[0, track_id])), atom(b"tfdt", &be32(&[0, time]))].concat(),
            )
        };
        let max_sidx_end = |tail: &Tail| -> u64 {
            let (mut at, mut best) = (0usize, 0u64);
            while at < tail.sidx.len() {
                let header = boxes::read_box_header(&tail.sidx, at).unwrap();
                at = header.end;
                let parsed = parse_sidx(header.body(&tail.sidx)).unwrap();
                best = best.max(sidx_end(&parsed));
            }
            best
        };
        let mdat = atom(b"mdat", &[4; 300_000]);
        let moof_one = atom(b"moof", &traf_for(1, 10_000));
        let moof_two = atom(b"moof", &[traf_for(1, 1_000), traf_for(2, 2_000)].concat());
        let frag_one = [
            sidx_for(1, 10_000, &[((moof_one.len() + mdat.len()) as u32, 1_000)]),
            moof_one,
            mdat.clone(),
        ]
        .concat();
        let frag_two =
            [sidx_for(2, 2_000, &[((moof_two.len() + mdat.len()) as u32, 1_000)]), moof_two, mdat]
                .concat();
        let file = [atom(b"ftyp", b"iso5"), frag_one, frag_two].concat();
        let (walked, _) = walk(&file, 12);
        assert_eq!(max_sidx_end(&walked), 11_000);
        let mut at = TailAt::new(file.len() as u64, Some(12))
            .with_sidx_tracks(vec![2])
            .with_movie_tracks(vec![1, 2])
            .length_only();
        let mut log = Vec::new();
        let shortcut = profluens_core::fetch::drive_slice_log(&mut at, &file, &mut log).unwrap();
        assert_eq!(max_sidx_end(&shortcut), 11_000);
        assert!(log.len() >= 2);
    }

    /// Both tracks' `sidx` atoms lead a fragment, each is given, in the file's order.
    #[test]
    fn every_sidx_ahead_of_the_last_moof_is_given() {
        let mdat = atom(b"mdat", &[3; 500]);
        let (first, second) = (sidx(4000, &[(700, 1000)]), sidx(4000, &[(700, 990)]));
        let head = [atom(b"ftyp", b"iso5"), sidx(0, &[(1, 1)]), timed_moof(0), mdat.clone()];
        let file = [head.concat(), first.clone(), second.clone(), timed_moof(4000), mdat].concat();
        let (tail, _) = length_of(&file, Some(12));
        assert_eq!(tail.sidx, [first.clone(), second].concat());
        let at = file.len() - 508 - timed_moof(0).len();
        assert_eq!(tail.sidx_ends, [(at - first.len()) as u64, at as u64]);
    }

    /// A file that ends in an `mfra` has its length by the `moof` that names, the `sidx` atoms
    /// ahead of it or not. The scan gives the `moof` and reads no `mfra`.
    #[test]
    fn an_mfra_behind_the_last_fragment_is_stepped_over_not_read() {
        for led in [false, true] {
            let mut file = fragments(4, 50_000, led);
            let mfro = atom(b"mfro", &be32(&[0, 24 + 16]));
            file.extend(atom(b"mfra", &[atom(b"tfra", &[0; 8]), mfro].concat()));
            let (tail, log) = length_of(&file, None);
            assert_eq!(tail.moof, timed_moof(3000), "led {led}");
            assert_eq!((log.len(), tail.mfra.len(), tail.sidx.len()), (1, 0, 0), "led {led}");
        }
    }

    /// Sample bytes that spell a `moof`, one whose atoms do not end with the file and one that
    /// holds no time, are passed over for the fragment's own.
    #[test]
    fn sample_data_that_spells_moof_is_not_the_last_moof() {
        let mut data = vec![7u8; 9000];
        data[100..108].copy_from_slice(&[0, 0, 0, 64, b'm', b'o', b'o', b'f']);
        data[5000..5004].copy_from_slice(b"moof");
        // a whole untimed moof whose atoms do run to the end
        let behind = [
            atom(b"moof", &atom(b"traf", &atom(b"tfhd", &be32(&[0, 1])))),
            atom(b"free", &[0; 40]),
        ];
        let behind = behind.concat();
        let at = data.len() - behind.len();
        data[at..].copy_from_slice(&behind);
        let mdat = atom(b"mdat", &data);
        let file = [atom(b"ftyp", b"iso5"), timed_moof(5000), mdat].concat();
        let (tail, log) = length_of(&file, None);
        assert_eq!(tail.moof, timed_moof(5000));
        assert_eq!(log.len(), 1);
        let free = &mut Work { spent: 0, limit: usize::MAX };
        assert!(last_moof_in(&data, free).is_none());
        assert!(last_moof_in(b"moof", free).is_none() && last_moof_in(&[], free).is_none());
    }

    /// The scan of `file` for its length, what it gave, the bytes it read and the work it spent.
    fn scan_work(file: &[u8], sidx_at: Option<u64>) -> (Tail, u64, usize) {
        let mut log = Vec::new();
        let mut at = TailAt::new(file.len() as u64, sidx_at).length_only();
        let tail = profluens_core::fetch::drive_slice_log(&mut at, file, &mut log).unwrap();
        let read = log.iter().filter(|need| need.len > 16).map(|need| need.len as u64).sum();
        (tail, read, at.work.spent)
    }

    /// A tail packed with atoms that pass for a `moof` or a `sidx` until late costs the scan no
    /// more work than the bytes it read, a grow of the window and all.
    #[test]
    fn a_tail_of_candidates_that_fail_late_costs_the_scan_its_bytes() {
        // empty moofs, each runs over the ones behind it, then holds no time
        let spam: Vec<u8> = (0..8192).flat_map(|_| atom(b"moof", &[])).collect();
        let samples = atom(b"mdat", &vec![0; SCAN_FIRST as usize]);
        let file = [atom(b"ftyp", b"iso5"), samples, spam].concat();
        let (tail, read, spent) = scan_work(&file, None);
        assert_eq!((tail, read), (Tail::default(), file.len() as u64), "two reads, the whole file");
        assert!(spent as u64 <= read, "{spent} for {read} bytes");

        // sidx atoms of a size to the moof and 65535 rows, each reads the ones behind it
        let mut head = be32(&[0]);
        head.extend(b"sidx");
        head.extend(be32(&[0, 1, 1000, 0, 0, 0xFFFF]));
        let spam: Vec<u8> = (0..4096).flat_map(|_| head.clone()).collect();
        let file = [atom(b"ftyp", b"iso5"), spam, timed_moof(0), atom(b"mdat", &[0; 8])].concat();
        let (tail, read, spent) = scan_work(&file, None);
        assert!(spent as u64 <= read, "{spent} for {read} bytes");
        assert_eq!(tail, Tail::default(), "a chain cut short is not taken, the index is asked");

        // an ordinary file spends a small part of it
        let file = fragments(400, 1000, true);
        let (tail, read, spent) = scan_work(&file, Some(12));
        assert!(tail.sidx.ends_with(&leading(399, 1000)));
        assert!(spent as u64 * 8 <= read, "{spent} for {read} bytes");

        // a chain of many tracks, big atoms of a track none plays read first for each
        let sidx_of = |track_id: u32, rows: u32| {
            let mut body = be32(&[0, track_id, 1000, 0, 0, rows]);
            body.extend((0..rows).flat_map(|_| be32(&[0, 0, 0x9000_0000])));
            atom(b"sidx", &body)
        };
        let tracks: Vec<u32> = (1..=500).collect();
        let big: Vec<u8> = (0..2).flat_map(|_| sidx_of(9999, 2000)).collect();
        let small: Vec<u8> = tracks.iter().flat_map(|&track_id| sidx_of(track_id, 0)).collect();
        let moof = [timed_moof(0), atom(b"mdat", &[0; 8])].concat();
        let file = [atom(b"ftyp", b"iso5"), big.clone(), small.clone(), moof].concat();
        let mut log = Vec::new();
        let mut at = TailAt::new(file.len() as u64, None)
            .with_sidx_tracks(tracks.clone())
            .with_movie_tracks(tracks)
            .length_only();
        let tail = profluens_core::fetch::drive_slice_log(&mut at, &file, &mut log).unwrap();
        assert_eq!(tail.sidx, [big, small].concat(), "every track covered, the chain whole");
        let read = log.iter().map(|need| need.len).sum::<usize>();
        assert_eq!(read, file.len(), "one read");
        assert!(at.work.spent <= read, "{} for {read} bytes", at.work.spent);
    }

    /// No timed `moof` within the scan's reach, the `mfra` and the `sidx` chain tell the length
    /// as they do without the scan.
    #[test]
    fn a_scan_that_finds_no_moof_falls_back_to_the_index() {
        // fragments of no tfdt, the chain is walked
        let mdat = atom(b"mdat", &[0; 64]);
        let untimed = atom(b"moof", &atom(b"traf", &atom(b"tfhd", &be32(&[0, 1]))));
        let size = (untimed.len() + mdat.len()) as u32;
        let fragment = |n: u32| [sidx(n * 1000, &[(size, 1000)]), untimed.clone(), mdat.clone()];
        let file: Vec<u8> = (0..5).flat_map(fragment).flatten().collect();
        let (tail, log) = length_of(&file, Some(0));
        assert!(tail.moof.is_empty());
        assert_eq!((tail.sidx_ends.len(), log.len()), (5, 1 + 1 + 5), "the scan, the mfro, five");

        // a last fragment past the scan's cap
        let file = fragments(2, SCAN_MIN as usize + 4096, true);
        let (tail, log) = length_of(&file, Some(12));
        assert!(tail.moof.is_empty());
        assert_eq!(tail.sidx_ends.len(), 2);
        let scanned: u64 = log.iter().take_while(|need| need.len > 16).map(|n| n.len as u64).sum();
        assert_eq!(scanned, SCAN_MIN, "{log:?}");
    }

    /// A file with neither an `mfra` nor a `sidx` chain has a length by its last `moof` alone.
    /// A caller that wants the fragments reads as before, the `mfro` and no more.
    #[test]
    fn a_file_of_no_index_has_a_length_by_the_scan_alone() {
        let file = fragments(6, 3000, false);
        let mut log = Vec::new();
        let mut at = TailAt::new(file.len() as u64, None);
        let tail = profluens_core::fetch::drive_slice_log(&mut at, &file, &mut log).unwrap();
        assert_eq!((tail, log.len()), (Tail::default(), 1), "{log:?}");

        let mut at = TailAt::new(file.len() as u64, None).length_only();
        let mut log = Vec::new();
        let tail = profluens_core::fetch::drive_slice_log(&mut at, &file, &mut log).unwrap();
        assert_eq!((&tail.moof, log.len()), (&timed_moof(5000), 1));
        // the machine is reusable, a second run reads the same
        let again = profluens_core::fetch::drive_slice_log(&mut at, &file, &mut log).unwrap();
        assert_eq!((again, log.len()), (tail, 2));
        // nothing found, the mfro is asked and the walk ends
        let none = vec![0u8; 5000];
        let (tail, log) = length_of(&none, None);
        assert_eq!((tail, log.len()), (Tail::default(), 2));
        let (short, log) = length_of(&file[..10], None);
        assert_eq!((short, log.len()), (Tail::default(), 0));
    }

    #[test]
    fn a_chain_that_points_nowhere_new_or_past_the_file_ends() {
        let moof = atom(b"moof", &[0; 8]);
        let file = [sidx(0, &[(0, 1000)]), moof.clone()].concat();
        assert_eq!(walk(&file, 0).1, 2, "a size of 0 points back at the moof");
        let file = [sidx(0, &[(1 << 30, 1000)]), moof].concat();
        let (tail, reads) = walk(&file, 0);
        assert_eq!((reads, tail.sidx_ends.len()), (2, 1));
        assert_eq!(walk(&file, 1 << 40).1, 1, "a chain past the file reads nothing");
    }
}
