//! A track's sample tables held in the shape the file states them (ISO/IEC 14496-12 8.6, 8.7),
//! and the walk of every track's samples in file order. A sample is its track and its number
//! there. Its offset is its chunk's plus the sizes before it in the chunk, its times a search
//! of the runs, so the walk forward keeps a place a track and the tables cost what the boxes do.
//!
//! Edits that go back in media time show samples again. The runs of edits that go forward are
//! the legs of such a track, and a sample of the n-th lies n times 2^46 past its offset. So its
//! places rise with its times over the whole walk, which only a source that goes back takes past
//! the first leg.

use crate::mp4::boxes::{self, BoxError, ElstEntry, SampleSizes};
use crate::mp4::edit::{self, Edit, EditList, Lead, MAX_EDITS};
use crate::mp4::reader::{
    MAX_SAMPLES, MAX_SHARE, MAX_TRACKS, Mp4Error, PACE_RESUME, PACE_SLACK, PCM_GROUP, RapGroup,
    Room, Sample, SizeStats, Stbl, TrackKind,
};

/// A sample of the tables, ordered as the file stores them, by offset then track.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SampleId {
    /// The leg and the offset above the track index, as [`Sample`] packs them.
    place: u64,
    /// Its number in its track's tables, a group's number for grouped PCM.
    n: u32,
}

impl SampleId {
    pub(crate) fn new(track: u16, offset: u64, n: u32) -> SampleId {
        SampleId { place: offset << Sample::TRACK_BITS | u64::from(track), n }
    }

    pub fn track(&self) -> usize {
        (self.place & ((1 << Sample::TRACK_BITS) - 1)) as usize
    }

    pub fn offset(&self) -> u64 {
        self.at() & Sample::MAX_OFFSET
    }

    /// See [`Sample::at`].
    pub(crate) fn at(&self) -> u64 {
        self.place >> Sample::TRACK_BITS
    }

    /// The leg it is of, 0 but for a sample shown again.
    pub(crate) fn leg(&self) -> u16 {
        leg_of(self.at())
    }

    pub(crate) fn number(&self) -> u32 {
        self.n
    }
}

/// The leg of the place `at`, see [`Sample::at`].
pub(crate) fn leg_of(at: u64) -> u16 {
    u16::try_from(at >> Sample::OFFSET_BITS).unwrap_or(u16::MAX)
}

/// The chunk offsets, 32 bits wide where every one fits.
enum Offsets {
    Narrow(Box<[u32]>),
    Wide(Box<[u64]>),
}

impl Offsets {
    // Cold path, once per track.
    #[allow(clippy::disallowed_methods)]
    fn parse(body: &[u8], is_64: bool) -> Result<Offsets, BoxError> {
        let count_bytes = body.get(4..8).ok_or(BoxError::Truncated("chunk-offset entry_count"))?;
        let count =
            u32::from_be_bytes([count_bytes[0], count_bytes[1], count_bytes[2], count_bytes[3]])
                as usize;
        let data = &body[8..];
        if !is_64 {
            let need = count.checked_mul(4).ok_or(BoxError::Truncated("stco offset"))?;
            if data.len() < need {
                return Err(BoxError::Truncated("stco offset"));
            }
            let mut narrow = Vec::with_capacity(count);
            for chunk in &data.as_chunks::<4>().0[..count] {
                narrow.push(u32::from_be_bytes(*chunk));
            }
            return Ok(Offsets::Narrow(narrow.into_boxed_slice()));
        }
        let need = count.checked_mul(8).ok_or(BoxError::Truncated("co64 offset"))?;
        if data.len() < need {
            return Err(BoxError::Truncated("co64 offset"));
        }
        let chunks = &data.as_chunks::<8>().0[..count];
        let mut wide = Vec::with_capacity(count);
        let mut fits_narrow = true;
        for chunk in chunks {
            let val = u64::from_be_bytes(*chunk);
            fits_narrow &= val <= u64::from(u32::MAX);
            wide.push(val);
        }
        if fits_narrow {
            let narrow: Vec<u32> = wide.into_iter().map(|val| val as u32).collect();
            return Ok(Offsets::Narrow(narrow.into_boxed_slice()));
        }
        Ok(Offsets::Wide(wide.into_boxed_slice()))
    }

    fn len(&self) -> usize {
        match self {
            Offsets::Narrow(o) => o.len(),
            Offsets::Wide(o) => o.len(),
        }
    }

    /// The offset of chunk `chunk`, which must be below [`Offsets::len`].
    fn get(&self, chunk: u32) -> u64 {
        match self {
            Offsets::Narrow(o) => u64::from(o[chunk as usize]),
            Offsets::Wide(o) => o[chunk as usize],
        }
    }

    fn bytes(&self) -> usize {
        match self {
            Offsets::Narrow(o) => size_of_val(&**o),
            Offsets::Wide(o) => size_of_val(&**o),
        }
    }
}

/// The sample sizes, one for all, else 16 bits wide where every one fits.
enum Sizes {
    Constant(u32),
    Narrow(Box<[u16]>),
    Wide(Box<[u32]>),
}

impl Sizes {
    // Cold path, once per track.
    #[allow(clippy::disallowed_methods)]
    fn parse(
        body: &[u8],
        stz2: bool,
        stats_hint: Option<SizeStats>,
    ) -> Result<(Sizes, usize, SizeStats), BoxError> {
        if stz2 {
            let parsed = boxes::parse_stz2(body)?;
            let count = parsed.count();
            let SampleSizes::Table(table) = parsed else {
                let empty = SizeStats { total: 0, max: 0, has_zero: false };
                return Ok((Sizes::Constant(0), 0, empty));
            };
            let stats = stats_hint.unwrap_or_else(|| {
                let (mut total, mut max_val, mut min_val) = (0u64, 0u32, u32::MAX);
                for &val in &table {
                    total += u64::from(val);
                    max_val = max_val.max(val);
                    min_val = min_val.min(val);
                }
                SizeStats { total, max: max_val, has_zero: !table.is_empty() && min_val == 0 }
            });
            let sizes = if stats.max <= u32::from(u16::MAX) {
                Sizes::Narrow(table.iter().map(|&val| val as u16).collect())
            } else {
                Sizes::Wide(table.into_boxed_slice())
            };
            return Ok((sizes, count, stats));
        }
        let head = body.get(4..12).ok_or(BoxError::Truncated("stsz sample_count"))?;
        let sample_size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
        let sample_count = u32::from_be_bytes([head[4], head[5], head[6], head[7]]) as usize;
        if sample_size != 0 {
            let stats = SizeStats {
                total: u64::from(sample_size) * (sample_count as u64),
                max: sample_size,
                has_zero: false,
            };
            return Ok((Sizes::Constant(sample_size), sample_count, stats));
        }
        let data = &body[12..];
        let need = sample_count.checked_mul(4).ok_or(BoxError::Truncated("stsz entry_size"))?;
        if data.len() < need {
            return Err(BoxError::Truncated("stsz entry_size"));
        }
        let chunks = &data.as_chunks::<4>().0[..sample_count];
        if let Some(stats) = stats_hint {
            if stats.max <= u32::from(u16::MAX) {
                let mut narrow = Vec::with_capacity(sample_count);
                for chunk in chunks {
                    narrow.push(u32::from_be_bytes(*chunk) as u16);
                }
                return Ok((Sizes::Narrow(narrow.into_boxed_slice()), sample_count, stats));
            }
            let mut wide = Vec::with_capacity(sample_count);
            for chunk in chunks {
                wide.push(u32::from_be_bytes(*chunk));
            }
            return Ok((Sizes::Wide(wide.into_boxed_slice()), sample_count, stats));
        }
        let mut wide = Vec::with_capacity(sample_count);
        let (mut total, mut max_val, mut min_val) = (0u64, 0u32, u32::MAX);
        for chunk in chunks {
            let val = u32::from_be_bytes(*chunk);
            total += u64::from(val);
            max_val = max_val.max(val);
            min_val = min_val.min(val);
            wide.push(val);
        }
        let stats = SizeStats { total, max: max_val, has_zero: sample_count > 0 && min_val == 0 };
        let sizes = if max_val <= u32::from(u16::MAX) {
            Sizes::Narrow(wide.iter().map(|&val| val as u16).collect())
        } else {
            Sizes::Wide(wide.into_boxed_slice())
        };
        Ok((sizes, sample_count, stats))
    }

    fn sum_range(&self, start: usize, len: usize) -> u64 {
        match self {
            Sizes::Constant(size) => (len as u64).saturating_mul(u64::from(*size)),
            Sizes::Narrow(table) => match len {
                0 => 0,
                1 => u64::from(table[start]),
                _ => table[start..start + len].iter().map(|&val| u64::from(val)).sum(),
            },
            Sizes::Wide(table) => match len {
                0 => 0,
                1 => u64::from(table[start]),
                _ => table[start..start + len].iter().map(|&val| u64::from(val)).sum(),
            },
        }
    }

    fn extent_range(&self, start: usize, len: usize, base: u64) -> Option<(u64, u64)> {
        if len == 0 {
            return None;
        }
        match self {
            Sizes::Constant(0) => None,
            Sizes::Constant(size) => {
                Some((base, base.saturating_add((len as u64).saturating_mul(u64::from(*size)))))
            }
            Sizes::Narrow(table) => extent_of_narrow(&table[start..start + len], base),
            Sizes::Wide(table) => extent_of_wide(&table[start..start + len], base),
        }
    }

    /// The size of sample `n`, 0 past the table.
    fn get(&self, n: u32) -> u32 {
        match self {
            Sizes::Constant(size) => *size,
            Sizes::Narrow(t) => t.get(n as usize).map_or(0, |&s| u32::from(s)),
            Sizes::Wide(t) => t.get(n as usize).copied().unwrap_or(0),
        }
    }

    fn bytes(&self) -> usize {
        match self {
            Sizes::Constant(_) => 0,
            Sizes::Narrow(t) => size_of_val(&**t),
            Sizes::Wide(t) => size_of_val(&**t),
        }
    }
}

fn extent_of_narrow(window: &[u16], base: u64) -> Option<(u64, u64)> {
    if window.len() == 1 {
        let size = u64::from(window[0]);
        return (size != 0).then(|| (base, base.saturating_add(size)));
    }
    if window[0] != 0 && window[window.len() - 1] != 0 {
        let total: u64 = window.iter().map(|&val| u64::from(val)).sum();
        return Some((base, base.saturating_add(total)));
    }
    let (mut offset, mut start, mut end) = (base, None, 0u64);
    for &val in window {
        let size = u64::from(val);
        if size != 0 {
            start.get_or_insert(offset);
            end = offset.saturating_add(size);
        }
        offset = offset.saturating_add(size);
    }
    start.map(|first| (first, end))
}

fn extent_of_wide(window: &[u32], base: u64) -> Option<(u64, u64)> {
    if window.len() == 1 {
        let size = u64::from(window[0]);
        return (size != 0).then(|| (base, base.saturating_add(size)));
    }
    if window[0] != 0 && window[window.len() - 1] != 0 {
        let total: u64 = window.iter().map(|&val| u64::from(val)).sum();
        return Some((base, base.saturating_add(total)));
    }
    let (mut offset, mut start, mut end) = (base, None, 0u64);
    for &val in window {
        let size = u64::from(val);
        if size != 0 {
            start.get_or_insert(offset);
            end = offset.saturating_add(size);
        }
        offset = offset.saturating_add(size);
    }
    start.map(|first| (first, end))
}

/// How a track whose sizes count frames lies in the file (QTFF Sound Sample Descriptions), a sample
/// the entries of up to `packets` whole packets of a chunk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Group {
    /// The entries a packet decodes to, 0 for a track of a sample an entry.
    pub(crate) frames: u32,
    /// The octets a packet.
    pub(crate) octets: u32,
    packets: u32,
}

impl Group {
    pub(crate) const NONE: Group = Group { frames: 0, octets: 0, packets: 0 };

    /// Packets of `frames` entries in `octets` octets, as many a sample as [`PCM_GROUP`] entries
    /// hold and one at least, as FFmpeg's mov has them. None where they say no size.
    pub(crate) fn of(frames: u32, octets: u32) -> Group {
        let Some(packets) = PCM_GROUP.checked_div(frames).map(|packets| packets.max(1)) else {
            return Self::NONE;
        };
        let fits = packets.checked_mul(octets).is_some_and(|size| size <= Sample::MAX_SIZE);
        if octets == 0 || !fits {
            return Self::NONE;
        }
        Group { frames, octets, packets }
    }

    pub(crate) fn is_none(self) -> bool {
        self.frames == 0
    }

    /// The entries of `per` in whole packets, all of a track of a sample an entry.
    fn whole(self, per: u32) -> u32 {
        per - per.checked_rem(self.frames).unwrap_or(0)
    }

    /// The samples of a chunk of `per` entries.
    fn samples(self, per: u32) -> u32 {
        per.checked_div(self.frames).map_or(per, |packets| packets.div_ceil(self.packets))
    }

    /// The entries a sample holds that is not cut by the end of its chunk.
    fn span(self) -> u32 {
        (self.packets * self.frames).max(1)
    }

    /// How the chunks of a run of `per` entries each split, whole packets of them, behind `first`
    /// samples.
    fn split(self, first: u32, per: u32) -> Split {
        let samples = self.samples(per);
        let before = samples.saturating_sub(1) * self.packets;
        let packets = per.checked_div(self.frames).unwrap_or(0);
        Split {
            first,
            samples,
            span: self.span(),
            each: self.packets * self.octets,
            last: (packets - before) * self.octets,
        }
    }

    /// The octets `count` entries of a track take.
    pub(crate) fn total(self, count: u64) -> u64 {
        (count / u64::from(self.frames.max(1))).saturating_mul(u64::from(self.octets))
    }

    /// The most samples `count` entries in `chunks` chunks make.
    pub(crate) fn most(self, count: usize, chunks: usize) -> usize {
        match self.is_none() {
            true => count,
            // each chunk splits into at most one sample more than its entries fill
            false => count.min(count.div_ceil(self.span() as usize) + chunks),
        }
    }
}

/// Whether samples of `size` octets run a chunk into the next where that lies behind it, so that
/// they are not as large (FFmpeg `mov_build_index`).
pub(crate) fn runs_over(size: u32, stsc: &[u8], offsets: &[u8], co64: bool) -> bool {
    let word = |body: &[u8], at: usize| {
        body.get(at..at + 4).map_or(0, |b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    };
    let Ok(rows) = stsc_rows(stsc) else { return false };
    let place = |chunk: u32| match co64 {
        true => {
            let at = 8 + 8 * chunk as usize;
            u64::from(word(offsets, at)) << 32 | u64::from(word(offsets, at + 4))
        }
        false => u64::from(word(offsets, 8 + 4 * chunk as usize)),
    };
    let held = offsets.len().saturating_sub(8) / if co64 { 8 } else { 4 };
    let last = word(offsets, 4).min(held.min(u32::MAX as usize) as u32).saturating_sub(1);
    // each chunk once whatever the rows state
    let mut row = 0;
    (0..last).any(|chunk| {
        while rows.get(row + 1).is_some_and(|next| word(next, 0) <= chunk + 1) {
            row += 1;
        }
        let run = rows.get(row).filter(|row| word(&row[..], 0) <= chunk + 1);
        let octets = run.map_or(0, |row| u64::from(word(row, 4)) * u64::from(size));
        let room = place(chunk + 1).saturating_sub(place(chunk));
        room > 0 && octets > room
    })
}

/// How each chunk of a run of a grouped track splits into samples, told once so that a walk
/// divides by nothing.
#[derive(Clone, Copy)]
struct Split {
    /// The samples before the run.
    first: u32,
    /// The samples of a chunk.
    samples: u32,
    /// The entries a sample holds that is not cut by the end of its chunk.
    span: u32,
    /// The octets of a sample, and of the last of a chunk.
    each: u32,
    last: u32,
}

impl Split {
    /// The octets of sample `k` of a chunk.
    fn size(&self, k: u32) -> u32 {
        if k + 1 == self.samples { self.last } else { self.each }
    }

    /// The octets of the first `count` samples of a chunk.
    fn octets(&self, count: u32) -> u64 {
        match count < self.samples {
            true => u64::from(count) * u64::from(self.each),
            false => {
                u64::from(self.samples.saturating_sub(1)) * u64::from(self.each)
                    + u64::from(self.last)
            }
        }
    }
}

/// An `stsc` run with the entries before it. An entry is a sample, a frame of a grouped track.
#[derive(Clone, Copy)]
struct ChunkRun {
    first_chunk: u32,
    per_chunk: u32,
    first_entry: u32,
}

/// An `stts` run with the entries and the time before it.
#[derive(Clone, Copy)]
struct TimeRun {
    first: u32,
    delta: u32,
    dts: u64,
}

/// A `ctts` run with the samples before it.
#[derive(Clone, Copy)]
struct OffsetRun {
    first: u32,
    offset: i32,
}

/// What a track's edit list makes of its samples.
enum Edits {
    None,
    /// The list presents no sample, every time moves back by its first media time.
    Shift(i64),
    Followed {
        edits: Box<[Edit]>,
        /// The sample numbers a video edit decodes from its sync sample to its last shown,
        /// ascending and apart. One of them outside every edit is hidden. Of a caption track those
        /// up where an edit starts, shown from there.
        needed: Box<[(u32, u32)]>,
        /// What audio keeps of what lies before its first edit.
        lead: Lead,
        /// The first sample they may keep and the last.
        within: (u32, u32),
        /// They keep every one of those. False when the walk has to tell.
        whole: bool,
    },
    /// [`Edits::Followed`], and the edits behind it that go back in media time.
    Legs(Legs),
}

/// The edits of a track that go back in media time, see the module.
struct Legs {
    /// Those of every leg, one leg behind the other.
    edits: Vec<Edit>,
    needed: Vec<(u32, u32)>,
    /// Two at least.
    legs: Vec<Leg>,
    /// As in [`Edits::Followed`], of the first leg.
    lead: Lead,
    /// What the others keep, the sound or the caption each of their edits splits.
    again: Lead,
}

/// A run of edits that go forward in media time.
#[derive(Clone, Copy)]
struct Leg {
    /// Its edits and its needed ranges in those of [`Legs`], from and to.
    edits: (u32, u32),
    needed: (u32, u32),
    /// The first sample it may show or decode and the last.
    samples: (u32, u32),
    /// The first chunk by offset that holds one of them and the last.
    ords: (u32, u32),
}

impl Legs {
    fn edits(&self, leg: &Leg) -> &[Edit] {
        &self.edits[leg.edits.0 as usize..leg.edits.1 as usize]
    }

    fn needed(&self, leg: &Leg) -> &[(u32, u32)] {
        &self.needed[leg.needed.0 as usize..leg.needed.1 as usize]
    }

    /// Sample `n`, `s` by the tables, as leg `leg` has it, None for one it leaves out.
    #[cold]
    fn resolve(&self, at: u16, n: u32, mut s: Sample) -> Option<Sample> {
        let leg = self.legs.get(usize::from(at))?;
        if n < leg.samples.0 || n > leg.samples.1 {
            return None;
        }
        let lead = if at == 0 { self.lead } else { self.again };
        let (pts, hidden) = presented(self.edits(leg), self.needed(leg), lead, n, s.pts())?;
        if hidden {
            s.hide();
        }
        s.present_at(pts);
        s.put_in(at);
        Some(s)
    }
}

/// One track's tables. Empty for a track without them.
pub(crate) struct TrackTable {
    chunks: Offsets,
    /// The chunks ascending by offset, None for a track that states them so.
    by_offset: Option<Box<[u32]>>,
    /// Never empty for a track with samples, the first starts at chunk 0.
    runs: Box<[ChunkRun]>,
    /// How the chunks of each run split of a grouped track, else empty.
    splits: Box<[Split]>,
    sizes: Sizes,
    times: Box<[TimeRun]>,
    /// Empty for no `ctts`, else to the last sample.
    offsets: Box<[OffsetRun]>,
    /// The sync samples numbered from 1, None when every one is.
    sync: Option<Box<[u32]>>,
    /// Those of them a `stps` or a `rap ` group names and no `stss`.
    open: Box<[u32]>,
    /// The first sample of each run of one sample entry and its place in the track's, empty for
    /// a track of one entry.
    entries: Box<[(u32, u16)]>,
    /// The chunks before `live` the file's end cuts, with the samples of each inside it, by
    /// chunk, and those of [`TrackTable::unshare`] with none.
    cuts: Box<[(u32, u32)]>,
    /// Past the last chunk with a sample inside the file.
    live: u32,
    edits: Edits,
    /// The samples inside the file when they are the numbers below it, `prefix`. The end
    /// of a cut file takes the last of them, so they mostly are. Else the samples stated.
    total: u32,
    prefix: bool,
    has_zero: bool,
    /// The tables state samples past the end of the file.
    past_end: bool,
}

impl Default for TrackTable {
    fn default() -> Self {
        TrackTable {
            chunks: Offsets::Narrow(Box::default()),
            by_offset: None,
            runs: Box::default(),
            splits: Box::default(),
            sizes: Sizes::Constant(0),
            times: Box::default(),
            offsets: Box::default(),
            sync: None,
            open: Box::default(),
            entries: Box::default(),
            cuts: Box::default(),
            live: 0,
            edits: Edits::None,
            total: 0,
            prefix: true,
            has_zero: false,
            past_end: false,
        }
    }
}

/// The samples [`TrackTable::begins`] looks through for one that is shown.
const SHOWN_WITHIN: u32 = 4096;

/// How many of `len` ascending keys are at or below `at`, tried at `hint` and the one behind it
/// before a search, so a walk forward costs no search. `hint` is left at the answer.
fn upto(len: usize, key: impl Fn(usize) -> u32, at: u32, hint: &mut u32) -> usize {
    let holds = |i: usize| (i == 0 || key(i - 1) <= at) && (i == len || key(i) > at);
    let mut i = (*hint as usize).min(len);
    if !holds(i) {
        i = match i < len && holds(i + 1) {
            true => i + 1,
            false => bisect(len, |i| key(i) <= at),
        };
    }
    *hint = i as u32;
    i
}

/// How many of `0..len` hold `before`, which holds for a prefix of them.
fn bisect(len: usize, before: impl Fn(usize) -> bool) -> usize {
    let (mut lo, mut hi) = (0, len);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        match before(mid) {
            true => lo = mid + 1,
            false => hi = mid,
        }
    }
    lo
}

/// [`bisect`] by doubling steps from the front, two probes for an answer of one.
fn gallop(len: usize, before: impl Fn(usize) -> bool) -> usize {
    let mut lo = 0;
    while lo < len {
        let at = lo + lo.max(1).min(len - lo) - 1;
        if !before(at) {
            return lo + bisect(at - lo, |i| before(lo + i));
        }
        lo = at + 1;
    }
    len
}

fn dts_in(times: &[TimeRun], entry: u32) -> i64 {
    let idx = times.partition_point(|run| run.first <= entry);
    let Some(run) = idx.checked_sub(1).map(|i| times[i]) else { return 0 };
    let raw = run.dts + u64::from(entry - run.first) * u64::from(run.delta);
    raw.min(i64::MAX as u64) as i64
}

/// Whether audio keeps of what its first edit cuts only the sample the edit splits.
fn cuts(kind: TrackKind, primed: bool, list: &EditList) -> bool {
    kind == TrackKind::Audio && !primed && list.splits()
}

/// What the first of `edits` cuts of the sample it splits, the delay of audio without priming.
/// None behind an empty edit, where a delay cuts nothing.
fn delay_of(edits: &[Edit], lead: Lead) -> i64 {
    match (edits.first(), lead) {
        (Some(first), Lead::Split(at)) if first.start == 0 => first.media.saturating_sub(at),
        _ => 0,
    }
}

/// Where the samples of a track presented in decode order start, read off its runs. A sample
/// is an entry, or of a grouped track the entries of one chunk its run's split says.
#[derive(Clone, Copy)]
struct Starts<'a> {
    times: &'a [TimeRun],
    runs: &'a [ChunkRun],
    splits: &'a [Split],
    entries: u32,
}

impl Starts<'_> {
    /// The entries the last sample before media time `media` and the first at or past it start
    /// at.
    fn around(self, media: i64) -> (Option<u32>, Option<u32>) {
        let below = |entry: usize| dts_in(self.times, entry as u32) < media;
        let upto = bisect(self.entries as usize, below) as u32;
        let Some(last) = upto.checked_sub(1) else {
            return (None, (self.entries > 0).then_some(0));
        };
        let run = self.runs.partition_point(|run| run.first_entry <= last).checked_sub(1);
        let split = run.and_then(|index| Some((self.runs[index], self.splits.get(index)?.span)));
        let (chunk, per, span) = match split {
            Some((run, span)) if run.per_chunk > 0 => {
                let into = last - run.first_entry;
                (run.first_entry + into / run.per_chunk * run.per_chunk, run.per_chunk, span)
            }
            _ => (last, 1, 1),
        };
        let start = chunk + (last - chunk) / span * span;
        let next = start.saturating_add(span).min(chunk.saturating_add(per));
        (Some(start), (next < self.entries).then_some(next))
    }

    /// The entry and time of the sample an edit from media time `media` splits. None when a
    /// sample starts at `media` or none before it.
    fn split(self, media: i64) -> Option<(u32, i64)> {
        let (before, next) = self.around(media);
        let start = before?;
        let on_edit = next.is_some_and(|next| dts_in(self.times, next) == media);
        (!on_edit).then(|| (start, dts_in(self.times, start)))
    }

    /// Whether a sample starts inside one of `edits`.
    fn shown(self, edits: &[Edit]) -> bool {
        edits.iter().any(|edit| {
            let end = edit.media.saturating_add(edit.len);
            self.around(edit.media).1.is_some_and(|next| dts_in(self.times, next) < end)
        })
    }
}

/// Tables that do not state the samples [`split_delay_of`] reads an edit cut off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Unstated;

/// What the first edit cuts of a track as [`split_delay_of`] reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EditCut {
    /// No edit list, or a track other than audio without priming.
    Unedited,
    /// The edits show no sample of the media, which ends at `ends`.
    Unshown {
        ends: i64,
    },
    Delay(i64),
}

/// What [`TrackTable::cut_delay`] gives for audio without priming once `stbl` is folded, read
/// off its `stts` and `stsc` runs alone. Decode times, so a `ctts` of a track of a sample an
/// entry is not read, and every sample the tables state, so not where the file's end cuts them.
/// [`EditCut::Unshown`] where the fold follows no edit. [`Unstated`] where the tables
/// state no sample, no time or, for a grouped track, no chunk that holds one, as a head rebuilt
/// without its tables states them.
// Cold path, once per track.
#[allow(clippy::disallowed_methods)]
pub(crate) fn split_delay_of(stbl: &Stbl<'_>) -> Result<EditCut, Unstated> {
    let audio = stbl.kind == TrackKind::Audio && !stbl.primed;
    let Some(list) = stbl.edits.as_ref().filter(|_| audio) else { return Ok(EditCut::Unedited) };
    let be32 = |body: &[u8], at: usize| {
        let word = body.get(at..at + 4).ok_or(Unstated)?;
        Ok(u32::from_be_bytes([word[0], word[1], word[2], word[3]]))
    };
    let (mut entries, chunks) = (be32(stbl.sizes, 8)?, be32(stbl.offsets, 4)?);
    let (rows, stated) = stts_rows(stbl.stts).map_err(|_| Unstated)?;
    let map = stsc_rows(stbl.stsc).ok();
    let map = map.and_then(|rows| build_stsc_runs(rows, chunks as usize, stbl.group).ok());
    let map = map.filter(|map| map.mapped != 0);
    // a sparse head leaves the chunks out, which only a group is timed by
    if !stbl.group.is_none() && map.is_none() {
        return Err(Unstated);
    }
    let mapped = map.as_ref().map_or(u64::MAX, |map| map.mapped);
    entries = mapped.min(u64::from(entries)) as u32;
    if entries == 0 || stated == 0 {
        return Err(Unstated);
    }
    let times = build_time_runs(rows, u64::from(entries)).map_err(|_| Unstated)?;
    let (runs, splits) = match &map {
        Some(map) => (&*map.runs, &*map.splits),
        None => (&[][..], &[][..]),
    };
    let starts = Starts { times: &times, runs, splits, entries };
    let edits = &list.edits;
    if !starts.shown(edits) {
        return Ok(EditCut::Unshown { ends: dts_in(&times, entries) });
    }
    let split = match edits.first() {
        Some(first) if cuts(stbl.kind, stbl.primed, list) => starts.split(first.media),
        _ => None,
    };
    let away = map.as_ref().map_or(Vec::new(), |map| away_runs(map, &stbl.away, chunks as usize));
    let split = split.filter(|(entry, _)| away_at(&away, *entry).is_none());
    Ok(EditCut::Delay(delay_of(edits, split.map_or(Lead::Nothing, |(_, at)| Lead::Split(at)))))
}

/// The samples from the end of a video track [`pictures_end`] looks at. A picture is shown after
/// at most 16 decoded later, what the largest H.264 and H.265 picture buffers hold.
const REORDERED: usize = 32;

/// The media time the last shown picture of `stbl` ends at, off its last `stts` and `ctts` rows.
/// None where the `stts` times other than every sample.
pub(crate) fn pictures_end(stbl: &Stbl<'_>) -> Option<i64> {
    let (rows, stated) = stts_rows(stbl.stts).ok()?;
    if stated != stbl.count as u64 {
        return None;
    }
    let decoded = rows.iter().map(count_and_value).try_fold(0u64, |sum, (count, delta)| {
        sum.checked_add(u64::from(count).checked_mul(u64::from(delta))?)
    });
    let mut end = i64::try_from(decoded?).ok()?;
    let offsets = stbl.ctts.and_then(|body| {
        let count = u32::from_be_bytes(*body.get(4..)?.first_chunk()?) as usize;
        body[8..].as_chunks::<8>().0.get(..count)
    });
    let offsets = from_last(offsets.unwrap_or(&[])).chain(std::iter::repeat(0));
    let mut last = None;
    for (delta, offset) in from_last(rows).zip(offsets).take(REORDERED) {
        last = last.max(Some(end.saturating_add(i64::from(offset as i32))));
        end -= i64::from(delta);
    }
    last
}

fn count_and_value(row: &[u8; 8]) -> (u32, u32) {
    let word = |at: usize| u32::from_be_bytes([row[at], row[at + 1], row[at + 2], row[at + 3]]);
    (word(0), word(4))
}

/// The value of each sample `rows` run over, the last sample's first.
fn from_last(rows: &[[u8; 8]]) -> impl Iterator<Item = u32> + '_ {
    let runs = rows.iter().rev().map(count_and_value);
    runs.flat_map(|(count, value)| std::iter::repeat_n(value, count as usize))
}

#[cfg(test)]
fn cut_delay_of(stbl: &Stbl<'_>) -> Option<i64> {
    match split_delay_of(stbl) {
        Ok(EditCut::Delay(delay)) => Some(delay),
        _ => None,
    }
}

/// When a sample numbered `n` that the media presents at `m` is presented by `edits`, and
/// whether hidden, one a video edit decodes and does not show or priming behind an empty edit.
/// None for one left out.
fn presented(
    edits: &[Edit],
    needed: &[(u32, u32)],
    lead: Lead,
    n: u32,
    m: i64,
) -> Option<(i64, bool)> {
    let first = edits.first()?;
    let within = || {
        let behind = needed.partition_point(|r| r.1 < n);
        needed.get(behind).is_some_and(|r| r.0 <= n)
    };
    match edit::edit_of(edits, m) {
        Some(k) => Some((edits[k].start.saturating_add(m.saturating_sub(edits[k].media)), false)),
        None if within() => match lead {
            Lead::Each => Some((edit::split_stamp(edits, m), false)),
            _ => Some((edit::hidden_stamp(edits, m), lead != Lead::Up)),
        },
        None if m < first.media && lead.keeps(m) => {
            Some((first.start.saturating_add(m.saturating_sub(first.media)), lead.hides(m)))
        }
        None => None,
    }
}

/// A chunk as a walk enters it.
#[derive(Clone, Copy, Default)]
struct ChunkAt {
    chunk: u32,
    /// The number of its first sample.
    first: u32,
    /// The number of its first entry, a frame of grouped PCM.
    entry: u32,
    /// Its samples inside the file.
    count: u32,
    offset: u64,
    /// The next chunk of the track that may hold a sample.
    next: u32,
}

/// A place in one track's samples in the order the file stores them.
#[derive(Clone, Copy, Default)]
pub(crate) struct Head {
    /// The chunk by offset, and the sample in it.
    ord: u32,
    k: u32,
    at: ChunkAt,
    /// Where sample `k` lies.
    offset: u64,
    /// Past the last sample.
    done: bool,
    /// The leg it is in, and the last it enters.
    leg: u16,
    legs: u16,
    /// The chunk by offset the walk last left by its end, and where its last sample lies.
    left: Option<(u32, u64)>,
    /// Where the runs were last found, see [`upto`].
    run: u32,
    time: u32,
    cts: u32,
    sync: u32,
}

fn stts_rows(body: &[u8]) -> Result<(&[[u8; 8]], u64), BoxError> {
    let count_bytes = body.get(4..8).ok_or(BoxError::Truncated("stts entry_count"))?;
    let count = u32::from_be_bytes([count_bytes[0], count_bytes[1], count_bytes[2], count_bytes[3]])
        as usize;
    let data = &body[8..];
    let need = count.checked_mul(8).ok_or(BoxError::Truncated("stts sample_count"))?;
    if data.len() < need {
        return Err(BoxError::Truncated("stts sample_count"));
    }
    let rows = &data.as_chunks::<8>().0[..count];
    let mut stated = 0u64;
    for row in rows {
        stated += u64::from(u32::from_be_bytes([row[0], row[1], row[2], row[3]]));
    }
    Ok((rows, stated))
}

// Cold path, once per track.
#[allow(clippy::disallowed_methods)]
fn build_time_runs(rows: &[[u8; 8]], entries: u64) -> Result<Box<[TimeRun]>, Mp4Error> {
    let mut times: Vec<TimeRun> = Vec::with_capacity(rows.len().min(entries as usize));
    let (mut first, mut dts) = (0u64, 0u64);
    // the ticks given past those the table states, times never fall
    let mut ahead = 0u64;
    for row in rows {
        let run_count = u32::from_be_bytes([row[0], row[1], row[2], row[3]]);
        if run_count == 0 {
            continue;
        }
        if first >= entries {
            break;
        }
        let mut delta = u32::from_be_bytes([row[4], row[5], row[6], row[7]]);
        let count = u64::from(run_count).min(entries - first);
        if delta > NEGATIVE_DELTA {
            let back = u64::from(delta.wrapping_neg());
            (ahead, delta) = (ahead.saturating_add(count.saturating_mul(back + 1)), 1);
        } else if ahead > 0 {
            let less = (ahead / count).min(u64::from(delta.saturating_sub(1)));
            (ahead, delta) = (ahead - less * count, delta - less as u32);
        }
        times.push(TimeRun { first: first as u32, delta, dts });
        first += count;
        dts = count
            .checked_mul(u64::from(delta))
            .and_then(|span| dts.checked_add(span))
            .ok_or(Mp4Error::Inconsistent("cumulative dts overflow"))?;
    }
    // the last delta goes on past the samples stated
    let last = times.last().map_or(0, |run| u64::from(run.delta));
    let rest = last.checked_mul(entries.saturating_sub(first));
    rest.and_then(|rest| dts.checked_add(rest))
        .ok_or(Mp4Error::Inconsistent("cumulative dts overflow"))?;
    Ok(times.into_boxed_slice())
}

/// The ticks the `count` entries of a track last by the `stts` payload `body`, on the clock of its
/// tables. 0 for one that is cut short.
pub(crate) fn decoded_ticks(body: &[u8], count: usize) -> u64 {
    let Ok((rows, _)) = stts_rows(body) else { return 0 };
    let ends = u32::try_from(count).unwrap_or(u32::MAX);
    build_time_runs(rows, u64::from(ends)).map_or(i64::MAX, |times| dts_in(&times, ends)) as u64
}

pub(crate) fn stsc_rows(body: &[u8]) -> Result<&[[u8; 12]], BoxError> {
    let count_bytes = body.get(4..8).ok_or(BoxError::Truncated("stsc entry_count"))?;
    let count = u32::from_be_bytes([count_bytes[0], count_bytes[1], count_bytes[2], count_bytes[3]])
        as usize;
    let data = &body[8..];
    let need = count.checked_mul(12).ok_or(BoxError::Truncated("stsc first_chunk"))?;
    if data.len() < need {
        return Err(BoxError::Truncated("stsc first_chunk"));
    }
    Ok(&data.as_chunks::<12>().0[..count])
}

struct StscRuns {
    runs: Box<[ChunkRun]>,
    /// The runs ahead of the first row's, of the chunks before it.
    ahead: usize,
    splits: Box<[Split]>,
    mapped: u64,
    grouped: u64,
}

impl StscRuns {
    /// Ends the runs of `group` behind `entries` frames, one at least and fewer than are mapped, so
    /// that the chunk they end in splits by the frames it has.
    // Cold path, once per track.
    #[allow(clippy::disallowed_methods)]
    fn end_at(&mut self, entries: u64, chunk_count: usize, group: Group) {
        let at = self.runs.partition_point(|run| u64::from(run.first_entry) < entries) - 1;
        let (run, split) = (self.runs[at], self.splits[at]);
        let left = (entries - u64::from(run.first_entry)) as u32;
        let whole = left.checked_div(run.per_chunk).unwrap_or(0);
        let tail = group.whole(left - whole * run.per_chunk);
        let mut runs = self.runs[..at + usize::from(whole > 0)].to_vec();
        let mut splits = self.splits[..runs.len()].to_vec();
        let mut put = |first_chunk: u32, per_chunk: u32, first_entry: u32, first: u32| {
            if (first_chunk as usize) < chunk_count {
                runs.push(ChunkRun { first_chunk, per_chunk, first_entry });
                splits.push(group.split(first, per_chunk));
            }
        };
        let chunk = run.first_chunk + whole;
        let first = split.first + whole * split.samples;
        if tail > 0 {
            put(chunk, tail, run.first_entry + whole * run.per_chunk, first);
        }
        let end = first + group.samples(tail);
        put(chunk + u32::from(tail > 0), 0, entries as u32, end);
        (self.runs, self.splits) = (runs.into_boxed_slice(), splits.into_boxed_slice());
        (self.mapped, self.grouped) = (entries, u64::from(end));
    }
}

// Cold path, once per track.
#[allow(clippy::disallowed_methods)]
fn build_stsc_runs(
    rows: &[[u8; 12]],
    chunk_count: usize,
    group: Group,
) -> Result<StscRuns, Mp4Error> {
    if rows.is_empty() {
        return Err(Mp4Error::Inconsistent("empty stsc"));
    }
    let starts_at_first = u32::from_be_bytes([rows[0][0], rows[0][1], rows[0][2], rows[0][3]]) == 1;
    let cap = rows.len() + usize::from(!starts_at_first);
    let mut runs = Vec::with_capacity(cap);
    let mut splits = if group.is_none() { Vec::new() } else { Vec::with_capacity(cap) };
    if !starts_at_first {
        runs.push(ChunkRun { first_chunk: 0, per_chunk: 0, first_entry: 0 });
        if !group.is_none() {
            splits.push(group.split(0, 0));
        }
    }
    let (mut mapped, mut grouped) = (0u64, 0u64);
    for (idx, row) in rows.iter().enumerate() {
        let first_chunk = u32::from_be_bytes([row[0], row[1], row[2], row[3]]);
        // what is behind the last whole packet of a chunk decodes to nothing
        let samples_per_chunk = group.whole(u32::from_be_bytes([row[4], row[5], row[6], row[7]]));
        if first_chunk == 0 {
            return Err(Mp4Error::Inconsistent("stsc first_chunk == 0"));
        }
        let start = (first_chunk - 1) as usize;
        if start >= chunk_count {
            break; // it and those after it hold no chunk
        }
        let end = match rows.get(idx + 1) {
            Some(next) => {
                let next_chunk = u32::from_be_bytes([next[0], next[1], next[2], next[3]]);
                if next_chunk <= first_chunk {
                    return Err(Mp4Error::Inconsistent("stsc first_chunk not increasing"));
                }
                ((next_chunk - 1) as usize).min(chunk_count)
            }
            None => chunk_count,
        };
        let (first_entry, first_group) = (mapped, grouped);
        let chunks = (end - start) as u64;
        mapped = mapped.saturating_add(chunks * u64::from(samples_per_chunk));
        grouped = grouped.saturating_add(chunks * u64::from(group.samples(samples_per_chunk)));
        runs.push(ChunkRun {
            first_chunk: start as u32,
            per_chunk: samples_per_chunk,
            first_entry: first_entry.min(u64::from(u32::MAX)) as u32,
        });
        if !group.is_none() {
            let first = first_group.min(u64::from(u32::MAX)) as u32;
            splits.push(group.split(first, samples_per_chunk));
        }
    }
    Ok(StscRuns {
        runs: runs.into_boxed_slice(),
        ahead: usize::from(!starts_at_first),
        splits: splits.into_boxed_slice(),
        mapped,
        grouped,
    })
}

/// The runs of samples of one entry by the place `rows` gives each `stsc` row. Empty where `rows`
/// is.
// Cold path, once per track.
#[allow(clippy::disallowed_methods)]
fn entry_runs(stsc: &StscRuns, rows: &[u16]) -> Box<[(u32, u16)]> {
    let mut out: Vec<(u32, u16)> = Vec::new();
    for (at, (run, &entry)) in (stsc.ahead..).zip(stsc.runs.iter().skip(stsc.ahead).zip(rows)) {
        let first = stsc.splits.get(at).map_or(run.first_entry, |split| split.first);
        if run.per_chunk > 0 && out.last().is_none_or(|last| last.1 != entry) {
            out.push((first, entry));
        }
    }
    out.into_boxed_slice()
}

/// Chunks of a track that lie in another file.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Away {
    /// The first and past the last.
    chunks: (u32, u32),
    /// The entries they hold, the first and past the last.
    entries: (u64, u64),
}

/// The chunks of the `stsc` rows that `rows` says lie in another file, in runs apart.
// Cold path, once per track.
#[allow(clippy::disallowed_methods)]
fn away_runs(stsc: &StscRuns, rows: &[bool], chunk_count: usize) -> Vec<Away> {
    let mut out: Vec<Away> = Vec::new();
    let runs = (stsc.ahead..stsc.runs.len()).zip(rows).filter(|(_, away)| **away);
    for (at, _) in runs {
        let (run, next) = (stsc.runs[at], stsc.runs.get(at + 1));
        let end = next.map_or((chunk_count as u32, stsc.mapped), |next| {
            (next.first_chunk, u64::from(next.first_entry))
        });
        match out.last_mut().filter(|last| last.chunks.1 == run.first_chunk) {
            Some(last) => (last.chunks.1, last.entries.1) = end,
            None => out.push(Away {
                chunks: (run.first_chunk, end.0),
                entries: (u64::from(run.first_entry), end.1),
            }),
        }
    }
    out
}

/// The run of `away` that holds entry `entry`.
fn away_at(away: &[Away], entry: u32) -> Option<Away> {
    let entry = u64::from(entry);
    let run = away.partition_point(|run| run.entries.0 <= entry).checked_sub(1)?;
    (entry < away[run].entries.1).then_some(away[run])
}

/// The most samples a search by offset looks through for a shown one. The chunk it ends in is
/// taken for one that holds one.
const MAX_LOOKED: u32 = 1 << 16;

/// The most samples looked at for what the edits of a track show of them.
const MAX_SEEN: u32 = 1 << 20;

/// Makes the edits of `list` that show of `stbl` samples of another file alone empty ones, as
/// nothing of them is here. False with none changed, also where no other edit is left.
// Cold path, once per track with samples in another file.
#[allow(clippy::disallowed_methods)]
pub(crate) fn empty_away(
    stbl: &Stbl<'_>,
    list: &mut [ElstEntry],
    (media, movie): (u32, u32),
) -> Result<bool, Mp4Error> {
    let (rows, _) = stts_rows(stbl.stts)?;
    let (_, count, _) = Sizes::parse(stbl.sizes, stbl.stz2, stbl.size_stats)?;
    let chunks = Offsets::parse(stbl.offsets, stbl.co64)?.len();
    let stsc = build_stsc_runs(stsc_rows(stbl.stsc)?, chunks, stbl.group)?;
    let entries = stsc.mapped.min(count as u64).min(u64::from(u32::MAX));
    let away = away_runs(&stsc, &stbl.away, chunks);
    let times = build_time_runs(rows, entries)?;
    let offsets = match stbl.ctts {
        Some(body) => parse_offset_runs(body, entries)?,
        None => Box::default(),
    };
    let late = offsets.iter().map(|run| i64::from(run.offset));
    let (least, most) = (late.clone().min().unwrap_or(0), late.max().unwrap_or(0));
    let shown_at = |entry: u32| {
        let run = offsets.partition_point(|run| run.first <= entry).checked_sub(1);
        dts_in(&times, entry).saturating_add(run.map_or(0, |run| i64::from(offsets[run].offset)))
    };
    let below = |at: i64| bisect(entries as usize, |n| dts_in(&times, n as u32) < at) as u32;
    let mut left = MAX_SEEN;
    let mut gone = |edit: &ElstEntry| {
        let end = edit.media_time.saturating_add(edit::media_len(edit, media, movie));
        let from = below(edit.media_time.saturating_sub(most));
        // a caption is up from ahead of the edit
        let from = from.saturating_sub(u32::from(stbl.text));
        let to = below(end.saturating_sub(least));
        let (mut at, mut any) = (from, false);
        while at < to && left > 0 {
            left -= 1;
            let run = away_at(&away, at);
            let shown = match run {
                Some(run) if least == most => {
                    at = u64::from(to).min(run.entries.1) as u32;
                    any = true;
                    continue;
                }
                _ if least == most => true,
                _ => (edit.media_time..end).contains(&shown_at(at)),
            };
            if shown && run.is_none() {
                return false;
            }
            (at, any) = (at + 1, any || shown);
        }
        any && at >= to
    };
    let shows = |edit: &ElstEntry| edit.media_time >= 0 && edit.media_rate != 0;
    let gone: Vec<bool> = list.iter().map(|edit| shows(edit) && gone(edit)).collect();
    let rest = list.iter().zip(&gone).any(|(edit, gone)| shows(edit) && !gone);
    if !rest || !gone.contains(&true) {
        return Ok(false);
    }
    for (edit, _) in list.iter_mut().zip(gone).filter(|(_, gone)| *gone) {
        edit.media_time = -1;
    }
    Ok(true)
}

// Cold path, once per track.
#[allow(clippy::disallowed_methods)]
fn parse_offset_runs(body: &[u8], entries: u64) -> Result<Box<[OffsetRun]>, BoxError> {
    let head = body.get(..8).ok_or(BoxError::Truncated("ctts entry_count"))?;
    let version = head[0];
    let count = u32::from_be_bytes([head[4], head[5], head[6], head[7]]) as usize;
    let data = &body[8..];
    let need = count.checked_mul(8).ok_or(BoxError::Truncated("ctts sample_count"))?;
    if data.len() < need {
        return Err(BoxError::Truncated("ctts sample_count"));
    }
    if count > 0 && !matches!(version, 0 | 1) {
        return Err(BoxError::Malformed("unsupported ctts version"));
    }
    if entries == 0 {
        return Ok(Box::default());
    }
    let rows = &data.as_chunks::<8>().0[..count];
    let mut offsets = Vec::with_capacity(count.min(entries as usize));
    let mut first = 0u64;
    for row in rows {
        let run_count = u32::from_be_bytes([row[0], row[1], row[2], row[3]]);
        if run_count == 0 {
            continue;
        }
        if first >= entries {
            break;
        }
        let offset = i32::from_be_bytes([row[4], row[5], row[6], row[7]]);
        offsets.push(OffsetRun { first: first as u32, offset });
        first += u64::from(run_count);
    }
    if !offsets.is_empty() && first < entries {
        offsets.push(OffsetRun { first: first as u32, offset: 0 });
    }
    Ok(offsets.into_boxed_slice())
}

// Cold path, once per track.
#[allow(clippy::disallowed_methods)]
fn parse_sync_table(body: &[u8]) -> Result<Box<[u32]>, BoxError> {
    let count_bytes = body.get(4..8).ok_or(BoxError::Truncated("stss entry_count"))?;
    let count = u32::from_be_bytes([count_bytes[0], count_bytes[1], count_bytes[2], count_bytes[3]])
        as usize;
    let data = &body[8..];
    let need = count.checked_mul(4).ok_or(BoxError::Truncated("stss sample_number"))?;
    if data.len() < need {
        return Err(BoxError::Truncated("stss sample_number"));
    }
    let mut out = Vec::with_capacity(count);
    for chunk in &data.as_chunks::<4>().0[..count] {
        out.push(u32::from_be_bytes(*chunk));
    }
    if !out.is_sorted() {
        out.sort_unstable();
    }
    // some writers number from 0, a 0 ahead of a 1 names none
    if out.first() == Some(&0) && !out.contains(&1) {
        out.iter_mut().for_each(|number| *number = number.saturating_add(1));
    }
    Ok(out.into_boxed_slice())
}

/// `stts` deltas from here on are negative ones some writers state to take back a delay, or
/// damage, told apart where FFmpeg does.
const NEGATIVE_DELTA: u32 = u32::MAX - 480_000;

/// The most samples of a `rap ` group read, a group of more is left out.
const MAX_RAPS: usize = 1 << 20;

/// Joins the samples of `raps` to the sync samples `sync`, both numbered from 1, and gives those
/// that were none of them, ascending.
// Cold path, once per track.
#[allow(clippy::disallowed_methods)]
fn join_raps(sync: &mut Box<[u32]>, raps: RapGroup<'_>, samples: usize) -> Vec<u32> {
    let (mut open, mut next) = (Vec::new(), 1u64);
    for row in raps.rows {
        let count = u32::from_be_bytes([row[0], row[1], row[2], row[3]]);
        let entry = u32::from_be_bytes([row[4], row[5], row[6], row[7]]);
        let end = (next + u64::from(count)).min(samples as u64 + 1);
        if (1..=raps.entries).contains(&entry) {
            if open.len() as u64 + (end - next) > MAX_RAPS as u64 {
                return Vec::new();
            }
            open.extend(next as u32..end as u32);
        }
        next = end;
        if next > samples as u64 {
            break;
        }
    }
    join_open(sync, open)
}

/// Joins the samples `open` to the sync samples `sync` and gives those that were none of them.
// Cold path, once per track.
#[allow(clippy::disallowed_methods)]
fn join_open(sync: &mut Box<[u32]>, mut open: Vec<u32>) -> Vec<u32> {
    open.retain(|number| sync.binary_search(number).is_err());
    if !open.is_empty() {
        let mut all = Vec::with_capacity(sync.len() + open.len());
        all.extend_from_slice(sync);
        all.extend_from_slice(&open);
        all.sort_unstable();
        *sync = all.into_boxed_slice();
    }
    open
}

/// The starts of the chunks from `first` on.
fn chunk_starts(offsets: &Offsets, first: usize, out: &mut [u64]) {
    match offsets {
        Offsets::Narrow(table) => {
            for (slot, &start) in out.iter_mut().zip(&table[first..]) {
                *slot = u64::from(start);
            }
        }
        Offsets::Wide(table) => out.copy_from_slice(&table[first..first + out.len()]),
    }
}

/// The bytes of chunks of `per` samples each, the first of them sample `first`.
fn chunk_bytes(sizes: &Sizes, first: usize, per: usize, out: &mut [u64]) {
    match sizes {
        Sizes::Constant(size) => out.fill((per as u64).saturating_mul(u64::from(*size))),
        Sizes::Narrow(table) => sum_each(&table[first..first + out.len() * per], per, out),
        Sizes::Wide(table) => sum_each(&table[first..first + out.len() * per], per, out),
    }
}

fn sum_each<T: Copy + Into<u64>>(sizes: &[T], per: usize, out: &mut [u64]) {
    match per {
        1 => {
            for (slot, &size) in out.iter_mut().zip(sizes) {
                *slot = size.into();
            }
        }
        2 => {
            for (slot, pair) in out.iter_mut().zip(sizes.as_chunks::<2>().0) {
                *slot = pair[0].into() + pair[1].into();
            }
        }
        _ => {
            for (slot, chunk) in out.iter_mut().zip(sizes.chunks_exact(per)) {
                *slot = chunk.iter().map(|&size| size.into()).sum();
            }
        }
    }
}

/// Chunks read at once.
const CHUNK_BATCH: usize = 256;

struct ChunkCheck<'a> {
    track: u16,
    runs: &'a [ChunkRun],
    splits: &'a [Split],
    chunks: &'a Offsets,
    sizes: &'a Sizes,
    /// The samples both the sizes and the chunks state.
    entries: usize,
    /// The sizes state as many samples as the chunks.
    agree: bool,
    stats: SizeStats,
    /// The chunks left out for lying in another file.
    away: &'a [Away],
}

fn validate_chunks_fast(check: &ChunkCheck<'_>, limit: u64) -> Option<(u32, bool)> {
    let chunk_count = check.chunks.len() as u32;
    let (mut starts, mut bytes) = ([0u64; CHUNK_BATCH], [0u64; CHUNK_BATCH]);
    let (mut prev, mut ascends_all, mut ascends_live, mut live) = (0u64, true, true, 0u32);
    for (run_idx, run) in check.runs.iter().enumerate() {
        let end = check.runs.get(run_idx + 1).map_or(chunk_count, |next| next.first_chunk);
        let per = run.per_chunk as usize;
        let (mut chunk, mut entry) = (run.first_chunk as usize, run.first_entry as usize);
        while chunk < end as usize {
            let count = (end as usize - chunk).min(CHUNK_BATCH);
            let starts = &mut starts[..count];
            chunk_starts(check.chunks, chunk, starts);
            for &start in &*starts {
                ascends_all &= start >= prev;
                prev = start;
            }
            if per > 0 {
                let bytes = &mut bytes[..count];
                chunk_bytes(check.sizes, entry, per, bytes);
                let ends =
                    starts.iter().zip(&*bytes).map(|(&start, &len)| start.saturating_add(len));
                if ends.fold(false, |past, end| past | (end > limit)) {
                    return None;
                }
            }
            chunk += count;
            entry += count * per;
        }
        if per > 0 && end > run.first_chunk {
            (live, ascends_live) = (end, ascends_all);
        }
    }
    Some((live, ascends_live))
}

struct ValidatedChunks {
    cuts: Vec<(u32, u32)>,
    live: u32,
    inside: u64,
    ascends: bool,
    /// The file ends ahead of a sample stated in it.
    short: bool,
}

// Cold path, once per track.
#[allow(clippy::disallowed_methods)]
fn validate_chunks(check: &ChunkCheck<'_>, room: &mut Room) -> Result<ValidatedChunks, Mp4Error> {
    let fast_ok = check.splits.is_empty()
        && check.away.is_empty()
        && check.agree
        && usize::from(check.track) < MAX_TRACKS
        && check.stats.max <= Sample::MAX_SIZE
        && check.stats.total <= room.left();
    if fast_ok {
        let limit = room.end().min(Sample::MAX_OFFSET);
        if let Some((live, ascends)) = validate_chunks_fast(check, limit) {
            room.take(check.stats.total);
            return Ok(ValidatedChunks {
                cuts: Vec::new(),
                live,
                inside: check.entries as u64,
                ascends,
                short: false,
            });
        }
    }
    let chunk_count = check.chunks.len();
    let mut cuts: Vec<(u32, u32)> = Vec::new();
    let (mut live, mut inside, mut short) = (0u32, 0u64, false);
    for (run_idx, run) in check.runs.iter().enumerate() {
        let end = check.runs.get(run_idx + 1).map_or(chunk_count as u32, |next| next.first_chunk);
        let split = check.splits.get(run_idx);
        let samples = split.map_or(run.per_chunk, |split| split.samples);
        let away = check.away.partition_point(|away| away.chunks.0 <= run.first_chunk);
        let away = away.checked_sub(1).is_some_and(|at| run.first_chunk < check.away[at].chunks.1);
        for chunk in run.first_chunk..end {
            let into = u64::from(chunk - run.first_chunk);
            let entry = u64::from(run.first_entry) + into * u64::from(run.per_chunk);
            // the runs of a grouped track end where its entries do
            let (first, stated) = match split {
                Some(split) => (u64::from(split.first) + into * u64::from(samples), samples),
                None => {
                    let left = (check.entries as u64).saturating_sub(entry);
                    (entry, left.min(u64::from(samples)) as u32)
                }
            };
            if away {
                if samples > 0 {
                    cuts.push((chunk, 0));
                }
                if stated < samples {
                    return Ok(ended(check, cuts, (live, inside), short));
                }
                continue;
            }
            let offset = check.chunks.get(chunk);
            let kept = match check.sizes {
                Sizes::Constant(size) => {
                    // the last of a grouped chunk is short
                    let sizes = split.map_or((*size, *size), |split| (split.each, split.last));
                    even_kept(offset, stated, sizes, room)?
                }
                _ => listed_kept(offset, check.sizes, (entry as usize, stated), room)?,
            };
            if kept < samples {
                cuts.push((chunk, kept));
            }
            if kept > 0 {
                (live, inside) = (chunk + 1, first + u64::from(kept));
            }
            short |= kept < stated;
            if kept == stated && stated < samples {
                return Ok(ended(check, cuts, (live, inside), short));
            }
        }
    }
    Ok(ended(check, cuts, (live, inside), short))
}

fn ended(
    check: &ChunkCheck<'_>,
    cuts: Vec<(u32, u32)>,
    (live, inside): (u32, u64),
    short: bool,
) -> ValidatedChunks {
    let ascends = (1..live).all(|chunk| check.chunks.get(chunk - 1) <= check.chunks.get(chunk));
    ValidatedChunks { cuts, live, inside, ascends, short }
}

/// How many of `count` samples at `offset` lie inside the file, each of them of the first of
/// `sizes` and the last of the second, all charged to `room`. Not a sample at a time, a chunk may
/// state any number.
fn even_kept(
    offset: u64,
    count: u32,
    (each, last): (u32, u32),
    room: &mut Room,
) -> Result<u32, Mp4Error> {
    let Some(before) = count.checked_sub(1) else { return Ok(0) };
    let left = room.end().saturating_sub(offset);
    let all = u64::from(before) * u64::from(each) + u64::from(last);
    let (kept, octets) = match all <= left {
        true => (count, all),
        false => {
            let kept = (left / u64::from(each.max(1))).min(u64::from(before)) as u32;
            (kept, u64::from(kept) * u64::from(each))
        }
    };
    if kept == 0 {
        return Ok(0);
    }
    room.spend(octets)?;
    let (behind, size) = match kept == count {
        true => (all - u64::from(last), if count == 1 { last } else { each.max(last) }),
        false => (octets - u64::from(each), each),
    };
    let farthest = offset.checked_add(behind);
    let farthest = farthest.ok_or(Mp4Error::Inconsistent("chunk offset overflow"))?;
    Sample::new(0, farthest, size, 0, 0, true)?;
    Ok(kept)
}

/// [`even_kept`] of the `count` samples from `first` on that `sizes` lists.
fn listed_kept(
    mut offset: u64,
    sizes: &Sizes,
    (first, count): (usize, u32),
    room: &mut Room,
) -> Result<u32, Mp4Error> {
    for at in 0..count {
        let size = sizes.get((first + at as usize) as u32);
        if !room.admits(offset, size)? {
            return Ok(at);
        }
        Sample::new(0, offset, size, 0, 0, true)?;
        offset = offset
            .checked_add(u64::from(size))
            .ok_or(Mp4Error::Inconsistent("chunk offset overflow"))?;
    }
    Ok(count)
}

fn count_below(pts_start: i64, delta: i64, run_len: u32, bound: i64) -> u32 {
    if pts_start >= bound {
        return 0;
    }
    let diff = i128::from(bound) - i128::from(pts_start);
    let step = i128::from(delta);
    let needed = (diff + step - 1) / step;
    needed.min(i128::from(run_len)) as u32
}

/// The steps a sample of a track pays for that find what its edits show again.
const STEPS_EACH: u64 = 16;

/// Why the edits that go back end ahead of their list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ends {
    /// What they show again is more than the file bounds, see [`Left`].
    Spent,
    /// The chunks of a run share octets, no walk by offset passes them in turn.
    Shared,
}

/// The first and the last sample of a leg and the first and the last chunk by offset of them.
type Shown = ((u32, u32), (u32, u32));

/// The edits of a track that go back in media time as far as they are followed.
pub(crate) struct Again<'a> {
    kind: TrackKind,
    list: &'a EditList,
    /// The edits of `list.again` followed.
    looked: usize,
    /// The one of those each leg starts at, nothing for the first.
    froms: Vec<usize>,
    legs: Legs,
    /// The least and the most composition offset.
    late: (i64, i64),
    left: Left,
}

impl Again<'_> {
    /// The movie tick the run not followed yet starts at, None behind the last.
    pub(crate) fn next_at(&self) -> Option<u64> {
        self.list.again_at.get(self.looked).copied()
    }

    fn drop_leg(&mut self) {
        self.froms.pop();
        let Some(leg) = self.legs.legs.pop() else { return };
        self.legs.edits.truncate(leg.edits.0 as usize);
        self.legs.needed.truncate(leg.needed.0 as usize);
    }
}

/// What is left to show again of a track, at most [`MAX_SHARE`] times what it holds, beside what
/// is left of the file for all of them.
struct Left {
    octets: u64,
    samples: u64,
    steps: u64,
}

impl Left {
    const NONE: Left = Left { octets: u64::MAX, samples: u64::MAX, steps: u64::MAX };

    /// The octets are bounded by the track's own where the length of the file is not known.
    fn of(table: &TrackTable, room: &Room) -> Left {
        let total = u64::from(table.total);
        let octets = match (room.end(), table.total.checked_sub(1)) {
            (u64::MAX, Some(last)) => table.octets_of((0, last)).saturating_mul(MAX_SHARE),
            _ => u64::MAX,
        };
        Left {
            octets,
            samples: u64::from(SHOWN_WITHIN) + total * MAX_SHARE,
            steps: u64::from(SHOWN_WITHIN) + total * STEPS_EACH,
        }
    }

    fn step(&mut self, steps: u32) -> Result<(), Ends> {
        self.steps = self.steps.checked_sub(steps.into()).ok_or(Ends::Spent)?;
        Ok(())
    }

    fn show(
        &mut self,
        table: &TrackTable,
        (from, to): (u32, u32),
        room: &mut Room,
    ) -> Result<(), Ends> {
        let samples = self.samples.checked_sub(u64::from(to - from) + 1).ok_or(Ends::Spent)?;
        let octets = table.octets_of((from, to));
        let own = self.octets.checked_sub(octets).ok_or(Ends::Spent)?;
        room.spend(octets).map_err(|_| Ends::Spent)?;
        (self.samples, self.octets) = (samples, own);
        Ok(())
    }
}

/// Puts `ranges` in order, those that meet as one.
fn join_ranges(ranges: &mut Vec<(u32, u32)>) {
    ranges.sort_unstable();
    ranges.dedup_by(|next, last| {
        let meets = next.0 <= last.1.saturating_add(1);
        if meets {
            last.1 = last.1.max(next.1);
        }
        meets
    });
}

impl TrackTable {
    /// The tables of `s` for track `track`, the samples past the end `room` knows left out and
    /// every one inside it charged. False when the edit list presents no sample.
    // Cold path, once per track.
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn fold(
        track: u16,
        s: &Stbl<'_>,
        room: &mut Room,
    ) -> Result<(TrackTable, bool), Mp4Error> {
        let (stts_slice, stated) = stts_rows(s.stts)?;
        let (sizes, entries, stats) = Sizes::parse(s.sizes, s.stz2, s.size_stats)?;
        let stsc_slice = stsc_rows(s.stsc)?;
        let chunks = Offsets::parse(s.offsets, s.co64)?;
        let offsets = match s.ctts {
            Some(body) => parse_offset_runs(body, entries as u64)?,
            None => Box::default(),
        };
        let mut sync = s.stss.map(parse_sync_table).transpose()?;
        let mut open = match (&mut sync, s.raps) {
            (Some(sync), Some(raps)) => join_raps(sync, raps, entries),
            _ => Vec::new(),
        };
        if let (Some(sync), Some(stps)) = (&mut sync, s.stps) {
            let partial = join_open(sync, parse_sync_table(stps)?.into_vec());
            open.extend(partial);
            open.sort_unstable();
        }
        // an empty table says that none is, as no sound a decoder is told of is
        sync = sync.filter(|sync| !sync.is_empty() || s.kind != TrackKind::Audio);
        let group = s.group;
        if entries == 0 {
            return Ok((TrackTable::default(), true));
        }
        if group.is_none() && entries > MAX_SAMPLES {
            return Err(Mp4Error::TooManySamples { limit: MAX_SAMPLES });
        }
        let chunk_count = chunks.len();
        if chunk_count == 0 {
            return Err(Mp4Error::Inconsistent("no chunk offsets"));
        }
        let mut stsc = build_stsc_runs(stsc_slice, chunk_count, group)?;
        // A time or a place for fewer samples than the sizes state is what a cut or repaired file
        // holds. The last delta goes on, a sample without a chunk is left out.
        if stated == 0 {
            return Err(Mp4Error::Inconsistent("stts describes no sample"));
        }
        let agree = stsc.mapped == entries as u64;
        let entries = stsc.mapped.min(entries as u64) as usize;
        if entries == 0 {
            return Err(Mp4Error::Inconsistent("no chunk holds a sample"));
        }
        // read by the rows of the `stsc`, which the runs are not once they end early
        let entry_runs = entry_runs(&stsc, &s.entry_rows);
        let away = away_runs(&stsc, &s.away, chunk_count);
        if !group.is_none() && stsc.mapped > entries as u64 {
            stsc.end_at(entries as u64, chunk_count, group);
        }
        let StscRuns { runs, splits, grouped, .. } = stsc;
        let check = ChunkCheck {
            track,
            runs: &runs,
            splits: &splits,
            chunks: &chunks,
            sizes: &sizes,
            entries,
            agree,
            stats,
            away: &away,
        };
        let ValidatedChunks { mut cuts, live, inside, ascends, short } =
            validate_chunks(&check, room)?;
        // The chunks past the last one inside the file are left out as one. With no other
        // cut than of that last chunk, the samples inside are the numbers below `inside`.
        cuts.retain(|cut| cut.0 < live);
        let prefix = cuts.iter().all(|cut| cut.0 + 1 == live);
        let stated_samples = if group.is_none() { entries as u64 } else { grouped };
        let total = if prefix { inside } else { stated_samples }.min(u64::from(u32::MAX)) as u32;
        let times = build_time_runs(stts_slice, entries as u64)?;
        let mut table = TrackTable {
            chunks,
            by_offset: None,
            runs,
            splits,
            sizes,
            times,
            offsets,
            sync,
            open: Box::default(),
            entries: entry_runs,
            cuts: cuts.into_boxed_slice(),
            live,
            edits: Edits::None,
            total,
            prefix,
            has_zero: stats.has_zero,
            past_end: short,
        };
        // The edits go by the track's order, read before the chunks are put in the file's.
        let presented = match &s.edits {
            Some(list) if !table.first().done => {
                let entries = u32::try_from(entries).unwrap_or(u32::MAX);
                table.follow(track, (s.kind, s.primed, s.text), list, entries, &open)
            }
            _ => true,
        };
        table.open = open.into_boxed_slice();
        // a search by offset must not end at a chunk that is not here
        if !ascends || away.first().is_some_and(|away| away.chunks.0 < live) {
            let chunks_ref = &table.chunks;
            // only the chunks with a sample inside the file
            let mut hint = 0;
            let holds = |c: &u32| table.chunk(*c, &mut hint).is_some_and(|at| at.count > 0);
            let mut by: Vec<(u64, u32)> =
                (0..live).filter(holds).map(|chunk| (chunks_ref.get(chunk), chunk)).collect();
            by.sort_unstable();
            table.by_offset = Some(by.into_iter().map(|(_, chunk)| chunk).collect());
        }
        Ok((table, presented))
    }

    /// Leaves out each chunk whose samples share octets with those of one of a lower number, as a
    /// track that shows media again names it, so the samples kept rise in the file. A sample
    /// whose size runs over the chunks numbered behind its own is the one that is wrong, where they
    /// hold more samples than its chunk loses with it.
    // Cold path, once per track of a movie whose samples overlap.
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn unshare(&mut self) {
        // what an edit leaves out shares with none
        let mut end = 0u64;
        let apart = TrackIter::new(self, 0).filter(|(_, s)| s.size() != 0).all(|(_, s)| {
            let clear = s.offset() >= end;
            end = s.offset().saturating_add(u64::from(s.size()));
            clear
        });
        if apart {
            return;
        }
        // no size is taken for wrong where that costs more samples than it saves
        let (plain, sized) = (self.shared(false), self.shared(true));
        let mut cuts = if sized.1 < plain.1 { sized.0 } else { plain.0 };
        cuts.sort_unstable();
        let again = |chunk: u32| cuts.binary_search_by_key(&chunk, |cut| cut.0).is_ok();
        let cut: Vec<(u32, u32)> = self.cuts.iter().copied().filter(|cut| !again(cut.0)).collect();
        cuts.extend(cut);
        cuts.sort_unstable();
        (self.cuts, self.prefix) = (cuts.into_boxed_slice(), false);
        // a search by offset must not end at one left out, so those kept are listed
        let mut hint = 0;
        let holds = |chunk: &u32| self.chunk(*chunk, &mut hint).is_some_and(|at| at.count > 0);
        let by = (0..self.ords() as u32).map(|ord| self.chunk_of(ord)).filter(holds).collect();
        self.by_offset = Some(by);
    }

    /// The chunks that share octets with one of a lower number and how many samples of each are
    /// kept, with how many are lost in all. With `sizes` a sample may be cut in their place.
    // Cold path, see [`Self::unshare`].
    #[allow(clippy::disallowed_methods)]
    fn shared(&self, sizes: bool) -> (Vec<(u32, u32)>, u64) {
        let (mut cuts, mut lost) = (Vec::new(), 0u64);
        let mut hint = 0;
        // the chunk whose samples hold the octets up to `covered`, and the one due behind it
        let (mut covered, mut holder, mut next) = (0u64, ChunkAt::default(), 0u32);
        // the chunks due in it one behind the other, how many samples they hold and where they end.
        // One of another number has a wrong offset, it says nothing of the sizes.
        let (mut within, mut inside, mut behind) = (Vec::<u32>::new(), 0u32, 0u64);
        // the sample of the holder that runs over the first of those
        let mut over = None;
        for ord in 0..self.ords() as u32 {
            let Some(at) = self.chunk(self.chunk_of(ord), &mut hint) else { continue };
            let octets = match self.split(hint) {
                None => self.sizes.sum_range(at.first as usize, at.count as usize),
                Some(split) => split.octets(at.count),
            };
            let due = at.chunk == next;
            next = if due { at.next } else { next };
            if octets == 0 {
                continue;
            }
            let end = at.offset.saturating_add(octets);
            if at.offset >= covered || at.chunk < holder.chunk {
                if at.offset < covered {
                    cuts.push((holder.chunk, 0));
                    lost += u64::from(holder.count);
                }
                cuts.extend(within.drain(..).map(|chunk| (chunk, 0)));
                lost += u64::from(inside);
                (covered, holder, next) = (end, at, at.next);
                (inside, behind) = (0, 0);
                continue;
            }
            if !(sizes && due) || at.offset < behind {
                cuts.push((at.chunk, 0));
                lost += u64::from(at.count);
                continue;
            }
            if within.is_empty() {
                over = self.runs_over(&holder, (at.offset, end));
            }
            within.push(at.chunk);
            (inside, behind) = (inside.saturating_add(at.count), end);
            if let Some(whole) = over.filter(|whole| inside > holder.count - whole) {
                cuts.push((holder.chunk, whole));
                lost += u64::from(holder.count - whole);
                within.clear();
                (covered, holder, inside, behind) = (end, at, 0, 0);
            }
        }
        cuts.extend(within.into_iter().map(|chunk| (chunk, 0)));
        (cuts, lost + u64::from(inside))
    }

    /// The sample of chunk `at` that starts ahead of `octets` and ends no earlier, by its place in
    /// the chunk. None in PCM, whose frames state no size each.
    fn runs_over(&self, at: &ChunkAt, octets: (u64, u64)) -> Option<u32> {
        let mut hint = 0;
        upto(self.runs.len(), |i| self.runs[i].first_chunk, at.chunk, &mut hint);
        if self.split(hint).is_some() {
            return None;
        }
        let mut start = at.offset;
        for place in 0..at.count {
            let end = start.saturating_add(u64::from(self.sizes.get(at.first + place)));
            if end > octets.0 {
                return (start < octets.0 && end >= octets.1).then_some(place);
            }
            start = end;
        }
        None
    }

    /// Takes the edit list `list` as [`edit::apply`] does. False when it presents no sample,
    /// the times then move back by its first media time.
    // Cold path, once per track.
    #[allow(clippy::disallowed_methods)]
    fn follow(
        &mut self,
        track: u16,
        (kind, primed, text): (TrackKind, bool, bool),
        list: &EditList,
        entries: u32,
        open: &[u32],
    ) -> bool {
        let edits = &list.edits;
        let first_media = edits.first().map(|e| e.media);
        let priming = kind == TrackKind::Audio && primed;
        let cut = cuts(kind, primed, list);
        let late = priming && edits.first().is_some_and(|first| first.start != 0);
        let splits = cut || late;
        // times that rise with the entries give the split off the runs, else the walk does
        let by_runs = self.prefix && (self.grouped() || self.offsets.is_empty());
        let walk_split = splits && !by_runs;
        let mut shown = vec![(u32::MAX, 0u32); edits.len()];
        // the samples an edit or the priming keeps, the first, the last and how many
        let mut kept = (u32::MAX, 0u32, 0u32);
        // the last sample before the first edit and its time, and whether one starts at it
        let (mut before, mut at_edit) = (None::<(u32, i64)>, false);
        let mut see = |n: u32, m: i64| {
            let k = edit::edit_of(edits, m);
            if let Some(k) = k {
                let (first, last) = &mut shown[k];
                (*first, *last) = ((*first).min(n), (*last).max(n));
            }
            let early = first_media.is_some_and(|f| m < f);
            if k.is_some() || (priming && early) {
                kept = (kept.0.min(n), kept.1.max(n), kept.2 + 1);
            }
            if walk_split && early && before.is_none_or(|(_, last)| m > last) {
                before = Some((n, m));
            }
            at_edit |= first_media == Some(m);
        };
        // With every sample in the file and one an entry, the times are read off the runs.
        let direct = !self.grouped() && self.prefix && !(splits && !self.offsets.is_empty());
        if direct && self.offsets.is_empty() {
            self.follow_monotone(edits, priming, &mut shown, &mut kept);
        } else if direct {
            self.follow_ctts(edits, priming, &mut shown, &mut kept);
        } else {
            let mut h = self.first();
            while let Some((id, s)) = self.kept(track, &mut h) {
                see(id.n, s.pts());
                self.step(&mut h);
            }
        }
        let up = if text { self.up_at(edits) } else { Vec::new() };
        for (n, _) in &up {
            kept = (kept.0.min(*n), kept.1.max(*n), kept.2 + 1);
        }
        if up.is_empty() && shown.iter().all(|r| r.0 == u32::MAX) {
            self.edits = Edits::Shift(list.first_media());
            return false;
        }
        let split = match edits.first() {
            Some(first) if splits && by_runs => self.starts(entries).split(first.media),
            // one that ends ahead of the edit is not split by it, the rest of it is not here
            _ if walk_split => before.filter(|&(n, at)| {
                let ends = at.saturating_add(self.lasts(n).unwrap_or(0));
                !at_edit && first_media.is_some_and(|media| ends > media)
            }),
            _ => None,
        };
        // a direct track's split sample is its entry, kept with those that start with it
        if let Some((last, at)) = split.filter(|_| direct && cut) {
            let from = bisect(self.total as usize, |sample| self.dts_at(sample as u32) < at) as u32;
            kept = (kept.0.min(from), kept.1.max(last), kept.2 + (last - from + 1));
        }
        let lead = match split {
            _ if late => {
                let at_edit = first_media.unwrap_or(0);
                Lead::Late(split.map_or(at_edit, |(_, at)| at))
            }
            _ if priming => Lead::Priming,
            _ if text => Lead::Up,
            Some((_, at)) => Lead::Split(at),
            None => Lead::Nothing,
        };
        let mut needed = up;
        if kind == TrackKind::Video {
            let mut firsts: Vec<(u32, u32, Edit)> = (shown.iter().zip(edits))
                .filter(|(range, _)| range.0 != u32::MAX)
                .map(|(range, edit)| (range.0, range.1, *edit))
                .collect();
            firsts.sort_unstable_by_key(|&(first, last, edit)| (first, last, edit.media));
            match direct {
                true => {
                    needed.extend(firsts.iter().map(|&(first, last, edit)| {
                        (self.key_of(first, edit, open, entries), last)
                    }))
                }
                false => {
                    let mut h = self.first();
                    let (mut key, mut at) = (h.at.first + h.k, 0usize);
                    let (mut before, mut key_pts) = (key, i64::MIN);
                    while let Some((id, s)) = self.kept(track, &mut h) {
                        if at == firsts.len() {
                            break;
                        }
                        if s.sync() {
                            (before, key, key_pts) = (key, id.n, s.pts());
                        }
                        while firsts.get(at).is_some_and(|f| f.0 == id.n) {
                            let back = self.leads((key, key_pts), firsts[at].2, open, entries);
                            needed.push((if back { before } else { key }, firsts[at].1));
                            at += 1;
                        }
                        self.step(&mut h);
                    }
                }
            }
            join_ranges(&mut needed);
        }
        // samples of several entries are counted by the walk, but for one the edit splits
        let counted = direct || (self.grouped() && self.prefix && split.is_none());
        // Video keeps what its edits decode, another track what they or the priming show.
        let run = match kind {
            TrackKind::Video => needed.len() == 1,
            _ => kept.2 == kept.1 - kept.0 + 1,
        };
        // the samples a walk finds the edit to split by start ahead of those it keeps
        let within = match (kind, needed.first().zip(needed.last())) {
            (TrackKind::Video, Some((first, last))) => (first.0, last.1),
            _ if split.is_some() && !direct => (0, kept.1),
            _ => (kept.0, kept.1),
        };
        self.edits = Edits::Followed {
            edits: edits.clone().into_boxed_slice(),
            needed: needed.into_boxed_slice(),
            lead,
            within,
            whole: run && counted,
        };
        true
    }

    /// When the media presents sample `n` of a track of a sample an entry.
    fn shown_at(&self, n: u32) -> i64 {
        self.dts_at(n).saturating_add(i64::from(self.cts(n, &mut 0)))
    }

    /// Whether `edit` shows pictures that lead the open point `key` presented at `pts`. They refer
    /// to what is before it. One the `rap ` group names, `open`, or one a picture decoded after it
    /// is shown ahead of.
    fn leads(&self, (key, pts): (u32, i64), edit: Edit, open: &[u32], entries: u32) -> bool {
        let end = edit.media.saturating_add(edit.len).min(pts);
        let mut behind =
            key.saturating_add(1)..entries.min(key.saturating_add(REORDERED as u32 + 1));
        let led = |n| !self.is_sync(n, &mut 0) && (edit.media..end).contains(&self.shown_at(n));
        pts > edit.media && (open.binary_search(&(key + 1)).is_ok() || behind.any(led))
    }

    /// The captions up or the sound on where one of `edits` starts and shown by none of them, each
    /// as a range of its own.
    // Cold path, once per run of edits.
    #[allow(clippy::disallowed_methods)]
    fn up_at(&self, edits: &[Edit]) -> Vec<(u32, u32)> {
        let late = match &*self.offsets {
            [] => 0,
            [run] => i64::from(run.offset),
            _ => return Vec::new(),
        };
        let decoded = |n: u32| self.entries_of(n).map_or(i64::MAX, |(entry, _)| self.dts_at(entry));
        let mut up: Vec<(u32, u32)> = Vec::new();
        for edit in edits {
            let media = edit.media.saturating_sub(late);
            let behind = bisect(self.total as usize, |n| decoded(n as u32) < media) as u32;
            let Some(n) = behind.checked_sub(1) else { continue };
            let at = decoded(n);
            let on = at.saturating_add(self.lasts(n).unwrap_or(0)) > media && self.inside(n);
            if on
                && edit::edit_of(edits, at.saturating_add(late)).is_none()
                && up.last() != Some(&(n, n))
            {
                up.push((n, n));
            }
        }
        up
    }

    /// Whether edits that go back show it again.
    #[inline]
    pub(crate) fn steps_back(&self) -> bool {
        matches!(self.edits, Edits::Legs(_))
    }

    /// When the edit starts that splits the sound `id` behind a step back, which is stamped ahead
    /// of it, and when the next one does where its split sound is kept too. Both are of use to PCM
    /// alone, a decoder cuts by the stamps.
    #[cold]
    pub(crate) fn heard(&self, id: SampleId) -> (Option<i64>, Option<i64>) {
        let Edits::Legs(legs) = &self.edits else { return (None, None) };
        let (at, again) = (usize::from(id.leg()), id.leg() > 0);
        let (Some(leg), Lead::Each) = (legs.legs.get(at), legs.again) else { return (None, None) };
        let Some((entry, _)) = self.entries_of(id.n) else { return (None, None) };
        let media = self.dts_at(entry).saturating_add(i64::from(self.cts(id.n, &mut 0)));
        let edits = legs.edits(leg);
        let behind = edits.partition_point(|edit| edit.media <= media);
        let needed = |range: &(u32, u32)| range.0 <= id.n && id.n <= range.1;
        let split = again && legs.needed(leg).iter().any(needed);
        let next = match edits.get(behind + usize::from(split)) {
            // the first run drops what its later edits split
            Some(next) => again.then_some(next.start),
            None => {
                let leg = legs.legs.get(at + 1);
                leg.and_then(|leg| legs.edits(leg).first()).map(|next| next.start)
            }
        };
        (edits.get(behind).filter(|_| split).map(|edit| edit.start), next)
    }

    /// The sample `edit` decodes from to show sample `first`, the sync sample at or before it or
    /// the track's first sample without one.
    fn key_of(&self, first: u32, edit: Edit, open: &[u32], entries: u32) -> u32 {
        let Some(sync) = &self.sync else { return first };
        let upto = sync.partition_point(|&number| number <= first + 1);
        // one left out is none to start at
        let here = |upto: usize| {
            let held = |&index: &usize| self.prefix || self.inside(sync[index].saturating_sub(1));
            (0..upto).rev().find(held)
        };
        let Some(index) = here(upto) else { return 0 };
        let key = sync[index].saturating_sub(1);
        let led = index > 0 && self.leads((key, self.shown_at(key)), edit, open, entries);
        let before = if led { here(index) } else { Some(index) };
        before.map_or(0, |index| sync[index].saturating_sub(1))
    }

    /// What the edits of `list` that go back in media time are followed by, None where none is.
    // Cold path, once per track with such an edit.
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn again<'a>(
        &self,
        kind: TrackKind,
        list: &'a EditList,
        room: &Room,
    ) -> Option<Again<'a>> {
        let Edits::Followed { edits, needed, lead, within, .. } = &self.edits else { return None };
        if list.again.is_empty() || (kind == TrackKind::Video && self.grouped()) {
            return None;
        }
        let mut left = Left::of(self, room);
        let ords = self.ords_of(*within, &mut left);
        let first = Leg {
            edits: (0, edits.len() as u32),
            needed: (0, needed.len() as u32),
            samples: *within,
            ords: ords.unwrap_or((0, u32::MAX)),
        };
        let late = match (self.grouped(), &self.offsets[..]) {
            (true, _) | (_, []) => (0, 0),
            (false, runs) => runs.iter().fold((0, 0), |(least, most): (i64, i64), run| {
                (least.min(run.offset.into()), most.max(run.offset.into()))
            }),
        };
        let again = match (kind, lead) {
            (TrackKind::Audio, _) => Lead::Each,
            (_, Lead::Up) => Lead::Up,
            _ => Lead::Nothing,
        };
        Some(Again {
            kind,
            list,
            looked: 0,
            froms: vec![0],
            legs: Legs {
                edits: edits.to_vec(),
                needed: needed.to_vec(),
                legs: vec![first],
                lead: *lead,
                again,
            },
            late,
            left,
        })
    }

    /// Follows the run `again` is at, charged to `room`. One without a sample makes no leg.
    // Cold path, once per leg.
    pub(crate) fn follow_run(&self, again: &mut Again<'_>, room: &mut Room) -> Result<(), Ends> {
        let rest = &again.list.again[again.looked..];
        let Some(run) = edit::runs(rest).next() else { return Ok(()) };
        self.show_run(again, run, room)?;
        again.looked += run.len();
        Ok(())
    }

    /// Puts the leg of `run`, which starts at the edit `again` is at, behind the others.
    fn show_run(&self, again: &mut Again<'_>, run: &[Edit], room: &mut Room) -> Result<(), Ends> {
        let legs = &mut again.legs;
        let (from_edit, from_needed) = (legs.edits.len() as u32, legs.needed.len() as u32);
        let how = (again.kind, legs.again, again.late);
        let shown = self.shown_again(how, run, &mut again.left, room, &mut legs.needed);
        let (samples, ords) = match shown {
            Ok(Some(shown)) => shown,
            Ok(None) => return Ok(()),
            Err(ends) => {
                legs.needed.truncate(from_needed as usize);
                return Err(ends);
            }
        };
        legs.edits.extend_from_slice(run);
        legs.legs.push(Leg {
            edits: (from_edit, legs.edits.len() as u32),
            needed: (from_needed, legs.needed.len() as u32),
            samples,
            ords,
        });
        again.froms.push(again.looked);
        Ok(())
    }

    /// Plays the legs `again` followed as far as the movie tick `end`. Gives the tick they end at
    /// where that is not the end of the list.
    // Cold path, once per track with edits that go back.
    pub(crate) fn play_again(
        &mut self,
        mut again: Again<'_>,
        end: u64,
        scales: (u32, u32),
    ) -> Option<u64> {
        let (list, looked) = (again.list, again.looked);
        let starts = &list.again_at;
        while again.froms.len() > 1 && again.froms.last().is_some_and(|from| starts[*from] >= end) {
            again.drop_leg();
        }
        let last = again.froms.last().filter(|_| again.froms.len() > 1).copied();
        if let Some((from, run)) =
            last.and_then(|from| Some((from, edit::runs(&list.again[from..]).next()?)))
        {
            let cut = edit::until((run, &starts[from..]), end, scales);
            if cut != run {
                again.drop_leg();
                (again.looked, again.left) = (from, Left::NONE);
                // less than what was followed before
                let _ = self.show_run(&mut again, &cut, &mut Room::default());
            }
        }
        if again.legs.legs.len() > 1 {
            self.edits = Edits::Legs(again.legs);
        }
        let stopped = starts.get(looked).copied();
        // the list goes on past `end`, an open one with no length stated wherever that is
        let open = list.shown_end == 0 && list.again.last().is_some_and(|e| e.len == i64::MAX);
        let past = list.shown_end > end || open;
        let ended =
            (end != u64::MAX && past).then(|| end.max(starts.first().copied().unwrap_or(0)));
        stopped.into_iter().chain(ended).min()
    }

    /// The samples from the first to the last the edits `run` show or decode and the chunks that
    /// hold them, what is kept outside of them behind the other `needed`. None inside where they
    /// show none.
    // Cold path, once per leg.
    #[allow(clippy::disallowed_methods)]
    fn shown_again(
        &self,
        (kind, lead, late): (TrackKind, Lead, (i64, i64)),
        run: &[Edit],
        left: &mut Left,
        room: &mut Room,
        needed: &mut Vec<(u32, u32)>,
    ) -> Result<Option<Shown>, Ends> {
        let mut ranges = Vec::new();
        let mut up = if lead == Lead::Nothing { Vec::new() } else { self.up_at(run) };
        ranges.extend_from_slice(&up);
        for edit in run {
            let Some((first, last)) = self.shown_by(*edit, late, left)? else { continue };
            let from = match kind {
                TrackKind::Video => self.key_of(first, *edit, &self.open, self.total),
                _ => first,
            };
            ranges.push((from, last));
        }
        join_ranges(&mut ranges);
        let (Some(first), Some(last)) = (ranges.first(), ranges.last()) else { return Ok(None) };
        let samples = (first.0, last.1);
        let ords = self.ords_of(samples, left)?;
        left.show(self, samples, room)?;
        if !self.apart(samples, ords) {
            return Err(Ends::Shared);
        }
        if kind == TrackKind::Video {
            needed.append(&mut ranges);
        }
        needed.append(&mut up);
        Ok(Some((samples, ords)))
    }

    /// The first and the last sample `edit` shows, composition offsets within `late`. None
    /// for none.
    fn shown_by(
        &self,
        edit: Edit,
        (least, most): (i64, i64),
        left: &mut Left,
    ) -> Result<Option<(u32, u32)>, Ends> {
        let end = edit.media.saturating_add(edit.len);
        let decoded =
            |n: usize| self.entries_of(n as u32).map_or(i64::MAX, |(entry, _)| self.dts_at(entry));
        let below = |at: i64| bisect(self.total as usize, |n| decoded(n) < at) as u32;
        let (from, to) = (below(edit.media.saturating_sub(most)), below(end.saturating_sub(least)));
        if least == most && self.prefix {
            return Ok((from < to).then(|| (from, to - 1)));
        }
        left.step(to.saturating_sub(from))?;
        let shown = |n: &u32| {
            (edit.media..end).contains(&self.shown_at(*n)) && (self.prefix || self.inside(*n))
        };
        Ok((from..to).find(shown).zip((from..to).rev().find(shown)))
    }

    /// The chunk of sample `n` by the tables and how many are ahead of it there.
    fn chunk_with(&self, n: u32) -> Option<(u32, u32)> {
        let run = bisect(self.runs.len(), |run| self.first_of(run) <= n).checked_sub(1)?;
        let (into, each) = (n - self.first_of(run), self.samples_of(run));
        Some((self.runs[run].first_chunk.saturating_add(into.checked_div(each)?), into % each))
    }

    /// Whether the end of the file or another sample of its octets leaves sample `n` in.
    fn inside(&self, n: u32) -> bool {
        let chunk = self.chunk_with(n).and_then(|(chunk, _)| self.chunk(chunk, &mut 0));
        chunk.is_some_and(|at| n - at.first < at.count)
    }

    /// The first and the last chunk by offset that holds one of `samples`.
    fn ords_of(&self, (from, to): (u32, u32), left: &mut Left) -> Result<(u32, u32), Ends> {
        let of = |n: u32| self.chunk_with(n).ok_or(Ends::Shared);
        let ((first, into), (last, _)) = (of(from)?, of(to)?);
        // the walk sums the sizes before the first
        left.step(into)?;
        let Some(by) = &self.by_offset else {
            left.step(last.saturating_sub(first))?;
            return Ok((first, last));
        };
        left.step(by.len() as u32)?;
        let mut held = (0u32..).zip(&**by).filter(|(_, chunk)| (first..=last).contains(chunk));
        let least = held.next().ok_or(Ends::Shared)?.0;
        Ok((least, held.last().map_or(least, |most| most.0)))
    }

    /// Whether the chunks from `ords.0` to `ords.1` that hold one of `samples` share no octets.
    fn apart(&self, samples: (u32, u32), ords: (u32, u32)) -> bool {
        let (mut end, mut hint) = (0u64, 0u32);
        (ords.0..=ords.1).all(|ord| {
            let Some(at) = self.chunk(self.chunk_of(ord), &mut hint) else { return true };
            let (from, to) = (at.first.max(samples.0), (at.first + at.count).min(samples.1 + 1));
            if from >= to {
                return true;
            }
            let ahead = if from > at.first { self.octets_of((at.first, from - 1)) } else { 0 };
            let start = at.offset + ahead;
            let clear = start >= end;
            end = start + self.octets_of((from, to - 1));
            clear
        })
    }

    /// The octets of `samples`, from the first to the last.
    fn octets_of(&self, (from, to): (u32, u32)) -> u64 {
        let count = (to - from) as usize + 1;
        if !self.grouped() {
            return self.sizes.sum_range(from as usize, count);
        }
        let size = |n: u32| {
            let split = self.splits.partition_point(|split| split.first <= n).checked_sub(1);
            split.map_or(0, |at| {
                let split = &self.splits[at];
                u64::from(split.size((n - split.first) % split.samples.max(1)))
            })
        };
        (from..=to).map(size).sum()
    }

    /// Where the track's samples start, of its `entries`.
    fn starts(&self, entries: u32) -> Starts<'_> {
        Starts { times: &self.times, runs: &self.runs, splits: &self.splits, entries }
    }

    /// Whether the file ends ahead of samples the tables state.
    pub(crate) fn past_end(&self) -> bool {
        self.past_end
    }

    /// The delay of audio without priming, what its first edit cuts of the sample it splits.
    /// None when no edit was followed.
    pub(crate) fn cut_delay(&self) -> Option<i64> {
        match &self.edits {
            Edits::Followed { edits, lead, .. } => Some(delay_of(edits, *lead)),
            Edits::Legs(legs) => Some(delay_of(&legs.edits, legs.lead)),
            _ => None,
        }
    }

    /// The media time the last sample ends at.
    pub(crate) fn ends(&self) -> i64 {
        let last = self.total.checked_sub(1).and_then(|last| self.entries_of(last));
        last.map_or(0, |(first, count)| self.dts_at(first.saturating_add(count)))
    }

    fn dts_at(&self, entry: u32) -> i64 {
        dts_in(&self.times, entry)
    }

    fn follow_monotone(
        &self,
        edits: &[Edit],
        audio: bool,
        shown: &mut [(u32, u32)],
        kept: &mut (u32, u32, u32),
    ) {
        let total = self.total as usize;
        if audio && let Some(first_edit) = edits.first() {
            let priming_end = bisect(total, |n| self.dts_at(n as u32) < first_edit.media) as u32;
            if priming_end > 0 {
                *kept = (0, kept.1.max(priming_end - 1), kept.2 + priming_end);
            }
        }
        for (edit_idx, edit) in edits.iter().enumerate() {
            let end_media = edit.media.saturating_add(edit.len);
            let first_n = bisect(total, |n| self.dts_at(n as u32) < edit.media) as u32;
            let end_n = bisect(total, |n| self.dts_at(n as u32) < end_media) as u32;
            if first_n < end_n {
                shown[edit_idx] = (first_n, end_n - 1);
                *kept = (kept.0.min(first_n), kept.1.max(end_n - 1), kept.2 + (end_n - first_n));
            }
        }
    }

    fn follow_ctts_single(
        &self,
        edit: Edit,
        audio: bool,
        shown: &mut (u32, u32),
        kept: &mut (u32, u32, u32),
    ) -> bool {
        let total = self.total;
        if total == 0 || self.times.len() != 1 {
            return false;
        }
        let time_run = self.times[0];
        if time_run.first != 0 || self.offsets.first().is_none_or(|run| run.first != 0) {
            return false;
        }
        let delta = u64::from(time_run.delta);
        let max_span = u64::from(total - 1).checked_mul(delta);
        let max_dts = max_span.and_then(|span| time_run.dts.checked_add(span));
        if max_dts.is_none_or(|val| val > (i64::MAX as u64 - u64::from(u32::MAX))) {
            return false;
        }
        let (lo, hi) = (edit.media, edit.media.saturating_add(edit.len));
        let (mut shown_first, mut shown_last) = *shown;
        let (mut kept_first, mut kept_last, mut kept_count) = *kept;
        let delta_i64 = delta as i64;
        let base_dts = time_run.dts as i64;
        let offsets = &self.offsets;
        for (off_idx, run) in offsets.iter().enumerate() {
            let run_start = run.first;
            if run_start >= total {
                break;
            }
            let run_end = offsets.get(off_idx + 1).map_or(total, |next| next.first).min(total);
            if run_start >= run_end {
                continue;
            }
            let cts = i64::from(run.offset);
            let run_len = run_end - run_start;
            let pts_start = base_dts + (i64::from(run_start) * delta_i64) + cts;
            if run_len == 1 {
                if pts_start >= lo && pts_start < hi {
                    shown_first = shown_first.min(run_start);
                    shown_last = shown_last.max(run_start);
                    kept_first = kept_first.min(run_start);
                    kept_last = kept_last.max(run_start);
                    kept_count += 1;
                } else if audio && pts_start < lo {
                    kept_first = kept_first.min(run_start);
                    kept_last = kept_last.max(run_start);
                    kept_count += 1;
                }
                continue;
            }
            let last_idx = run_end - 1;
            if delta_i64 == 0 {
                if pts_start >= lo && pts_start < hi {
                    shown_first = shown_first.min(run_start);
                    shown_last = shown_last.max(last_idx);
                    kept_first = kept_first.min(run_start);
                    kept_last = kept_last.max(last_idx);
                    kept_count += run_len;
                } else if audio && pts_start < lo {
                    kept_first = kept_first.min(run_start);
                    kept_last = kept_last.max(last_idx);
                    kept_count += run_len;
                }
                continue;
            }
            let pts_last = base_dts + (i64::from(last_idx) * delta_i64) + cts;
            if pts_start >= lo && pts_last < hi {
                shown_first = shown_first.min(run_start);
                shown_last = shown_last.max(last_idx);
                kept_first = kept_first.min(run_start);
                kept_last = kept_last.max(last_idx);
                kept_count += run_len;
            } else if pts_last < lo {
                if audio {
                    kept_first = kept_first.min(run_start);
                    kept_last = kept_last.max(last_idx);
                    kept_count += run_len;
                }
            } else if pts_start < hi {
                let below_lo = count_below(pts_start, delta_i64, run_len, lo);
                let below_hi = count_below(pts_start, delta_i64, run_len, hi);
                if below_lo < below_hi {
                    let show_from = run_start + below_lo;
                    let show_to = run_start + below_hi - 1;
                    shown_first = shown_first.min(show_from);
                    shown_last = shown_last.max(show_to);
                    let keep_from = if audio && below_lo > 0 { run_start } else { show_from };
                    let keep_add = if audio { below_hi } else { below_hi - below_lo };
                    kept_first = kept_first.min(keep_from);
                    kept_last = kept_last.max(show_to);
                    kept_count += keep_add;
                } else if audio && below_lo > 0 {
                    kept_first = kept_first.min(run_start);
                    kept_last = kept_last.max(run_start + below_lo - 1);
                    kept_count += below_lo;
                }
            }
        }
        *shown = (shown_first, shown_last);
        *kept = (kept_first, kept_last, kept_count);
        true
    }

    fn follow_ctts(
        &self,
        edits: &[Edit],
        audio: bool,
        shown: &mut [(u32, u32)],
        kept: &mut (u32, u32, u32),
    ) {
        if edits.len() == 1 && self.follow_ctts_single(edits[0], audio, &mut shown[0], kept) {
            return;
        }
        let total = self.total;
        let first_media = edits.first().map(|edit| edit.media);
        let single_edit = (edits.len() == 1).then(|| {
            let edit = edits[0];
            (edit.media, edit.media.saturating_add(edit.len))
        });
        let (mut time_idx, mut off_idx) = (0usize, 0usize);
        let times = &self.times;
        let offsets = &self.offsets;
        for sample_num in 0..total {
            while time_idx + 1 < times.len() && times[time_idx + 1].first <= sample_num {
                time_idx += 1;
            }
            while off_idx + 1 < offsets.len() && offsets[off_idx + 1].first <= sample_num {
                off_idx += 1;
            }
            let dts = match times.get(time_idx) {
                Some(run) if run.first <= sample_num => {
                    run.dts + u64::from(sample_num - run.first) * u64::from(run.delta)
                }
                _ => 0,
            };
            let cts = match offsets.get(off_idx) {
                Some(run) if run.first <= sample_num => run.offset,
                _ => 0,
            };
            let raw = if dts <= (i64::MAX as u64 - u64::from(u32::MAX)) {
                (dts as i64) + i64::from(cts)
            } else {
                (i128::from(dts) + i128::from(cts)).min(i128::from(i64::MAX)) as i64
            };
            let edit_hit = match single_edit {
                Some((lo, hi)) => (raw >= lo && raw < hi).then_some(0),
                None => edit::edit_of(edits, raw),
            };
            if let Some(edit_idx) = edit_hit {
                let (first, last) = &mut shown[edit_idx];
                (*first, *last) = ((*first).min(sample_num), (*last).max(sample_num));
            }
            if edit_hit.is_some() || (audio && first_media.is_some_and(|media| raw < media)) {
                *kept = (kept.0.min(sample_num), kept.1.max(sample_num), kept.2 + 1);
            }
        }
    }

    /// The heap held.
    pub(crate) fn bytes(&self) -> usize {
        let edits = match &self.edits {
            Edits::Followed { edits, needed, .. } => size_of_val(&**edits) + size_of_val(&**needed),
            Edits::Legs(Legs { edits, needed, legs, .. }) => {
                size_of_val(&**edits) + size_of_val(&**needed) + size_of_val(&**legs)
            }
            _ => 0,
        };
        self.chunks.bytes()
            + self.by_offset.as_ref().map_or(0, |by| size_of_val(&**by))
            + size_of_val(&*self.runs)
            + size_of_val(&*self.splits)
            + self.sizes.bytes()
            + size_of_val(&*self.times)
            + size_of_val(&*self.offsets)
            + self.sync.as_ref().map_or(0, |sync| size_of_val(&**sync))
            + size_of_val(&*self.open)
            + size_of_val(&*self.entries)
            + size_of_val(&*self.cuts)
            + edits
    }

    /// Whether a sample holds more than its entry.
    fn grouped(&self) -> bool {
        !self.splits.is_empty()
    }

    /// The split of the run [`TrackTable::chunk`] left `hint` behind, None of a track of a sample
    /// an entry.
    fn split(&self, hint: u32) -> Option<&Split> {
        self.splits.get((hint as usize).wrapping_sub(1))
    }

    /// Chunk `chunk` of the track, `hint` left behind its run.
    fn chunk(&self, chunk: u32, hint: &mut u32) -> Option<ChunkAt> {
        if chunk >= self.live {
            return None;
        }
        let r = upto(self.runs.len(), |i| self.runs[i].first_chunk, chunk, hint).checked_sub(1)?;
        let run = self.runs[r];
        let into = chunk - run.first_chunk;
        // Inside the entries the tables state, so inside `u32`.
        let entry = run.first_entry.wrapping_add(into.wrapping_mul(run.per_chunk));
        let (first, stated) = match self.splits.get(r) {
            None => (entry, run.per_chunk),
            Some(split) => {
                (split.first.wrapping_add(into.wrapping_mul(split.samples)), split.samples)
            }
        };
        let cut = self.cuts.binary_search_by_key(&chunk, |c| c.0).ok().map(|at| self.cuts[at].1);
        let count = cut.unwrap_or(stated);
        // a run of chunks without a sample is stepped over as one
        let next = match (run.per_chunk, self.runs.get(r + 1)) {
            (0, Some(next)) => next.first_chunk,
            _ => chunk + 1,
        };
        Some(ChunkAt { chunk, first, entry, count, offset: self.chunks.get(chunk), next })
    }

    /// The samples before run `run`.
    fn first_of(&self, run: usize) -> u32 {
        self.splits.get(run).map_or_else(|| self.runs[run].first_entry, |split| split.first)
    }

    /// The samples of each chunk of run `run`.
    fn samples_of(&self, run: usize) -> u32 {
        self.splits.get(run).map_or_else(|| self.runs[run].per_chunk, |split| split.samples)
    }

    /// The chunks by offset a walk passes.
    fn ords(&self) -> usize {
        self.by_offset.as_ref().map_or(self.live as usize, |by| by.len())
    }

    /// The chunk the track stores `ord`th by offset.
    fn chunk_of(&self, ord: u32) -> u32 {
        match &self.by_offset {
            Some(by) => by.get(ord as usize).copied().unwrap_or(u32::MAX),
            None => ord,
        }
    }

    /// `h` at the first sample of the chunks from the `ord`th on.
    fn enter(&self, h: &mut Head, mut ord: u32) {
        loop {
            match self.chunk(self.chunk_of(ord), &mut h.run) {
                // a track in the file's order numbers its chunks as it stores them
                Some(at) if at.count == 0 && self.by_offset.is_none() => ord = at.next.max(ord + 1),
                Some(at) if at.count == 0 => ord += 1,
                Some(at) => {
                    (h.ord, h.k, h.at, h.offset, h.done) = (ord, 0, at, at.offset, false);
                    return;
                }
                None => {
                    (h.ord, h.k, h.done) = (self.ords() as u32, 0, true);
                    return;
                }
            }
        }
    }

    /// The track's first sample by offset.
    pub(crate) fn first(&self) -> Head {
        let mut h = Head::default();
        self.enter(&mut h, 0);
        h
    }

    /// The size of the sample `h` is at.
    fn size(&self, h: &Head) -> u32 {
        match self.split(h.run) {
            None => self.sizes.get(h.at.first + h.k),
            Some(split) => split.size(h.k),
        }
    }

    /// `h` to the sample behind the one it is at.
    pub(crate) fn step(&self, h: &mut Head) {
        if h.done {
            return;
        }
        let at = h.offset;
        h.offset += u64::from(self.size(h));
        h.k += 1;
        if h.k >= h.at.count {
            h.left = Some((h.ord, at));
            self.enter(h, h.ord + 1);
        }
    }

    /// `h` to sample `k` of the chunk it is in, by the sizes between.
    fn within(&self, h: &mut Head, k: u32) {
        let constant = match (self.split(h.run), &self.sizes) {
            // every sample before a chunk's last is whole
            (Some(split), _) => Some(u64::from(split.each)),
            (None, Sizes::Constant(size)) => Some(u64::from(*size)),
            (None, _) => None,
        };
        if let Some(size) = constant {
            (h.k, h.offset) = (k, h.at.offset + u64::from(k) * size);
            return;
        }
        while h.k < k {
            h.offset += u64::from(self.size(h));
            h.k += 1;
        }
        while h.k > k {
            h.k -= 1;
            h.offset -= u64::from(self.size(h));
        }
    }

    /// `h` at the track's first sample at or past the place `at`, see [`Sample::at`].
    pub(crate) fn to_byte(&self, h: &mut Head, at: u64) {
        let leg = leg_of(at);
        if leg > h.legs {
            (h.leg, h.ord, h.k, h.done) = (h.legs, self.ords() as u32, 0, true);
            return;
        }
        h.leg = leg;
        self.to_offset(h, at & Sample::MAX_OFFSET);
    }

    /// `h` at the track's first sample at or past `byte`. A place in the chunk `h` is in is
    /// walked to from where it is.
    fn to_offset(&self, h: &mut Head, byte: u64) {
        let before = bisect(self.ords(), |ord| self.chunks.get(self.chunk_of(ord as u32)) < byte);
        let before = match &self.edits {
            Edits::None | Edits::Shift(_) if self.cuts.is_empty() => before,
            _ => self.held_before(h.leg, before),
        };
        let Some(ord) = before.checked_sub(1).map(|ord| ord as u32) else {
            return self.enter(h, 0);
        };
        // A chunk whose last sample lies before the byte holds nothing at or past it, so a
        // walk back by a few samples never reads a chunk again from its start.
        if h.left.is_some_and(|(left, last)| left == ord && last < byte) {
            if h.done || h.ord != ord + 1 || h.k != 0 {
                self.enter(h, ord + 1);
            }
            return;
        }
        if h.done || h.ord != ord {
            self.enter(h, ord);
        }
        if h.done || h.ord != ord {
            return;
        }
        // back while the sample before is at or past it, then on while this one is before
        while h.k > 0 && h.offset >= byte {
            let k = h.k - 1;
            self.within(h, k);
        }
        while !h.done && h.ord == ord && h.offset < byte {
            self.step(h);
        }
    }

    /// How many of the first `before` chunks by offset lead up to the last that holds a sample of
    /// leg `leg`. One left out may share octets with it and start behind it.
    #[cold]
    fn held_before(&self, leg: u16, before: usize) -> usize {
        let samples = match &self.edits {
            Edits::Legs(legs) => legs.legs.get(usize::from(leg)).map(|leg| leg.samples),
            Edits::Followed { within, .. } => Some(*within),
            _ => None,
        };
        let (first, last) = samples
            .and_then(|(from, to)| Some((self.chunk_with(from)?.0, self.chunk_with(to)?.0)))
            .unwrap_or((0, u32::MAX));
        let (mut left, mut h) = (MAX_LOOKED, Head::default());
        // one between two edits is in the range and shows nothing
        let mut holds = |chunk: u32| {
            if !(first..=last).contains(&chunk) || self.cuts.binary_search(&(chunk, 0)).is_ok() {
                return false;
            }
            let Some(at) = self.chunk(chunk, &mut h.run) else { return false };
            (h.leg, h.k, h.at, h.offset) = (leg, 0, at, at.offset);
            while h.k < at.count && left > 0 && self.resolve(0, &mut h).is_none() {
                (h.k, left) = (h.k + 1, left - 1);
            }
            h.k < at.count
        };
        (0..before).rposition(|ord| holds(self.chunk_of(ord as u32))).map_or(0, |at| at + 1)
    }

    /// `h` at sample `id` of the track.
    fn to_id(&self, h: &mut Head, id: SampleId) {
        h.leg = id.leg().min(h.legs);
        self.to_sample(h, id.n);
    }

    /// `h` at sample number `n` of the track, the next inside the file when the end cut it.
    pub(crate) fn to_sample(&self, h: &mut Head, n: u32) {
        let first = |i: usize| self.first_of(i);
        let mut hint = h.run;
        let Some(r) = upto(self.runs.len(), first, n, &mut hint).checked_sub(1) else {
            return self.enter(h, 0);
        };
        let (run, each) = (self.runs[r], self.samples_of(r));
        if each == 0 {
            (h.k, h.done) = (0, true);
            return;
        }
        let into = n - first(r);
        let (chunk, k) = (run.first_chunk.saturating_add(into / each), into % each);
        if h.done || h.at.chunk != chunk {
            let ord = match &self.by_offset {
                None => chunk,
                // a chunk past the file's end or without a sample is not among them
                Some(by) if (chunk as usize) < self.chunks.len() => {
                    let at = self.chunks.get(chunk);
                    let from = bisect(by.len(), |ord| self.chunks.get(by[ord]) < at);
                    let same = by[from..].iter().take_while(|&&c| self.chunks.get(c) == at);
                    same.clone().position(|&c| c == chunk).map_or(from, |i| from + i) as u32
                }
                Some(by) => by.len() as u32,
            };
            self.enter(h, ord);
            if h.done || h.at.chunk != chunk {
                return;
            }
        }
        match k < h.at.count {
            true => self.within(h, k),
            false => self.enter(h, h.ord + 1),
        }
    }

    fn dts(&self, entry: u32, hint: &mut u32) -> u64 {
        let i = upto(self.times.len(), |i| self.times[i].first, entry, hint);
        let Some(run) = i.checked_sub(1).map(|i| self.times[i]) else { return 0 };
        run.dts + u64::from(entry - run.first) * u64::from(run.delta)
    }

    fn cts(&self, n: u32, hint: &mut u32) -> i32 {
        let i = upto(self.offsets.len(), |i| self.offsets[i].first, n, hint);
        i.checked_sub(1).map_or(0, |i| self.offsets[i].offset)
    }

    /// No sample here is a sync sample, so a restart lands on any, a track without a landing is
    /// shut.
    pub(crate) fn keyless(&self) -> bool {
        let Some(sync) = &self.sync else { return false };
        let first = sync.partition_point(|&number| number == 0);
        let mut held = sync[first..].iter().take_while(|number| **number <= self.total);
        !held.any(|number| self.prefix || self.inside(number - 1))
    }

    /// Whether the tables name sample `n` an open random access point beside the sync samples.
    pub(crate) fn names_open(&self, n: u32) -> bool {
        self.open.binary_search(&(n + 1)).is_ok()
    }

    fn is_sync(&self, n: u32, hint: &mut u32) -> bool {
        let Some(sync) = &self.sync else { return true };
        let i = upto(sync.len(), |i| sync[i], n + 1, hint);
        i.checked_sub(1).is_some_and(|i| sync[i] == n + 1)
    }

    /// The sample `h` is at with its edit taken, None for one the edit list leaves out.
    fn resolve(&self, track: u16, h: &mut Head) -> Option<Sample> {
        let n = h.at.first + h.k;
        let (size, entry, cts, sync) = match self.split(h.run) {
            None => (self.sizes.get(n), n, self.cts(n, &mut h.cts), self.is_sync(n, &mut h.sync)),
            Some(split) => (split.size(h.k), h.at.entry + h.k * split.span, 0, true),
        };
        let raw = self.dts(entry, &mut h.time);
        let dts = raw.min(i64::MAX as u64) as i64;
        let pts = (i128::from(raw) + i128::from(cts)).min(i128::from(i64::MAX)) as i64;
        let mut s = Sample::new(track, h.offset, size, dts, pts, sync).ok()?;
        match &self.edits {
            Edits::None => {}
            Edits::Shift(by) => s.back(*by),
            Edits::Followed { edits, needed, lead, .. } => {
                let (pts, hidden) = presented(edits, needed, *lead, n, s.pts())?;
                if hidden {
                    s.hide();
                }
                s.present_at(pts);
            }
            Edits::Legs(legs) => return legs.resolve(h.leg, n, s),
        }
        Some(s)
    }

    /// The last leg a source that goes back takes, 0 for a track whose edits do not.
    pub(crate) fn last_leg(&self) -> u16 {
        match &self.edits {
            Edits::Legs(legs) => legs.legs.len().saturating_sub(1).min(MAX_EDITS) as u16,
            _ => 0,
        }
    }

    /// The first sample of leg `leg`.
    pub(crate) fn starts_at(&self, leg: u16) -> u32 {
        match &self.edits {
            Edits::Legs(legs) => legs.legs.get(usize::from(leg)).map_or(0, |leg| leg.samples.0),
            _ => 0,
        }
    }

    /// `h` past the sample it is at, which its edits leave out.
    fn pass(&self, h: &mut Head) {
        match &self.edits {
            Edits::Legs(legs) => self.pass_in(legs, h),
            _ => self.step(h),
        }
    }

    /// Of a leg to its first sample at once, and to its end behind the last.
    #[cold]
    fn pass_in(&self, legs: &Legs, h: &mut Head) {
        let Some(leg) = legs.legs.get(usize::from(h.leg)) else {
            h.done = true;
            return;
        };
        let (from, to) = leg.samples;
        let (n, end) = (h.at.first + h.k, h.at.first + h.at.count);
        if n < from && from < end {
            self.within(h, from - h.at.first);
        } else if n < from || n > to {
            self.enter(h, (h.ord + 1).max(leg.ords.0));
        } else {
            self.step(h);
        }
        h.done |= h.ord > leg.ords.1;
    }

    /// `h` at the start of leg `leg`, one it has.
    fn enter_leg(&self, h: &mut Head, leg: u16) {
        h.leg = leg;
        let Edits::Legs(legs) = &self.edits else { return };
        let ord = legs.legs.get(usize::from(leg)).map_or(0, |leg| leg.ords.0);
        self.enter(h, ord);
    }

    /// `h` may enter every leg from now on, or only the first.
    fn allow(&self, h: &mut Head, every: bool) {
        h.legs = if every { self.last_leg() } else { 0 };
        if h.leg > h.legs {
            (h.leg, h.done) = (h.legs, true);
        }
    }

    /// When the track's first sample is shown, the least of the first few, which may be stored out
    /// of the order they are shown in. None where the first [`SHOWN_WITHIN`] samples from the
    /// first edit on show none.
    pub(crate) fn begins(&self, track: u16) -> Option<i64> {
        let from = match &self.edits {
            Edits::Followed { within, .. } => within.0,
            Edits::Legs(_) => self.starts_at(0),
            _ => 0,
        };
        let (mut h, mut least, mut shown) = (self.first(), None::<i64>, 0usize);
        for n in from..from.saturating_add(SHOWN_WITHIN) {
            self.to_sample(&mut h, n);
            if h.done || shown == REORDERED {
                break;
            }
            if let Some(s) = self.resolve(track, &mut h).filter(|s| !s.hidden()) {
                least = Some(least.map_or(s.pts(), |pts| pts.min(s.pts())));
                shown += 1;
            }
        }
        least
    }

    /// Whether the tables state no sample inside the file.
    pub(crate) fn is_empty(&self) -> bool {
        self.first().done
    }

    /// The first sample from `h` on the edit list keeps, `h` left at it.
    #[inline]
    pub(crate) fn kept(&self, track: u16, h: &mut Head) -> Option<(SampleId, Sample)> {
        match self.kept_here(track, h) {
            None if h.leg < h.legs => self.kept_again(track, h),
            next => next,
        }
    }

    /// [`TrackTable::kept`] of the leg `h` is in.
    #[inline]
    fn kept_here(&self, track: u16, h: &mut Head) -> Option<(SampleId, Sample)> {
        while !h.done {
            if let Some(s) = self.resolve(track, h) {
                return Some((SampleId { place: s.place, n: h.at.first + h.k }, s));
            }
            self.pass(h);
        }
        None
    }

    /// [`TrackTable::kept`] of the legs behind the one `h` is over with.
    #[cold]
    fn kept_again(&self, track: u16, h: &mut Head) -> Option<(SampleId, Sample)> {
        while h.leg < h.legs {
            self.enter_leg(h, h.leg + 1);
            let next = self.kept_here(track, h);
            if next.is_some() {
                return next;
            }
        }
        None
    }

    /// The sample numbers the track gives, from the first to past the last, when they are a
    /// run of them stored in the track's order and all inside the file. None when only the
    /// walk tells which samples there are.
    fn span(&self) -> Option<(u32, u32)> {
        let kept = match &self.edits {
            Edits::None | Edits::Shift(_) => Some((0, self.total)),
            Edits::Followed { within, whole, .. } => whole.then_some((within.0, within.1 + 1)),
            Edits::Legs(_) => None,
        };
        kept.filter(|_| self.by_offset.is_none() && self.prefix)
    }

    /// The [`TrackTable::span`] of a track whose samples are presented in the order of their
    /// numbers, one without composition offsets or samples a video edit hides, so a time is
    /// found by a search.
    fn rising(&self) -> Option<(u32, u32)> {
        let shown = match &self.edits {
            Edits::Followed { needed, .. } => needed.is_empty(),
            _ => true,
        };
        self.span().filter(|_| shown && self.offsets.is_empty())
    }

    /// The first entry of sample `n` and the entries it holds, more than one for a grouped track.
    /// None for a group number past the runs.
    fn entries_of(&self, n: u32) -> Option<(u32, u32)> {
        if !self.grouped() {
            return Some((n, 1));
        }
        let r = self.splits.partition_point(|split| split.first <= n).checked_sub(1)?;
        let (run, split) = (self.runs[r], self.splits[r]);
        let (into, each) = (n - split.first, split.samples.max(1));
        let frames = (into / each).wrapping_mul(run.per_chunk);
        let k = into % each * split.span;
        let first = run.first_entry.wrapping_add(frames).wrapping_add(k);
        Some((first, run.per_chunk.saturating_sub(k).min(split.span)))
    }

    /// The ticks sample `n` lasts by its `stts` deltas, the last sample's included. None for a
    /// track without them.
    pub(crate) fn lasts(&self, n: u32) -> Option<i64> {
        let (first, count) = self.entries_of(n).filter(|_| !self.times.is_empty())?;
        let mut hint = 0;
        let from = self.dts(first, &mut hint);
        let to = self.dts(first.saturating_add(count), &mut hint);
        Some(to.saturating_sub(from).min(i64::MAX as u64) as i64)
    }

    /// The place of sample `n`'s entry among the track's, see [`crate::mp4::reader::Track`].
    pub(crate) fn entry_at(&self, n: u32) -> u16 {
        if self.entries.is_empty() {
            return 0;
        }
        let run = self.entries.partition_point(|run| run.0 <= n).checked_sub(1);
        run.map_or(0, |run| self.entries[run].1)
    }

    /// When sample `n` of a [`TrackTable::rising`] track is presented.
    fn pts_of(&self, n: u32) -> i64 {
        let Some((entry, _)) = self.entries_of(n) else { return 0 };
        let dts = self.dts(entry, &mut 0).min(i64::MAX as u64) as i64;
        match &self.edits {
            Edits::None => dts,
            Edits::Shift(by) => dts.saturating_sub(*by),
            Edits::Followed { edits, needed, lead, .. } => {
                presented(edits, needed, *lead, n, dts).map_or(dts, |at| at.0)
            }
            // no track the samples of which rise with their numbers
            Edits::Legs(_) => dts,
        }
    }

    /// The sizes of the samples in the file's order without their walk, None for a track
    /// only the walk tells of.
    pub(crate) fn sizes(&self) -> Option<impl Iterator<Item = u32> + '_> {
        let (from, to) = self.span().filter(|_| !self.grouped())?;
        Some((from..to).map(|n| self.sizes.get(n)))
    }

    /// Whether bytes of the track's samples lie from byte `from` up to `to`, by a search of its
    /// chunks. The sizes of the chunk before `from` are summed when they are listed one by one,
    /// at most `budget` of them a call, `summed` carrying the sum on to the next. A chunk not yet
    /// summed, or one of no samples, is taken to reach on.
    fn reaches(
        &self,
        (from, to): (u64, u64),
        summed: &mut Option<Summed>,
        budget: &mut u32,
    ) -> bool {
        let ords = self.ords();
        let start = |ord: usize| self.chunks.get(self.chunk_of(ord as u32));
        let after = bisect(ords, |ord| start(ord) < from);
        gap_checks(1 + u64::from(usize::BITS - ords.leading_zeros()));
        if after < ords && start(after) < to {
            return true;
        }
        let (mut hint, before) = (0, after.checked_sub(1));
        let Some(at) = before.and_then(|ord| self.chunk(self.chunk_of(ord as u32), &mut hint))
        else {
            return false;
        };
        let end = match (self.split(hint), &self.sizes) {
            _ if at.count == 0 => return true,
            (Some(split), _) => at.offset + split.octets(at.count),
            (None, Sizes::Constant(size)) => at.offset + u64::from(at.count) * u64::from(*size),
            (None, _) => {
                let mut sum = match *summed {
                    Some(sum) if sum.chunk == at.chunk => sum,
                    _ => Summed { chunk: at.chunk, k: 0, end: at.offset },
                };
                while sum.k < at.count && sum.end <= from && *budget > 0 {
                    sum.end += u64::from(self.sizes.get(at.first + sum.k));
                    (sum.k, *budget) = (sum.k + 1, *budget - 1);
                    gap_checks(1);
                }
                *summed = Some(sum);
                if sum.k < at.count && sum.end <= from {
                    return true;
                }
                sum.end
            }
        };
        end > from
    }

    /// Upper bound on the number of sync samples in `stss`, None when every sample is a key.
    pub(crate) fn sync_upper_bound(&self) -> Option<usize> {
        self.sync.as_deref().map(<[u32]>::len)
    }

    /// The numbers of the sync samples below `n`, the latest first.
    pub(crate) fn keys_before(&self, n: u32) -> impl Iterator<Item = u32> + '_ {
        let listed = self.sync.as_ref().map(|sync| {
            let below = sync.partition_point(|&s| s <= n);
            sync[..below].iter().rev().filter_map(|&s| s.checked_sub(1))
        });
        let all = self.sync.is_none().then(|| (0..n).rev());
        listed.into_iter().flatten().chain(all.into_iter().flatten())
    }
}

/// The byte runs a track's samples take chunk by chunk, see [`disjoint`].
/// Only constructed after `TrackTable::span()`, which requires `by_offset.is_none()`.
struct Extents<'a> {
    table: &'a TrackTable,
    from: u32,
    to: u32,
    run_idx: usize,
    chunk: u32,
    entry: u32,
    cut_idx: usize,
    next: Option<(u64, u64)>,
}

impl<'a> Extents<'a> {
    fn new(table: &'a TrackTable, from: u32, to: u32) -> Self {
        let mut extents = if table.runs.is_empty() || from >= to || table.live == 0 {
            Self {
                table,
                from,
                to,
                run_idx: 0,
                chunk: table.live,
                entry: to,
                cut_idx: 0,
                next: None,
            }
        } else {
            let first_of = |idx: usize| table.first_of(idx);
            let run_idx = bisect(table.runs.len(), |idx| first_of(idx) <= from).saturating_sub(1);
            let run = table.runs[run_idx];
            let each = table.samples_of(run_idx);
            let into = from - first_of(run_idx);
            let (chunk, entry) = match into.checked_div(each) {
                Some(chunk_step) => (
                    run.first_chunk.saturating_add(chunk_step),
                    first_of(run_idx).wrapping_add(chunk_step.wrapping_mul(each)),
                ),
                None => (table.live, to),
            };
            let cut_idx = table.cuts.partition_point(|cut| cut.0 < chunk);
            Self { table, from, to, run_idx, chunk, entry, cut_idx, next: None }
        };
        extents.read();
        extents
    }

    fn next_extent(&self) -> Option<(u64, u64)> {
        self.next
    }

    fn read(&mut self) {
        let table = self.table;
        let runs = &table.runs;
        let cuts = &table.cuts;
        self.next = None;
        while self.chunk < table.live && self.entry < self.to {
            while self.run_idx + 1 < runs.len() && runs[self.run_idx + 1].first_chunk <= self.chunk
            {
                self.run_idx += 1;
                self.entry = table.first_of(self.run_idx);
            }
            let run = runs[self.run_idx];
            if run.per_chunk == 0 {
                self.chunk = runs.get(self.run_idx + 1).map_or(table.live, |next| next.first_chunk);
                continue;
            }
            let split = table.splits.get(self.run_idx);
            let each = split.map_or(run.per_chunk, |split| split.samples);
            let count = if cuts.get(self.cut_idx).is_some_and(|cut| cut.0 == self.chunk) {
                let cut_count = cuts[self.cut_idx].1;
                self.cut_idx += 1;
                cut_count
            } else {
                each
            };
            let chunk_offset = table.chunks.get(self.chunk);
            let chunk_entry = self.entry;
            self.chunk += 1;
            self.entry = chunk_entry.wrapping_add(each);
            let lo = self.from.max(chunk_entry);
            let hi = self.to.min(chunk_entry.saturating_add(count));
            if lo >= hi {
                continue;
            }
            let extent = if let Some(split) = split {
                let (from, to) = (split.octets(lo - chunk_entry), split.octets(hi - chunk_entry));
                let upto = |octets: u64| chunk_offset.saturating_add(octets);
                (to > from).then(|| (upto(from), upto(to)))
            } else {
                let base = if lo == chunk_entry {
                    chunk_offset
                } else {
                    chunk_offset.saturating_add(
                        table.sizes.sum_range(chunk_entry as usize, (lo - chunk_entry) as usize),
                    )
                };
                table.sizes.extent_range(lo as usize, (hi - lo) as usize, base)
            };
            if extent.is_some() {
                self.next = extent;
                return;
            }
        }
    }
}

const DISJOINT_BATCH: usize = CHUNK_BATCH;
const DISJOINT_MASK: usize = DISJOINT_BATCH - 1;

struct ChunkBatcher<'a> {
    table: &'a TrackTable,
    to: u32,
    run_idx: usize,
    chunk: u32,
    entry: u32,
}

impl<'a> ChunkBatcher<'a> {
    fn can_batch(table: &TrackTable, from: u32) -> bool {
        table.by_offset.is_none()
            && !table.grouped()
            && table.cuts.is_empty()
            && !table.has_zero
            && from == 0
    }

    fn new(table: &'a TrackTable, to: u32) -> Self {
        Self { table, to, run_idx: 0, chunk: 0, entry: 0 }
    }

    fn fill(&mut self, out: &mut [(u64, u64); DISJOINT_BATCH]) -> usize {
        let TrackTable { runs, live, chunks, sizes, .. } = self.table;
        let (mut starts, mut bytes) = ([0u64; CHUNK_BATCH], [0u64; CHUNK_BATCH]);
        let mut filled = 0usize;
        while filled < DISJOINT_BATCH && self.chunk < *live && self.entry < self.to {
            while runs.get(self.run_idx + 1).is_some_and(|next| next.first_chunk <= self.chunk) {
                self.run_idx += 1;
                self.entry = runs[self.run_idx].first_entry;
            }
            let run = runs[self.run_idx];
            let run_end = runs.get(self.run_idx + 1).map_or(*live, |next| next.first_chunk);
            if run.per_chunk == 0 {
                self.chunk = run_end;
                continue;
            }
            let per = run.per_chunk as usize;
            let left = (self.to - self.entry) as usize;
            let room = (DISJOINT_BATCH - filled).min((run_end - self.chunk) as usize);
            // the last chunk may end past `to`
            let (count, each) = match left / per {
                0 => (1, left),
                whole => (whole.min(room), per),
            };
            let (starts, bytes) = (&mut starts[..count], &mut bytes[..count]);
            chunk_starts(chunks, self.chunk as usize, starts);
            chunk_bytes(sizes, self.entry as usize, each, bytes);
            for (slot, (&start, &len)) in
                out[filled..filled + count].iter_mut().zip(starts.iter().zip(&*bytes))
            {
                *slot = (start, start.saturating_add(len));
            }
            filled += count;
            self.chunk += count as u32;
            self.entry += (count * each) as u32;
        }
        filled
    }
}

fn drain_tail(
    batcher: &mut ChunkBatcher<'_>,
    buf: &mut [(u64, u64); DISJOINT_BATCH],
    mut idx: usize,
    mut len: usize,
    mut covered: u64,
) -> bool {
    loop {
        for &(start, end) in &buf[idx..len] {
            if start < covered {
                return false;
            }
            covered = end;
        }
        len = batcher.fill(buf);
        idx = 0;
        if len == 0 {
            return true;
        }
    }
}

fn lockstep_alternating(first: &[(u64, u64)], second: &[(u64, u64)], covered: u64) -> Option<u64> {
    let pairs = first.len();
    if pairs < 2 || first[0].0 < covered {
        return None;
    }
    let last = pairs - 1;
    let mut ok = true;
    for idx in 0..last {
        ok &= first[idx].1 <= second[idx].0 && second[idx].1 <= first[idx + 1].0;
    }
    ok.then_some(second[last - 1].1)
}

fn disjoint_two_batched(
    first_table: &TrackTable,
    first_to: u32,
    second_table: &TrackTable,
    second_to: u32,
    count: usize,
) -> Option<usize> {
    let mut batch_a = ChunkBatcher::new(first_table, first_to);
    let mut batch_b = ChunkBatcher::new(second_table, second_to);
    let mut buf_a = [(0u64, 0u64); DISJOINT_BATCH];
    let mut buf_b = [(0u64, 0u64); DISJOINT_BATCH];
    let mut len_a = batch_a.fill(&mut buf_a);
    let mut len_b = batch_b.fill(&mut buf_b);
    let mut idx_a = 0usize;
    let mut idx_b = 0usize;
    let mut covered = 0u64;
    loop {
        if idx_a < len_a && idx_b < len_b {
            let pairs = (len_a - idx_a).min(len_b - idx_b);
            if pairs >= 2 {
                let win_a = &buf_a[idx_a..idx_a + pairs];
                let win_b = &buf_b[idx_b..idx_b + pairs];
                let jumped = if win_a[0].0 <= win_b[0].0 {
                    lockstep_alternating(win_a, win_b, covered)
                } else {
                    lockstep_alternating(win_b, win_a, covered)
                };
                if let Some(new_covered) = jumped {
                    covered = new_covered;
                    idx_a += pairs - 1;
                    idx_b += pairs - 1;
                }
            }
        }
        while idx_a < len_a && idx_b < len_b {
            let ext_a = buf_a[idx_a & DISJOINT_MASK];
            let ext_b = buf_b[idx_b & DISJOINT_MASK];
            let take_a = ext_a.0 <= ext_b.0;
            let (start, end) = if take_a { ext_a } else { ext_b };
            if start < covered {
                return None;
            }
            covered = end;
            idx_a += usize::from(take_a);
            idx_b += usize::from(!take_a);
        }
        if idx_a == len_a && len_a > 0 {
            len_a = batch_a.fill(&mut buf_a);
            idx_a = 0;
        }
        if idx_b == len_b && len_b > 0 {
            len_b = batch_b.fill(&mut buf_b);
            idx_b = 0;
        }
        if len_a == 0 {
            return drain_tail(&mut batch_b, &mut buf_b, idx_b, len_b, covered).then_some(count);
        }
        if len_b == 0 {
            return drain_tail(&mut batch_a, &mut buf_a, idx_a, len_a, covered).then_some(count);
        }
    }
}

/// How many samples `tables` hold when no two of some bytes share a byte. By the chunks, for
/// tracks that each give a run of their samples in order. None when two do, when a track gives no
/// such run and when one stores its chunks so that only the walk of every sample tells.
// Cold path, once per movie.
#[allow(clippy::disallowed_methods)]
pub(crate) fn disjoint(tables: &[TrackTable]) -> Option<usize> {
    if let [first, second] = tables {
        let (first_from, first_to) = first.span()?;
        let (second_from, second_to) = second.span()?;
        if ChunkBatcher::can_batch(first, first_from)
            && ChunkBatcher::can_batch(second, second_from)
        {
            let count = (first_to - first_from) as usize + (second_to - second_from) as usize;
            return disjoint_two_batched(first, first_to, second, second_to, count);
        }
    }
    let mut count = 0usize;
    let mut runs = Vec::with_capacity(tables.len());
    for table in tables {
        let (from, to) = table.span()?;
        count += (to - from) as usize;
        runs.push(Extents::new(table, from, to));
    }
    let mut covered = 0u64;
    if runs.len() == 2 {
        let (left, right) = runs.split_at_mut(1);
        let first_run = &mut left[0];
        let second_run = &mut right[0];
        loop {
            let (pick_first, (start, end)) =
                match (first_run.next_extent(), second_run.next_extent()) {
                    (Some(first_ext), Some(second_ext)) if first_ext <= second_ext => {
                        (true, first_ext)
                    }
                    (Some(_), Some(second_ext)) => (false, second_ext),
                    (Some(first_ext), None) => (true, first_ext),
                    (None, Some(second_ext)) => (false, second_ext),
                    (None, None) => return Some(count),
                };
            if start < covered {
                return None;
            }
            covered = end;
            let chosen = if pick_first { &mut *first_run } else { &mut *second_run };
            chosen.read();
            if chosen.next_extent().is_some_and(|next| next.0 < start) {
                return None;
            }
        }
    }
    loop {
        let least = runs
            .iter_mut()
            .filter(|run| run.next_extent().is_some())
            .min_by_key(|run| run.next_extent());
        let Some(run) = least else { return Some(count) };
        let (start, end) = run.next_extent()?;
        if start < covered {
            return None;
        }
        covered = end;
        run.read();
        // a track whose runs fall back is not merged by its chunks
        if run.next_extent().is_some_and(|next| next.0 < start) {
            return None;
        }
    }
}

/// One track's samples from a place on, in the order the file stores them.
pub(crate) struct TrackIter<'a> {
    table: &'a TrackTable,
    track: u16,
    head: Head,
}

impl<'a> TrackIter<'a> {
    pub(crate) fn new(table: &'a TrackTable, track: usize) -> Self {
        TrackIter { table, track: track as u16, head: table.first() }
    }

    /// Over every leg, for a source that goes back.
    pub(crate) fn every(mut self, every: bool) -> Self {
        self.table.allow(&mut self.head, every);
        self
    }

    /// From the track's first sample at or past `byte`.
    pub(crate) fn at_byte(mut self, byte: u64) -> Self {
        self.table.to_byte(&mut self.head, byte);
        self
    }

    /// From sample number `n` of the leg `id` is of.
    pub(crate) fn beside(mut self, id: SampleId, n: u32) -> Self {
        self.table.to_id(&mut self.head, SampleId { n, ..id });
        self
    }
}

impl Iterator for TrackIter<'_> {
    type Item = (SampleId, Sample);

    fn next(&mut self) -> Option<Self::Item> {
        let next = self.table.kept(self.track, &mut self.head)?;
        self.table.step(&mut self.head);
        Some(next)
    }
}

/// One track's sync samples in the order the file stores them, read off the list of them
/// where the track has one and stores its chunks in order, else by the walk of every sample.
pub(crate) struct Keys<'a> {
    table: &'a TrackTable,
    track: u16,
    head: Head,
    /// The next entry of the sync list, None for the walk.
    at: Option<usize>,
}

impl<'a> Keys<'a> {
    /// From the track's first sample at or past `floor`.
    pub(crate) fn new(table: &'a TrackTable, track: usize, floor: u64, every: bool) -> Self {
        let mut head = table.first();
        table.allow(&mut head, every);
        table.to_byte(&mut head, floor);
        let from = head.at.first + head.k;
        let listed = table.sync.as_ref().filter(|_| table.by_offset.is_none() && !head.done);
        let listed = listed.filter(|_| head.legs == 0);
        let at = listed.map(|sync| sync.partition_point(|&s| s <= from));
        Keys { table, track: track as u16, head, at }
    }

    /// How many are left when every sample is one and none is left out, None when only the
    /// walk tells.
    pub(crate) fn len(&self) -> Option<usize> {
        let all = self.table.sync.is_none() && !self.head.done;
        let (from, to) = self.table.span().filter(|_| all)?;
        Some(to.saturating_sub(from.max(self.head.at.first + self.head.k)) as usize)
    }
}

impl Iterator for Keys<'_> {
    type Item = (SampleId, Sample);

    fn next(&mut self) -> Option<Self::Item> {
        let (table, track) = (self.table, self.track);
        let Some(at) = &mut self.at else {
            loop {
                let next = table.kept(track, &mut self.head)?;
                table.step(&mut self.head);
                if next.1.sync() {
                    return Some(next);
                }
            }
        };
        let sync = table.sync.as_deref()?;
        while let Some(&key) = sync.get(*at) {
            *at += 1;
            // numbered from 1, one past the end or left out by an edit is no sample
            let Some(n) = key.checked_sub(1) else { continue };
            if table.prefix && n >= table.total {
                *at = sync.len();
                break;
            }
            table.to_sample(&mut self.head, n);
            if self.head.done || self.head.at.first + self.head.k != n {
                continue;
            }
            if let Some(s) = table.resolve(track, &mut self.head) {
                return Some((SampleId::new(track, self.head.offset, n), s));
            }
        }
        None
    }

    /// A step over samples that are all sync ones is a step of the walk's place.
    fn nth(&mut self, n: usize) -> Option<Self::Item> {
        if let Some((from, _)) = self.table.span().filter(|_| n > 0 && self.len().is_some()) {
            let at = from.max(self.head.at.first + self.head.k);
            let to = at.saturating_add(n.min(u32::MAX as usize) as u32);
            self.table.to_sample(&mut self.head, to);
            return self.next();
        }
        (0..n).try_for_each(|_| self.next().map(drop))?;
        self.next()
    }
}

/// How a [`Seeker`] finds a track's samples.
enum Seek<'a> {
    /// The sync samples one by one.
    Keys(std::iter::Peekable<Keys<'a>>),
    /// Every sample one by one.
    Every(std::iter::Peekable<TrackIter<'a>>),
    /// By a search of the times of the samples from `next` to `end`.
    Rising { head: Head, next: u32, end: u32 },
}

/// One track's samples a seek may land on, taken in order up to rising bounds. The sync
/// samples of video, every sample of another track.
pub(crate) struct Seeker<'a> {
    table: &'a TrackTable,
    track: u16,
    seek: Seek<'a>,
    /// The first sample seen.
    pub(crate) first: Option<(SampleId, Sample)>,
    /// The last sample taken.
    pub(crate) best: Option<(SampleId, Sample)>,
}

impl<'a> Seeker<'a> {
    /// From the track's first sample at or past `floor`, only its sync samples when `keys`.
    pub(crate) fn new(
        table: &'a TrackTable,
        track: usize,
        keys: bool,
        floor: u64,
        every: bool,
    ) -> Self {
        let keys = keys && !table.keyless();
        let mut head = table.first();
        table.allow(&mut head, every);
        table.to_byte(&mut head, floor);
        let rising = table.rising().filter(|_| !keys && !head.done);
        let seek = match rising {
            Some((from, end)) => Seek::Rising { head, next: from.max(head.at.first + head.k), end },
            None if keys => Seek::Keys(Keys::new(table, track, floor, every).peekable()),
            None => Seek::Every(TrackIter { table, track: track as u16, head }.peekable()),
        };
        Seeker { table, track: track as u16, seek, first: None, best: None }
    }

    /// Takes the samples before the first whose presentation time is `past`. A sync sample
    /// `skip` names is no landing.
    pub(crate) fn advance(&mut self, past: &dyn Fn(i64) -> bool, skip: &dyn Fn(SampleId) -> bool) {
        let (table, track) = (self.table, self.track);
        match &mut self.seek {
            Seek::Keys(keys) => {
                while let Some(&(id, s)) = keys.peek() {
                    if !skip(id) {
                        self.first.get_or_insert((id, s));
                        if past(s.pts()) {
                            break;
                        }
                        self.best = Some((id, s));
                    }
                    keys.next();
                }
            }
            Seek::Every(every) => {
                while let Some(&(id, s)) = every.peek() {
                    self.first.get_or_insert((id, s));
                    if past(s.pts()) {
                        break;
                    }
                    self.best = Some((id, s));
                    every.next();
                }
            }
            Seek::Rising { head, next, end } => {
                let left = end.saturating_sub(*next);
                let mut at = |n: u32| {
                    table.to_sample(head, n);
                    let s = table.resolve(track, head)?;
                    Some((SampleId::new(track, head.offset, n), s))
                };
                if self.first.is_none() && left > 0 {
                    self.first = at(*next);
                }
                let taken = gallop(left as usize, |j| !past(table.pts_of(*next + j as u32))) as u32;
                if taken > 0 {
                    *next += taken;
                    self.best = at(*next - 1);
                }
            }
        }
    }

    /// The sample behind the last taken, None past the last.
    pub(crate) fn upcoming(&mut self) -> Option<(SampleId, Sample)> {
        match &mut self.seek {
            Seek::Keys(keys) => keys.peek().copied(),
            Seek::Every(every) => every.peek().copied(),
            Seek::Rising { head, next, end } if *next < *end => {
                self.table.to_sample(head, *next);
                let sample = self.table.resolve(self.track, head)?;
                Some((SampleId::new(self.track, head.offset, *next), sample))
            }
            Seek::Rising { .. } => None,
        }
    }
}

/// A track's place in the walk of the file and its next sample there.
#[derive(Clone, Copy, Default)]
struct Front {
    head: Head,
    next: Option<(SampleId, Sample)>,
    /// The ticks of a window of a track held to the pace of the walk, 0 for one that is not.
    span: u64,
    /// The window `next` is presented in, for a track held to the pace.
    window: u64,
    /// It sets the pace, a sparse track is held to it and holds no other back.
    paces: bool,
    /// It ran [`PACE_SLACK`] windows ahead and waits until it is [`PACE_RESUME`] ahead.
    held: bool,
    /// The end of a chunk of the track as summed so far, see [`TrackTable::reaches`].
    summed: Option<Summed>,
}

/// The end of a chunk's samples summed up to sample `k` of it.
#[derive(Clone, Copy)]
struct Summed {
    chunk: u32,
    k: u32,
    end: u64,
}

/// The sizes a check of a gap sums at most, over every track, before it calls the gap taken.
/// What it summed is kept, so a chunk is summed once whatever its size.
const GAP_STEPS: u32 = 1024;

#[cfg(test)]
thread_local! {
    /// Chunks looked up and sizes summed to check gaps on this thread, for a test to bound.
    static GAP_CHECKS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn gap_checks(steps: u64) {
    GAP_CHECKS.with(|count| count.set(count.get() + steps));
}

#[cfg(not(test))]
fn gap_checks(_steps: u64) {}

impl Front {
    fn settle(&mut self) {
        if let (Some((_, sample)), span @ 1..) = (self.next, self.span) {
            self.window = sample.pts().max(0) as u64 / span;
        }
    }
}

/// The walk of every track's samples in file order, a merge of the tracks by offset. The
/// track that leads is kept while its samples stay below every other track's next.
///
/// A paced walk holds a track whose next lies more than [`PACE_SLACK`] windows past the least
/// window of the tracks that set the pace until it is within [`PACE_RESUME`] of it, so those
/// stay within one window more than the slack of each other in time wherever the file stores
/// them, and each takes some windows a turn. It is the walk in file order for a file whose
/// tracks lie within the slack.
#[derive(Clone, Default)]
pub(crate) struct Cursor {
    fronts: Vec<Front>,
    lead: usize,
    /// The least next sample of the tracks that do not lead and may.
    bound: Option<SampleId>,
}

impl Cursor {
    /// At the first sample of the file.
    // Cold path, once per reader and index.
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn new(tables: &[TrackTable]) -> Cursor {
        let front = |(track, table): (usize, &TrackTable)| {
            let mut head = table.first();
            let next = table.kept(track as u16, &mut head);
            Front { head, next, span: 0, window: 0, paces: false, held: false, summed: None }
        };
        let mut cursor =
            Cursor { fronts: tables.iter().enumerate().map(front).collect(), lead: 0, bound: None };
        cursor.elect();
        cursor
    }

    fn elect(&mut self) {
        let pacing = |front: &&Front| front.paces && front.next.is_some();
        let reach = self.fronts.iter().filter(pacing).map(|front| front.window).min();
        // the slowest is never held, it is within any slack of itself
        for front in &mut self.fronts {
            let ahead = |slack: u64| reach.is_some_and(|least| front.window > least + slack);
            let slack = if front.held { PACE_RESUME } else { PACE_SLACK };
            front.held = front.span != 0 && front.next.is_some() && ahead(slack);
        }
        let id = |front: &Front| front.next.filter(|_| !front.held).map(|next| next.0);
        let ids = || self.fronts.iter().enumerate().filter_map(|(t, f)| Some((id(f)?, t)));
        self.lead = ids().min().map_or(0, |least| least.1);
        self.bound = ids().filter(|&(_, t)| t != self.lead).map(|(id, _)| id).min();
    }

    /// Whether a track held to the pace has bytes of a sample from byte `from` up to `to`,
    /// read already or still to be, the track of the sample at `to` too. A range that read
    /// those bytes would read them twice. Each track costs a search of its chunks, and the
    /// sizes summed are at most [`GAP_STEPS`] over all of them.
    pub(crate) fn holds(&mut self, tables: &[TrackTable], gap: (u64, u64)) -> bool {
        let mut budget = GAP_STEPS;
        let mut paced = self.fronts.iter_mut().zip(tables).filter(|(front, _)| front.span != 0);
        paced.any(|(front, table)| table.reaches(gap, &mut front.summed, &mut budget))
    }

    /// No track is held, the walk stands where its tracks were put.
    fn unhold(&mut self) {
        self.fronts.iter_mut().for_each(|front| front.held = false);
        self.elect();
    }

    /// Paces the walk by the tracks `pace` gives the ticks of a window and whether they set
    /// the pace, a track it gives 0 ticks taken as it lies.
    pub(crate) fn pace(&mut self, pace: impl Fn(usize) -> (u64, bool)) {
        for (track, front) in self.fronts.iter_mut().enumerate() {
            let (span, paces) = pace(track);
            (front.span, front.window, front.paces) = (span, 0, paces && span != 0);
            front.settle();
        }
        self.unhold();
    }

    /// Every track over all its legs, for a source that goes back, or over the first alone.
    pub(crate) fn go_back(&mut self, tables: &[TrackTable], every: bool) {
        for (track, (front, table)) in self.fronts.iter_mut().zip(tables).enumerate() {
            table.allow(&mut front.head, every);
            front.next = table.kept(track as u16, &mut front.head);
        }
    }

    /// Each track back at the first of `ids` of it that lies before its next, the others where
    /// they are. The place of a paced walk, which no one sample names. A held track stays held
    /// until it is within the resume of the slowest, the slowest never is.
    pub(crate) fn rewind(&mut self, tables: &[TrackTable], ids: impl Iterator<Item = SampleId>) {
        for id in ids {
            let track = id.track();
            let (Some(front), Some(table)) = (self.fronts.get_mut(track), tables.get(track)) else {
                continue;
            };
            if front.next.is_none_or(|(next, _)| id < next) {
                table.to_id(&mut front.head, id);
                front.next = table.kept(track as u16, &mut front.head);
                front.settle();
            }
        }
        self.elect();
    }

    /// `track` at its first sample at or past `byte`, the others where they are.
    pub(crate) fn seek_track(&mut self, tables: &[TrackTable], track: usize, byte: u64) {
        let (Some(front), Some(table)) = (self.fronts.get_mut(track), tables.get(track)) else {
            return;
        };
        table.to_byte(&mut front.head, byte);
        front.next = table.kept(track as u16, &mut front.head);
        front.settle();
        self.unhold();
    }

    /// The next sample of the file.
    pub(crate) fn peek(&self) -> Option<(SampleId, Sample)> {
        self.fronts.get(self.lead)?.next
    }

    /// The next sample of `track`.
    pub(crate) fn front(&self, track: usize) -> Option<(SampleId, Sample)> {
        self.fronts.get(track)?.next
    }

    /// One track's samples from its next on.
    pub(crate) fn rest<'a>(&self, tables: &'a [TrackTable], track: usize) -> Option<TrackIter<'a>> {
        let (table, front) = (tables.get(track)?, self.fronts.get(track)?);
        Some(TrackIter { table, track: track as u16, head: front.head })
    }

    /// Past the next sample of the file.
    pub(crate) fn advance(&mut self, tables: &[TrackTable]) {
        let (Some(front), Some(table)) = (self.fronts.get_mut(self.lead), tables.get(self.lead))
        else {
            return;
        };
        table.step(&mut front.head);
        front.next = table.kept(self.lead as u16, &mut front.head);
        let window = front.window;
        front.settle();
        let leads = match (front.next, self.bound) {
            (Some((id, _)), Some(bound)) => id < bound,
            (Some(_), None) => true,
            (None, _) => false,
        };
        // a track in a new window may let others in or itself out
        if !leads || front.window != window {
            self.elect();
        }
    }

    /// At the first sample of the file at or past `byte`.
    pub(crate) fn seek_byte(&mut self, tables: &[TrackTable], byte: u64) {
        for (track, (front, table)) in self.fronts.iter_mut().zip(tables).enumerate() {
            table.to_byte(&mut front.head, byte);
            front.next = table.kept(track as u16, &mut front.head);
            front.settle();
        }
        self.unhold();
    }

    /// At sample `id`, each other track at its first behind it in file order.
    pub(crate) fn seek_id(&mut self, tables: &[TrackTable], id: SampleId) {
        for (track, (front, table)) in self.fronts.iter_mut().zip(tables).enumerate() {
            match track.cmp(&id.track()) {
                std::cmp::Ordering::Equal => table.to_id(&mut front.head, id),
                // a track before it at the same offset is before it
                std::cmp::Ordering::Less => {
                    table.to_byte(&mut front.head, id.at().saturating_add(1))
                }
                std::cmp::Ordering::Greater => table.to_byte(&mut front.head, id.at()),
            }
            front.next = table.kept(track as u16, &mut front.head);
            front.settle();
        }
        self.unhold();
    }
}

#[cfg(test)]
// Test fixtures allocate freely.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use crate::mp4::flat;
    use crate::mp4::reader::{Folded, Limits, Tables, flat_of, fold_tables};

    #[test]
    fn a_hint_finds_what_a_search_finds() {
        let keys = [0u32, 4, 4, 9, 20, 21, 50];
        for at in 0..60 {
            let want = keys.iter().filter(|&&k| k <= at).count();
            for start in 0..=keys.len() as u32 + 2 {
                let mut hint = start;
                assert_eq!(upto(keys.len(), |i| keys[i], at, &mut hint), want, "{at} from {start}");
                assert_eq!(hint as usize, want);
            }
        }
        let mut hint = 3;
        assert_eq!(upto(0, |_| 0, 7, &mut hint), 0);
        assert_eq!(bisect(0, |_| true), 0);
        assert_eq!(bisect(5, |i| i < 3), 3);
        for len in 0..40 {
            for want in 0..=len {
                assert_eq!(gallop(len, |i| i < want), want, "of {len}");
            }
        }
    }

    /// A sweep that moves a sample at a time looks at the sample it takes and the one behind, a
    /// seek past many still searches.
    #[test]
    fn a_sweep_of_a_rising_track_looks_at_two_samples_a_step() {
        let sound = Boxes {
            count: 10_000,
            stts: be32(&[1, 10_000, 10]),
            sizes: be32(&[10, 10_000]),
            stsc: be32(&[1, 1, 10_000, 1]),
            offsets: be32(&[1, 100]),
            co64: false,
            group: Group::NONE,
            ctts: None,
            stss: None,
            edits: None,
            kind: TrackKind::Audio,
            primed: true,
            text: false,
            away: Vec::new(),
        };
        let (stbl, ..) = fold_all(&[Some(sound.stbl())], Limits::default()).expect("a track");
        let probes = std::cell::Cell::new(0u32);
        let to = |seeker: &mut Seeker<'_>, bound: i64| {
            let past = |pts: i64| {
                probes.set(probes.get() + 1);
                pts > bound
            };
            seeker.advance(&past, &|_| false);
            seeker.best.map(|(id, _)| i64::from(id.number()))
        };
        let mut seeker = Seeker::new(&stbl[0], 0, false, 0, false);
        for step in 0..10_000 {
            assert_eq!(to(&mut seeker, step * 10), Some(step));
        }
        assert!(probes.replace(0) <= 20_000);
        assert_eq!(to(&mut Seeker::new(&stbl[0], 0, false, 0, false), 90_005), Some(9_000));
        assert!(probes.get() <= 28);
    }

    /// PCM read by the chunk whose edit starts on a sample is sought by a search as well. The walk
    /// counted its samples, so each open and seek of an edited hour took it whole.
    #[test]
    fn edited_pcm_of_a_whole_file_is_searched_and_not_walked() {
        const SAMPLES: u32 = 10_000;
        let entries = SAMPLES * PCM_GROUP;
        for media in [0, 7 * i64::from(PCM_GROUP)] {
            let edit = Edit { start: 0, media, len: i64::MAX };
            let sound = Boxes {
                count: SAMPLES as usize,
                stts: be32(&[1, entries, 1]),
                sizes: be32(&[2, entries]),
                stsc: be32(&[1, 1, entries, 1]),
                offsets: be32(&[1, 100]),
                co64: false,
                group: Group::of(1, 2),
                ctts: None,
                stss: None,
                edits: Some(EditList { edits: vec![edit], ..EditList::default() }),
                kind: TrackKind::Audio,
                primed: false,
                text: false,
                away: Vec::new(),
            };
            let (stbl, ..) = fold_all(&[Some(sound.stbl())], Limits::default()).expect("a track");
            let probes = std::cell::Cell::new(0u32);
            let past = |pts: i64| {
                probes.set(probes.get() + 1);
                pts > 9_000 * i64::from(PCM_GROUP)
            };
            let mut seeker = Seeker::new(&stbl[0], 0, false, 0, false);
            seeker.advance(&past, &|_| false);
            let best = seeker.best.map(|(id, _)| id.number());
            assert_eq!(best, Some(9_000 + (media as u32) / PCM_GROUP));
            assert!(probes.get() <= 28, "{} looks", probes.get());
        }
    }

    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n.max(1)
        }

        fn one_in(&mut self, n: u64) -> bool {
            self.below(n) == 0
        }
    }

    fn be32(words: &[u32]) -> Vec<u8> {
        let mut b = vec![0u8; 4];
        words.iter().for_each(|w| b.extend_from_slice(&w.to_be_bytes()));
        b
    }

    /// The box bodies of one generated track.
    struct Boxes {
        count: usize,
        stts: Vec<u8>,
        sizes: Vec<u8>,
        stsc: Vec<u8>,
        offsets: Vec<u8>,
        co64: bool,
        group: Group,
        ctts: Option<Vec<u8>>,
        stss: Option<Vec<u8>>,
        edits: Option<EditList>,
        kind: TrackKind,
        primed: bool,
        text: bool,
        away: Vec<bool>,
    }

    impl Boxes {
        /// Puts the samples of some of the rows of the `stsc` in another file, at times.
        fn go_away(&mut self, rng: &mut Rng) -> Option<()> {
            let rows = (self.stsc.len() - 8) / 12;
            self.away = (0..rows).map(|_| rng.one_in(3)).collect();
            if rng.one_in(4) && self.away.contains(&true) {
                return Some(());
            }
            self.away.clear();
            None
        }

        fn stbl(&self) -> Stbl<'_> {
            self.stbl_with_stats(None)
        }

        fn stbl_with_stats(&self, size_stats: Option<SizeStats>) -> Stbl<'_> {
            Stbl {
                count: self.count,
                stts: &self.stts,
                sizes: &self.sizes,
                stz2: false,
                size_stats,
                stsc: &self.stsc,
                offsets: &self.offsets,
                co64: self.co64,
                group: self.group,
                ctts: self.ctts.as_deref(),
                stss: self.stss.as_deref(),
                raps: None,
                stps: None,
                edits: self.edits.clone(),
                kind: self.kind,
                primed: self.primed,
                text: self.text,
                entry_rows: Vec::new(),
                away: self.away.clone(),
            }
        }
    }

    /// What a generated track is made of before its chunks are placed.
    struct Plan {
        kind: TrackKind,
        /// The entries each chunk holds.
        per: Vec<u32>,
        /// A size per entry, or one for all.
        sizes: Result<Vec<u32>, u32>,
        group: Group,
        /// The order its chunks lie in the file.
        laid: Vec<usize>,
    }

    impl Plan {
        fn bytes(&self, chunk: usize) -> u64 {
            let first: usize = self.per[..chunk].iter().map(|&n| n as usize).sum();
            match &self.sizes {
                Ok(sizes) => {
                    sizes[first..first + self.per[chunk] as usize].iter().map(|&s| s as u64).sum()
                }
                Err(size) if self.group.is_none() => u64::from(*size) * u64::from(self.per[chunk]),
                Err(_) => {
                    let Group { frames, octets, .. } = self.group;
                    u64::from(self.per[chunk] / frames) * u64::from(octets)
                }
            }
        }
    }

    fn plan(rng: &mut Rng) -> Plan {
        let kind = [TrackKind::Video, TrackKind::Audio, TrackKind::Other][rng.below(3) as usize];
        let pcm = kind == TrackKind::Audio && rng.one_in(4);
        let chunks = 1 + rng.below(30) as usize;
        let mut each = 1 + rng.below(6) as u32;
        let per: Vec<u32> = (0..chunks)
            .map(|_| {
                if rng.one_in(3) {
                    each = rng.below(7) as u32;
                }
                if pcm { each * (1 + rng.below(900) as u32) } else { each }
            })
            .collect();
        let entries: usize = per.iter().map(|&n| n as usize).sum();
        let sizes = match (pcm, rng.one_in(5)) {
            (true, _) => Err(1),
            (false, true) => Err(1 + rng.below(9) as u32),
            (false, false) => Ok((0..entries)
                .map(|_| match rng.below(60) {
                    0 => 70_000 + rng.below(9) as u32,
                    1..=6 => 0,
                    _ => 1 + rng.below(400) as u32,
                })
                .collect()),
        };
        let mut laid: Vec<usize> = (0..chunks).collect();
        if rng.one_in(4) {
            for i in (1..chunks).rev() {
                laid.swap(i, rng.below(i as u64 + 1) as usize);
            }
        }
        let frames = [1, 1, 6, 64, 1152][rng.below(5) as usize];
        let group = if pcm { Group::of(frames, 1 + rng.below(6) as u32) } else { Group::NONE };
        Plan { kind, per, sizes, group, laid }
    }

    /// The edit list of a track of `ticks` media ticks, sometimes one that shows nothing.
    fn edits(rng: &mut Rng, ticks: u64) -> Option<EditList> {
        let mut entries = Vec::new();
        if rng.one_in(3) {
            let segment_duration = 1 + rng.below(40);
            entries.push(ElstEntry { segment_duration, media_time: -1, media_rate: 0x1_0000 });
        }
        let mut media = if rng.one_in(8) { ticks + 50 } else { rng.below(ticks / 2 + 1) };
        for _ in 0..1 + rng.below(3) {
            let segment_duration = if rng.one_in(6) { 0 } else { 1 + rng.below(ticks / 2 + 5) };
            let media_rate = if rng.one_in(12) { 0x2_0000 } else { 0x1_0000 };
            entries.push(ElstEntry { segment_duration, media_time: media as i64, media_rate });
            media += segment_duration + rng.below(30);
        }
        let list = edit::follow(&entries, 1, 1);
        list.map(|list| EditList { divides: rng.one_in(2), ..list })
    }

    /// A movie of up to four tracks, their chunks dealt into the file a byte or more apart,
    /// and the file's length when it is cut. With `collide` one chunk is moved onto another.
    fn movie(rng: &mut Rng, collide: bool) -> (Vec<Boxes>, Option<u64>) {
        let plans: Vec<Plan> = (0..1 + rng.below(4)).map(|_| plan(rng)).collect();
        let mut next = vec![0usize; plans.len()];
        let mut placed: Vec<Vec<u64>> = plans.iter().map(|p| vec![0; p.per.len()]).collect();
        let mut at = if rng.one_in(6) { 1 << 33 } else { 40 + rng.below(100) };
        while let Some(t) = {
            let open: Vec<usize> =
                (0..plans.len()).filter(|&t| next[t] < plans[t].laid.len()).collect();
            (!open.is_empty()).then(|| open[rng.below(open.len() as u64) as usize])
        } {
            let chunk = plans[t].laid[next[t]];
            next[t] += 1;
            placed[t][chunk] = at;
            at += plans[t].bytes(chunk) + 1 + rng.below(9);
        }
        if collide {
            let pick = |rng: &mut Rng| {
                let t = rng.below(placed.len() as u64) as usize;
                (t, rng.below(placed[t].len() as u64) as usize)
            };
            let ((t, chunk), (onto, other)) = (pick(rng), pick(rng));
            placed[t][chunk] = placed[onto][other] + rng.below(3);
        }
        let boxes = plans
            .iter()
            .zip(&placed)
            .map(|(p, offsets)| {
                let entries: usize = p.per.iter().map(|&n| n as usize).sum();
                let mut stts = Vec::new();
                let (mut timed, mut ticks) = (0u64, 0u64);
                let want =
                    if rng.one_in(25) { entries as u64 / 2 } else { entries as u64 + rng.below(4) };
                while timed < want {
                    let (count, delta) = (1 + rng.below(50), 1 + rng.below(40));
                    stts.extend([count as u32, delta as u32]);
                    (timed, ticks) = (timed + count, ticks + count * delta);
                }
                let sizes = match &p.sizes {
                    Ok(sizes) => be32(&[&[0, sizes.len() as u32][..], sizes].concat()),
                    Err(size) => be32(&[*size, entries as u32]),
                };
                let mut stsc: Vec<u32> = Vec::new();
                let skip = p.per.iter().take_while(|&&n| n == 0).count();
                let from = if rng.one_in(2) { skip.min(p.per.len() - 1) } else { 0 };
                for (c, &n) in p.per.iter().enumerate().skip(from) {
                    if c == from || p.per[c - 1] != n || rng.one_in(9) {
                        stsc.extend([c as u32 + 1, n, 1]);
                    }
                }
                let co64 = offsets.iter().any(|&o| o > u64::from(u32::MAX)) || rng.one_in(5);
                let mut chunk_offsets = be32(&[offsets.len() as u32]);
                for &o in offsets {
                    match co64 {
                        true => chunk_offsets.extend_from_slice(&o.to_be_bytes()),
                        false => chunk_offsets.extend_from_slice(&(o as u32).to_be_bytes()),
                    }
                }
                let video = p.kind == TrackKind::Video;
                let audio = p.kind == TrackKind::Audio;
                let (primed, zeros) = (audio && rng.one_in(2), audio && rng.one_in(2));
                let offset_table = if video { !rng.one_in(3) } else { audio && rng.one_in(4) };
                let ctts = offset_table.then(|| {
                    let (mut runs, mut covered) = (Vec::new(), 0u64);
                    let want = if rng.one_in(4) { entries as u64 / 2 } else { entries as u64 };
                    while covered < want {
                        let count = 1 + rng.below(3);
                        let offset = if zeros { 0 } else { rng.below(80) as i32 - 20 };
                        runs.extend([count as u32, offset as u32]);
                        covered += count;
                    }
                    be32(&[&[(runs.len() / 2) as u32][..], &runs].concat())
                });
                let stss = (video && !rng.one_in(4)).then(|| {
                    let keys: Vec<u32> =
                        (1..=entries as u32).filter(|&n| n == 1 || rng.one_in(5)).collect();
                    be32(&[&[keys.len() as u32][..], &keys].concat())
                });
                let count = p.group.most(entries, p.per.len());
                Boxes {
                    count,
                    stts: be32(&[&[(stts.len() / 2) as u32][..], &stts].concat()),
                    sizes,
                    stsc: be32(&[&[(stsc.len() / 3) as u32][..], &stsc].concat()),
                    offsets: chunk_offsets,
                    co64,
                    group: p.group,
                    ctts,
                    stss,
                    edits: if rng.one_in(2) { edits(rng, ticks) } else { None },
                    kind: p.kind,
                    primed,
                    text: p.kind == TrackKind::Other,
                    away: Vec::new(),
                }
            })
            .collect();
        let cut = rng.one_in(3).then(|| at.saturating_sub(rng.below(at.min(4_000) + 1)));
        (boxes, cut)
    }

    fn walked(stbl: &[TrackTable], cursor: &mut Cursor) -> Vec<(SampleId, Sample)> {
        let mut all = Vec::new();
        while let Some(next) = cursor.peek() {
            all.push(next);
            cursor.advance(stbl);
        }
        all
    }

    /// [`fold_tables`] with every track's tables sound, else what is wrong with one.
    fn fold_all(
        stbls: &[Option<Stbl<'_>>],
        limits: Limits,
    ) -> Result<(Vec<TrackTable>, usize, Vec<usize>), Mp4Error> {
        let Folded { stbl, count, unpresented, mut broken, .. } = fold_tables(stbls, limits)?;
        match broken.is_empty() {
            true => Ok((stbl, count, unpresented)),
            false => Err(broken.swap_remove(0).1),
        }
    }

    /// The tables hold what the flat index held, in its order, from any place. Of a movie
    /// with a chunk moved onto another, `collide`, only that both refuse it or hold the same.
    fn same(
        stbls: &[Option<Stbl<'_>>],
        limits: Limits,
        rng: &mut Rng,
        (seed, collide): (u64, bool),
    ) -> usize {
        let (flat, refused) = match (flat::fold(stbls, limits), fold_all(stbls, limits)) {
            (Err(want), Err(got)) => {
                assert_eq!(std::mem::discriminant(&want), std::mem::discriminant(&got), "{seed}");
                return 0;
            }
            (Ok(_), Err(e)) => panic!("seed {seed}, only the tables refuse, {e}"),
            // the flat index refuses a movie that shares octets, the tables hold each track's once
            (Err(Mp4Error::Inconsistent("samples overlap in the file")), Ok((stbl, count, _))) => {
                let all = walked(&stbl, &mut Cursor::new(&stbl));
                assert_eq!(all.len(), count, "seed {seed}");
                assert!(all.is_sorted_by_key(|a| a.1.offset()), "seed {seed}");
                let mut ends = vec![0u64; stbl.len()];
                for (_, s) in all.iter().filter(|a| a.1.size() != 0) {
                    assert!(s.offset() >= ends[s.track()], "seed {seed}, a track over itself");
                    ends[s.track()] = s.offset() + u64::from(s.size());
                }
                jumps(&stbl, &all, rng, seed);
                return 0;
            }
            (Err(e), Ok(_)) => panic!("seed {seed}, only the flat index refuses, {e}"),
            (Ok(flat), Ok((stbl, count, unpresented))) => {
                let refused: Vec<usize> = flat.1.iter().map(|r| r.0).collect();
                assert_eq!(unpresented, refused, "seed {seed}");
                assert_eq!(count, flat.0.len(), "seed {seed}");
                (flat.0, stbl)
            }
        };
        let stbl = refused;
        let mut cursor = Cursor::new(&stbl);
        let all = walked(&stbl, &mut cursor);
        let samples: Vec<Sample> = all.iter().map(|a| a.1).collect();
        // Samples of no bytes at one offset went by their decode times, which an edit list
        // may turn or make one. The tables keep the order they are stored in.
        let (mut by_time, mut flat) = (samples.clone(), flat);
        by_time.sort_by_key(|s| (s.place, s.dts, s.size()));
        flat.sort_by_key(|s| (s.place, s.dts, s.size()));
        assert!(by_time == flat, "seed {seed}\n got {samples:?}\nwant {flat:?}");
        let flat = samples;
        if !collide {
            jumps(&stbl, &all, rng, seed);
        }
        flat.len()
    }

    /// A walk of `all` taken up at any byte or sample goes on as it did from there.
    fn jumps(stbl: &[TrackTable], all: &[(SampleId, Sample)], rng: &mut Rng, seed: u64) {
        let mut cursor = Cursor::new(stbl);
        let flat: Vec<Sample> = all.iter().map(|a| a.1).collect();
        assert!(all.is_sorted_by_key(|a| a.0), "seed {seed}, the ids rise");
        let Some(last) = flat.last() else { return };
        for _ in 0..6 {
            let byte = flat[0].offset().saturating_sub(3)
                + rng.below(last.offset() - flat[0].offset() + 9);
            let from = flat.partition_point(|s| s.offset() < byte);
            cursor.seek_byte(stbl, byte);
            let rest: Vec<Sample> = walked(stbl, &mut cursor).iter().map(|a| a.1).collect();
            assert!(rest == flat[from..], "seed {seed}, from byte {byte}");
            let at = rng.below(all.len() as u64) as usize;
            cursor.seek_id(stbl, all[at].0);
            // a few on and back again, as a plan that asked too far
            (0..rng.below(6)).for_each(|_| cursor.advance(stbl));
            cursor.seek_id(stbl, all[at].0);
            assert!(walked(stbl, &mut cursor) == all[at..], "seed {seed}, from sample {at}");
        }
        for (t, table) in stbl.iter().enumerate() {
            let own: Vec<(SampleId, Sample)> =
                all.iter().copied().filter(|a| a.1.track() == t).collect();
            assert!(TrackIter::new(table, t).collect::<Vec<_>>() == own, "seed {seed}, track {t}");
            let Some(&(id, s)) = own.get(rng.below(own.len() as u64 + 1) as usize) else {
                continue;
            };
            let from = own.iter().position(|a| a.0 == id).unwrap_or(0);
            let rest: Vec<_> = TrackIter::new(table, t).beside(id, id.number()).collect();
            assert!(rest == own[from..], "seed {seed}, track {t} from sample {}", id.number());
            let from = own.partition_point(|a| a.1.offset() < s.offset());
            let rest: Vec<_> = TrackIter::new(table, t).at_byte(s.offset()).collect();
            assert!(rest == own[from..], "seed {seed}, track {t} from byte {}", s.offset());
        }
        for (t, table) in stbl.iter().enumerate() {
            seeks((table, t), false, all, rng, seed);
        }
        paced((stbl, false), all, rng, seed);
    }

    /// A walk paced by windows wider than the file is the walk in file order. One paced by
    /// narrow windows takes every sample once, each track's in its order, a pacing track's at
    /// most the slack past the next of every other, and goes on from any place it stood once
    /// the samples it gave past it are given back, as a plan that unplans does.
    fn paced(
        (stbl, every): (&[TrackTable], bool),
        all: &[(SampleId, Sample)],
        rng: &mut Rng,
        seed: u64,
    ) {
        let start = || {
            let mut cursor = Cursor::new(stbl);
            cursor.go_back(stbl, every);
            cursor
        };
        let mut cursor = start();
        cursor.pace(|track| (u64::MAX, track % 2 == 0));
        assert!(walked(stbl, &mut cursor) == all, "seed {seed}, wide windows");
        // some tracks taken as they lie, some held to the pace and not setting it
        let paces: Vec<(u64, bool)> = (0..stbl.len())
            .map(|_| match rng.below(4) {
                0 => (0, false),
                1 => (1 + rng.below(300), false),
                _ => (1 + rng.below(300), true),
            })
            .collect();
        let window = |sample: &Sample| sample.pts().max(0) as u64 / paces[sample.track()].0.max(1);
        let own = |track: usize| -> Vec<(SampleId, Sample)> {
            all.iter().copied().rev().filter(|taken| taken.1.track() == track).collect()
        };
        let check = |taken: &[(SampleId, Sample)], what: &str| {
            let mut left: Vec<Vec<(SampleId, Sample)>> = (0..stbl.len()).map(own).collect();
            for &(id, sample) in taken {
                let track = sample.track();
                let next = left[track].pop().map(|taken| taken.0);
                assert_eq!(next, Some(id), "seed {seed}, {what}, track {track} in order");
                let behind = (0..stbl.len())
                    .filter(|&other| other != track && paces[other].1)
                    .filter_map(|other| left[other].last().map(|ahead| window(&ahead.1)))
                    .min();
                if let Some(least) = behind.filter(|_| paces[track].0 != 0) {
                    let ran = window(&sample) > least + PACE_SLACK;
                    assert!(!ran, "seed {seed}, {what}, track {track} ran ahead at {id:?}");
                }
            }
            assert!(left.iter().all(Vec::is_empty), "seed {seed}, {what}, every sample once");
        };
        let mut cursor = start();
        cursor.pace(|track| paces[track]);
        check(&walked(stbl, &mut cursor), "walked");
        for _ in 0..4 {
            let at = rng.below(all.len() as u64 + 1) as usize;
            let mut cursor = start();
            cursor.pace(|track| paces[track]);
            let mut taken = Vec::new();
            for _ in 0..at {
                taken.extend(cursor.peek());
                cursor.advance(stbl);
            }
            let mut ahead = Vec::new();
            for _ in 0..rng.below(40) {
                ahead.extend(cursor.peek().map(|next| next.0));
                cursor.advance(stbl);
            }
            cursor.rewind(stbl, ahead.into_iter());
            taken.extend(walked(stbl, &mut cursor));
            check(&taken, &format!("back at {at}"));
        }
    }

    /// Two tracks of a sample a tick stored one behind the other, paced by windows of a tick. A
    /// track that ran the slack ahead waits until it is within the resume of the other, so
    /// each takes the slack less the resume and one a turn, not one sample.
    #[test]
    fn a_held_track_waits_until_it_is_near_the_slowest() {
        const N: u32 = 200;
        let track = |at: u32| Boxes {
            count: N as usize,
            stts: be32(&[1, N, 1]),
            sizes: be32(&[10, N]),
            stsc: be32(&[1, 1, N, 1]),
            offsets: be32(&[1, at]),
            co64: false,
            group: Group::NONE,
            ctts: None,
            stss: None,
            edits: None,
            kind: TrackKind::Audio,
            primed: true,
            text: false,
            away: Vec::new(),
        };
        let boxes = [track(100), track(100 + 10 * N)];
        let stbls: Vec<Option<Stbl<'_>>> = boxes.iter().map(|boxed| Some(boxed.stbl())).collect();
        let (stbl, ..) = fold_all(&stbls, Limits::default()).expect("two tracks");
        let mut cursor = Cursor::new(&stbl);
        cursor.pace(|_| (1, true));
        let order = walked(&stbl, &mut cursor);
        assert_eq!(order.len(), 2 * N as usize);
        let mut turns: Vec<(usize, u64)> = Vec::new();
        for (_, sample) in &order {
            match turns.last_mut() {
                Some(turn) if turn.0 == sample.track() => turn.1 += 1,
                _ => turns.push((sample.track(), 1)),
            }
        }
        let each = PACE_SLACK - PACE_RESUME + 1;
        assert_eq!(turns[0], (0, PACE_SLACK + 1), "the first runs the slack");
        let middle = &turns[1..turns.len() - 2];
        assert!(middle.iter().all(|turn| turn.1 == each), "{turns:?}");
    }

    /// Rows past the samples, an entry there is none of and a group too large to be one of
    /// random access points add nothing and cost nothing.
    #[test]
    fn a_rap_group_joins_the_sync_samples_it_does_not_repeat() {
        let row = |count: u32, entry: u32| {
            let mut row = [0u8; 8];
            row[..4].copy_from_slice(&count.to_be_bytes());
            row[4..].copy_from_slice(&entry.to_be_bytes());
            row
        };
        let join = |rows: &[[u8; 8]], samples: usize| {
            let mut sync: Box<[u32]> = [1, 5].into();
            let open = join_raps(&mut sync, RapGroup { rows, entries: 2 }, samples);
            (sync.to_vec(), open)
        };
        let rows = [row(2, 0), row(1, 1), row(1, 3), row(1, 2), row(1, 0), row(u32::MAX, 1)];
        assert_eq!(join(&rows, 8), (vec![1, 3, 5, 7, 8], vec![3, 7, 8]));
        assert_eq!(join(&[row(6, 0)], 8), (vec![1, 5], vec![]), "the rest are of none");
        assert_eq!(join(&[row(u32::MAX, 1); 4], MAX_RAPS + 1), (vec![1, 5], vec![]));
    }

    /// An edit that shows a picture leading an open point needs the group before the point, one
    /// that starts at the point does not. By the runs, and by the walk a chunk outside the file
    /// calls for.
    #[test]
    fn an_edit_at_a_picture_that_leads_an_open_point_starts_at_the_key_before() {
        let shown = [0i32, 1, 4, 2, 3, 5, 6, 9, 7, 8];
        let late: Vec<u32> =
            (0..).zip(shown).flat_map(|(n, at)| [1, ((at - n) * 10) as u32]).collect();
        let rows: Vec<[u8; 8]> =
            (0..10u8).map(|n| [0, 0, 0, 1, 0, 0, 0, u8::from(n == 2 || n == 7)]).collect();
        for (media, cut, from) in [(70, false, 2), (90, false, 7), (70, true, 2), (90, true, 7)] {
            let mut chunks: Vec<u32> = (0..10).map(|n| 100 + 10 * n).collect();
            if cut {
                chunks[3] = 10_000;
            }
            let entry = ElstEntry { segment_duration: 0, media_time: media, media_rate: 0x1_0000 };
            let video = Boxes {
                count: 10,
                stts: be32(&[1, 10, 10]),
                sizes: be32(&[10, 10]),
                stsc: be32(&[1, 1, 1, 1]),
                offsets: be32(&[&[10][..], &chunks].concat()),
                co64: false,
                group: Group::NONE,
                ctts: Some(be32(&[&[10][..], &late].concat())),
                stss: Some(be32(&[1, 1])),
                edits: edit::follow(&[entry], 1, 1),
                kind: TrackKind::Video,
                primed: true,
                text: false,
                away: Vec::new(),
            };
            let raps = Some(RapGroup { rows: &rows, entries: 1 });
            let limits = Limits { file_len: Some(5_000), ..Limits::default() };
            let folded = fold_all(&[Some(Stbl { raps, ..video.stbl() })], limits);
            let (stbl, ..) = folded.expect("a track");
            let first = TrackIter::new(&stbl[0], 0).next().expect("a sample");
            assert_eq!(first.0.number(), from, "{media} {cut}");
            assert!(first.1.sync());
        }
    }

    /// Ten pictures 10 ticks and 10 octets apart from octet 100 on, shown in the order `shown`.
    fn pictures(shown: [i32; 10], stss: &[u32], from: Option<i64>) -> Boxes {
        let late: Vec<u32> =
            (0..).zip(shown).flat_map(|(n, at)| [1, ((at - n) * 10) as u32]).collect();
        let edit = |media_time| ElstEntry { segment_duration: 0, media_time, media_rate: 0x1_0000 };
        Boxes {
            count: 10,
            stts: be32(&[1, 10, 10]),
            sizes: be32(&[10, 10]),
            stsc: be32(&[1, 1, 10, 1]),
            offsets: be32(&[1, 100]),
            co64: false,
            group: Group::NONE,
            ctts: Some(be32(&[&[10][..], &late].concat())),
            stss: Some(be32(&[&[stss.len() as u32][..], stss].concat())),
            edits: from.and_then(|media| edit::follow(&[edit(media)], 1, 1)),
            kind: TrackKind::Video,
            primed: true,
            text: false,
            away: Vec::new(),
        }
    }

    /// Without a `rap ` group a picture shown ahead of the key before it tells that the point is
    /// open. An edit at such a one starts at the key before, as [`flat`] has it too.
    #[test]
    fn an_edit_at_a_picture_shown_ahead_of_its_key_starts_at_the_key_before() {
        let shown = [0i32, 1, 4, 2, 3, 5, 6, 9, 7, 8];
        for (media, from) in [(20, 0), (40, 2), (70, 2), (90, 7)] {
            let stbls = [Some(pictures(shown, &[1, 3, 8], Some(media)))];
            let stbls: Vec<_> = stbls.iter().map(|b| b.as_ref().map(Boxes::stbl)).collect();
            assert!(same(&stbls, Limits::default(), &mut Rng(1), (media as u64, false)) > 0);
            let (stbl, ..) = fold_all(&stbls, Limits::default()).expect("a track");
            let first = TrackIter::new(&stbl[0], 0).next().expect("a sample");
            assert_eq!(first.0.number(), from, "{media}");
        }
    }

    /// The `stps` of QuickTime names the open points `stss` leaves out.
    #[test]
    fn the_partial_sync_samples_of_quicktime_are_random_access_points() {
        let video = pictures([0, 1, 4, 2, 3, 5, 6, 9, 7, 8], &[1], Some(70));
        let stps = be32(&[2, 3, 8]);
        let stbl = Stbl { stps: Some(&stps), ..video.stbl() };
        let (stbl, ..) = fold_all(&[Some(stbl)], Limits::default()).expect("a track");
        let keys: Vec<u32> = Keys::new(&stbl[0], 0, 0, false).map(|(id, _)| id.number()).collect();
        assert_eq!(keys, [2, 7]);
    }

    /// An `stss` that names no sample leaves no landing, so a seek takes the sample at its point.
    #[test]
    fn a_seek_in_a_video_track_without_a_sync_sample_lands_on_any() {
        for stss in [&[][..], &[0], &[11, 12]] {
            let video = pictures([0, 1, 2, 3, 4, 5, 6, 7, 8, 9], stss, None);
            let numbered_from_0 = stss == [0];
            let (stbl, ..) = fold_all(&[Some(video.stbl())], Limits::default()).expect("a track");
            assert_eq!(stbl[0].keyless(), !numbered_from_0, "{stss:?}");
            let mut seeker = Seeker::new(&stbl[0], 0, true, 0, false);
            seeker.advance(&|pts| pts > 55, &|_| false);
            let best = seeker.best.map(|(id, _)| id.number());
            assert_eq!(best, Some(if numbered_from_0 { 0 } else { 5 }), "{stss:?}");
        }
        // the one it names is in another file
        let video = Boxes {
            stsc: be32(&[2, 1, 5, 2, 2, 5, 1]),
            offsets: be32(&[2, 100, 150]),
            away: vec![true, false],
            ..pictures([0, 1, 2, 3, 4, 5, 6, 7, 8, 9], &[1], None)
        };
        let (stbl, ..) = fold_all(&[Some(video.stbl())], Limits::default()).expect("a track");
        assert!(stbl[0].keyless());
        assert_eq!(Keys::new(&stbl[0], 0, 0, false).count(), 0);
    }

    /// Negative deltas correct a drift, FFmpeg gives such a sample one tick and takes the ticks
    /// off the next that has them. Read unsigned one is a jump of hours.
    #[test]
    fn a_negative_stts_delta_is_one_tick_the_next_makes_up_for() {
        let video = Boxes {
            stts: be32(&[3, 4, 10, 1, -5i32 as u32, 5, 10]),
            ..pictures([0, 1, 2, 3, 4, 5, 6, 7, 8, 9], &[1], None)
        };
        let video = Boxes { ctts: None, ..video };
        let (stbl, ..) = fold_all(&[Some(video.stbl())], Limits::default()).expect("a track");
        let dts: Vec<i64> = TrackIter::new(&stbl[0], 0).map(|(_, s)| s.dts()).collect();
        assert_eq!(dts, [0, 10, 20, 30, 40, 41, 50, 59, 68, 77]);
    }

    /// Sync samples are numbered from 1, a 0 in `stss` names no sample.
    #[test]
    fn the_keys_before_a_sample_leave_out_a_sync_entry_of_0() {
        let video = Boxes {
            count: 8,
            stts: be32(&[1, 8, 1]),
            sizes: be32(&[10, 8]),
            stsc: be32(&[1, 1, 8, 1]),
            offsets: be32(&[1, 100]),
            co64: false,
            group: Group::NONE,
            ctts: None,
            stss: Some(be32(&[3, 0, 1, 5])),
            edits: None,
            kind: TrackKind::Video,
            primed: true,
            text: false,
            away: Vec::new(),
        };
        let (stbl, ..) = fold_all(&[Some(video.stbl())], Limits::default()).expect("a track");
        assert_eq!(stbl[0].keys_before(5).collect::<Vec<_>>(), [4, 0]);
    }

    /// The bytes before each picture of a file of all its audio in one chunk ahead of pictures
    /// a chunk each a byte apart are checked by a search of the chunks of each track, the audio
    /// chunk summed once, not walked again for every picture.
    #[test]
    fn a_gap_is_checked_by_chunks_and_a_large_chunk_is_summed_once() {
        const N: u32 = 20_000;
        let sizes: Vec<u32> = (0..N).map(|nth| 1 + nth % 7).collect();
        let audio_bytes: u32 = sizes.iter().sum();
        let audio = Boxes {
            count: N as usize,
            stts: be32(&[1, N, 1]),
            sizes: be32(&[&[0, N][..], &sizes].concat()),
            stsc: be32(&[1, 1, N, 1]),
            offsets: be32(&[1, 100]),
            co64: false,
            group: Group::NONE,
            ctts: None,
            stss: None,
            edits: None,
            kind: TrackKind::Audio,
            primed: true,
            text: false,
            away: Vec::new(),
        };
        let first = 100 + audio_bytes;
        let chunks: Vec<u32> = (0..N).map(|nth| first + nth * 11).collect();
        let video = Boxes {
            count: N as usize,
            stts: be32(&[1, N, 1]),
            sizes: be32(&[10, N]),
            stsc: be32(&[1, 1, 1, 1]),
            offsets: be32(&[&[N][..], &chunks].concat()),
            co64: false,
            group: Group::NONE,
            ctts: None,
            stss: None,
            edits: None,
            kind: TrackKind::Video,
            primed: true,
            text: false,
            away: Vec::new(),
        };
        let boxes = [audio, video];
        let stbls: Vec<Option<Stbl<'_>>> = boxes.iter().map(|boxed| Some(boxed.stbl())).collect();
        let (stbl, count, _) = fold_all(&stbls, Limits::default()).expect("two tracks");
        assert_eq!(count, 2 * N as usize);
        let mut cursor = Cursor::new(&stbl);
        cursor.pace(|_| (50, true));
        let before = GAP_CHECKS.with(std::cell::Cell::get);
        let (mut gaps, mut clear, mut last) = (0u64, 0u64, None::<Sample>);
        while let Some((_, sample)) = cursor.peek() {
            cursor.advance(&stbl);
            if let Some(end) = last.map(|prior| prior.offset() + u64::from(prior.size()))
                && end < sample.offset()
            {
                gaps += 1;
                clear += u64::from(!cursor.holds(&stbl, (end, sample.offset())));
            }
            last = Some(sample);
        }
        let steps = GAP_CHECKS.with(std::cell::Cell::get) - before;
        assert!(gaps > u64::from(N) / 2 && clear + 4 > u64::from(N) / 2, "{gaps} gaps, {clear}");
        assert!(steps < 32 * u64::from(2 * N), "{steps} steps for {gaps} gaps");
    }

    /// The sync samples, the sizes and the landings of a seek come out of the lists and the
    /// searches as they come out of the walk of every sample.
    fn seeks(
        (table, t): (&TrackTable, usize),
        every: bool,
        all: &[(SampleId, Sample)],
        rng: &mut Rng,
        seed: u64,
    ) {
        let own: Vec<(SampleId, Sample)> =
            all.iter().copied().filter(|a| a.1.track() == t).collect();
        let floor = match own.get(rng.below(own.len() as u64 + 1) as usize) {
            Some((_, s)) if rng.one_in(2) => s.at() + rng.below(3),
            _ => 0,
        };
        let from = own.partition_point(|a| a.1.at() < floor);
        let keys: Vec<_> = own[from..].iter().copied().filter(|a| a.1.sync()).collect();
        assert!(
            Keys::new(table, t, floor, every).collect::<Vec<_>>() == keys,
            "seed {seed}, track {t} keys"
        );
        let stride = 1 + rng.below(5) as usize;
        let thinned: Vec<_> = keys.iter().copied().step_by(stride).collect();
        let stepped: Vec<_> = Keys::new(table, t, floor, every).step_by(stride).collect();
        assert!(stepped == thinned, "seed {seed}, track {t} every {stride}th key");
        if let Some(n) = Keys::new(table, t, floor, every).len() {
            assert_eq!(n, keys.len(), "seed {seed}, track {t}");
        }
        if let Some(sizes) = table.sizes().filter(|_| !every) {
            let want: Vec<u32> = own.iter().map(|a| a.1.size()).collect();
            assert!(sizes.collect::<Vec<_>>() == want, "seed {seed}, track {t} sizes");
        }
        let skip = |id: SampleId| id.number() % 7 == 3;
        let (low, high) = own.iter().fold((0, 0), |(l, h), a| (l.min(a.1.pts()), h.max(a.1.pts())));
        let mut bounds: Vec<i64> =
            (0..5).map(|_| low - 2 + rng.below((high - low) as u64 + 5) as i64).collect();
        bounds.sort_unstable();
        for only_keys in [false, true] {
            let mut seeker = Seeker::new(table, t, only_keys, floor, every);
            let mut rest = own[from..].iter().copied().peekable();
            let (mut first, mut best) = (None, None);
            for &bound in &bounds {
                while let Some(&(id, s)) = rest.peek() {
                    if only_keys && !table.keyless() && (!s.sync() || skip(id)) {
                        rest.next();
                        continue;
                    }
                    first.get_or_insert((id, s));
                    if s.pts() > bound {
                        break;
                    }
                    best = Some((id, s));
                    rest.next();
                }
                seeker.advance(&|pts| pts > bound, &skip);
                let got = (seeker.first, seeker.best);
                assert!(
                    got == (first, best),
                    "seed {seed}, track {t}, keys {only_keys}, to {bound}"
                );
            }
        }
    }

    #[test]
    fn generated_tables_hold_what_the_flat_index_held() {
        let (mut total, mut refused) = (0usize, 0usize);
        let (mut rising, mut listed, mut gone) = (0usize, 0usize, 0usize);
        for seed in 1..=1_500u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let collide = seed % 6 == 0;
            let (mut boxes, file_len) = movie(&mut rng, collide);
            gone += boxes.iter_mut().filter_map(|one| one.go_away(&mut rng)).count();
            let keep: Vec<bool> = (0..boxes.len()).map(|_| !rng.one_in(12)).collect();
            let stbls_none: Vec<Option<Stbl<'_>>> = boxes
                .iter()
                .zip(&keep)
                .map(|(box_item, &kept)| kept.then(|| box_item.stbl()))
                .collect();
            let stbls_stats: Vec<Option<Stbl<'_>>> = boxes
                .iter()
                .zip(&keep)
                .map(|(box_item, &kept)| {
                    kept.then(|| {
                        let stats = crate::mp4::reader::sizes_stats(&box_item.sizes, false);
                        box_item.stbl_with_stats(stats)
                    })
                })
                .collect();
            let limits = Limits { file_len, ..Limits::default() };
            let n_none = same(&stbls_none, limits, &mut rng, (seed, collide));
            let n_stats = same(&stbls_stats, limits, &mut rng, (seed, collide));
            assert_eq!(n_none, n_stats, "seed {seed} stats vs recomputed mismatch");
            (total, refused) = (total + n_stats, refused + usize::from(n_stats == 0));
            if let Some((stbl, ..)) = fold_all(&stbls_stats, limits).ok().filter(|_| n_stats > 0) {
                rising += stbl.iter().filter(|t| t.rising().is_some() && t.total > 0).count();
                listed += stbl.iter().filter(|t| t.sync.is_some() && t.by_offset.is_none()).count();
            }
        }
        assert!(total > 100_000 && refused < 800, "{total} samples, {refused} movies without");
        assert!(gone > 200, "{gone} tracks partly in another file");
        assert!(
            rising > 200 && listed > 200,
            "{rising} tracks searched, {listed} with listed keys"
        );
    }

    /// An edit list of up to 12 edits that mostly goes back, short edits and open ones too.
    fn edits_back(rng: &mut Rng, ticks: u64) -> Option<EditList> {
        let entries: Vec<ElstEntry> = (0..2 + rng.below(11))
            .map(|_| {
                let media = if rng.one_in(9) { ticks + 9 } else { rng.below(ticks + 1) };
                let segment_duration = match rng.below(12) {
                    0 => 0,
                    1..=5 => 1 + rng.below(90),
                    _ => 1 + rng.below(ticks + 1),
                };
                let media_time = if rng.one_in(9) { -1 } else { media as i64 };
                ElstEntry { segment_duration, media_time, media_rate: 0x1_0000 }
            })
            .collect();
        edit::follow(&entries, 1, 1)
    }

    /// Each run of edits that goes forward gives what the flat index holds of it alone, one
    /// behind the other, from any place and in step with the other tracks. The track behind such
    /// a run as far as it goes where the bounds end it.
    #[test]
    fn generated_edits_that_go_back_give_each_run_as_if_it_were_alone() {
        let (mut again, mut ended, mut unordered, mut shared) = (0usize, 0usize, 0usize, 0usize);
        let mut early = 0usize;
        for seed in 1..=3_000u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let collide = seed % 3 == 0;
            let (mut boxes, file_len) = movie(&mut rng, collide);
            for one in &mut boxes {
                one.go_away(&mut rng);
                let ends = decoded_ticks(&one.stts, one.count.max(1));
                one.edits = if rng.one_in(5) { None } else { edits_back(&mut rng, ends) };
            }
            let limits = Limits { file_len, ..Limits::default() };
            let stbls: Vec<Option<Stbl<'_>>> = boxes.iter().map(|one| Some(one.stbl())).collect();
            let Ok(Folded { mut stbl, room, .. }) = fold_tables(&stbls, limits) else { continue };
            let mut all = Vec::new();
            let mut room = if rng.one_in(3) { Room::of(Some(rng.below(9_000))) } else { room };
            for (t, one) in boxes.iter().enumerate() {
                let first = TrackIter::new(&stbl[t], t);
                all.extend(first);
                let Some(list) = one.edits.as_ref().filter(|list| !list.again.is_empty()) else {
                    continue;
                };
                let Some(mut played) = stbl[t].again(one.kind, list, &room) else { continue };
                while played.next_at().is_some()
                    && stbl[t].follow_run(&mut played, &mut room).is_ok()
                {}
                let whole = played.next_at().is_none();
                let end = if rng.one_in(3) { rng.below(list.shown_end + 40) } else { u64::MAX };
                let stopped = stbl[t].play_again(played, end, (1, 1));
                assert!(whole || stopped.is_some(), "seed {seed}, track {t}");
                let listed = edit::until((&list.again, &list.again_at), end, (1, 1));
                early += usize::from(listed != list.again);
                let mut want: Vec<Sample> = Vec::new();
                for (leg, run) in (1..).zip(edit::runs(&listed).filter_map(|run| {
                    let edits = Some(EditList { edits: run.to_vec(), ..list.clone() });
                    // sound keeps what each edit splits, as captions do what is up
                    let text =
                        one.text || one.kind == TrackKind::Audio && stbl[t].offsets.len() < 2;
                    let run = Stbl { edits, primed: false, text, ..one.stbl() };
                    let (samples, refused) = flat::fold(&[Some(run)], limits).ok()?;
                    (refused.is_empty() && !samples.is_empty()).then_some(samples)
                })) {
                    want.extend(run.into_iter().map(|mut sample| {
                        sample.place += t as u64;
                        sample.put_in(leg);
                        sample
                    }));
                }
                let mut got = TrackIter::new(&stbl[t], t).every(true).collect::<Vec<_>>();
                got.retain(|(id, _)| id.leg() > 0);
                assert!(got.is_sorted_by_key(|taken| taken.0), "seed {seed}, track {t}");
                let mut of = got.iter().map(|(_, sample)| *sample).collect::<Vec<_>>();
                // those of no octets lie by their times in the flat index
                of.sort_by_key(|s| (s.place, s.dts, s.size()));
                want.sort_by_key(|s| (s.place, s.dts, s.size()));
                let followed = matches!(stbl[t].edits, Edits::Legs(_));
                // the first run left out chunks a later one shares, that one alone is refused
                let cut = collide && !stbl[t].prefix;
                shared += usize::from(followed && collide && !cut);
                match whole {
                    _ if cut => {}
                    true => {
                        assert!(of == want, "seed {seed}, track {t}\n got {of:?}\nwant {want:?}")
                    }
                    false => assert!(want.starts_with(&of), "seed {seed}, track {t}"),
                }
                assert_eq!(followed, !of.is_empty(), "seed {seed}, track {t}");
                again += usize::from(followed);
                unordered += usize::from(followed && stbl[t].by_offset.is_some());
                ended += usize::from(followed && !whole);
                all.extend(got);
            }
            all.sort_unstable_by_key(|taken| taken.0);
            if all.is_empty() {
                continue;
            }
            // samples of no octets are in no order where chunks lie in each other
            let ordered = |table: &TrackTable| !collide || !table.has_zero;
            for (t, table) in stbl.iter().enumerate().filter(|(_, table)| ordered(table)) {
                seeks((table, t), true, &all, &mut rng, seed);
                // a chunk of another run may start between a place and its chunk, one stated to
                // hold nothing is not looked past
                let bare = (0..table.live).any(|chunk| {
                    table.chunk(chunk, &mut 0).is_some_and(|at| at.count == 0)
                        && table.cuts.binary_search(&(chunk, 0)).is_err()
                });
                let own = all.iter().filter(|(_, s)| collide && !bare && s.track() == t);
                for taken in own.step_by(1 + rng.below(4) as usize) {
                    let at = TrackIter::new(table, t).every(true).at_byte(taken.1.at()).next();
                    assert!(at == Some(*taken), "seed {seed}, track {t} at {:?}", taken.0);
                }
            }
            if collide {
                continue;
            }
            paced((&stbl, true), &all, &mut rng, seed);
            // it goes back over the first run alone again
            let mut cursor = Cursor::new(&stbl);
            let first = walked(&stbl, &mut cursor);
            cursor.go_back(&stbl, true);
            cursor.seek_byte(&stbl, all[rng.below(all.len() as u64) as usize].1.at());
            cursor.go_back(&stbl, false);
            cursor.seek_byte(&stbl, 0);
            assert!(walked(&stbl, &mut cursor) == first, "seed {seed}");
            assert!(first.iter().all(|(id, _)| id.leg() == 0), "seed {seed}");
        }
        let told = format!(
            "{again} tracks go back, {ended} not to the end, {early} cut early, {unordered} unordered, {shared} beside shared octets"
        );
        assert!(
            again > 2_000 && ended > 50 && early > 300 && unordered > 200 && shared > 300,
            "{told}"
        );
    }

    /// The legs `edits` make of a track of `one` in a file that bounds no octets.
    fn legs_of(one: &Boxes, edits: &[(u64, i64)]) -> (usize, bool) {
        let entries: Vec<ElstEntry> = (edits.iter())
            .map(|&(segment_duration, media_time)| ElstEntry {
                segment_duration,
                media_time,
                media_rate: 0x1_0000,
            })
            .collect();
        let list = edit::follow(&entries, 1, 1).expect("a list");
        let stbls = [Some(Stbl { edits: Some(list.clone()), ..one.stbl() })];
        let limits = Limits { file_len: Some(1 << 40), ..Limits::default() };
        let Folded { mut stbl, mut room, .. } = fold_tables(&stbls, limits).expect("tables");
        let mut again = stbl[0].again(one.kind, &list, &room).expect("edits that go back");
        while again.next_at().is_some() && stbl[0].follow_run(&mut again, &mut room).is_ok() {}
        let ended = stbl[0].play_again(again, u64::MAX, (1, 1)).is_some();
        (usize::from(stbl[0].last_leg()) + 1, ended)
    }

    /// Samples of few octets are bounded by their number, and edits of few samples by what it
    /// costs to find them.
    #[test]
    fn edits_that_go_back_are_bounded_by_the_samples_of_their_track() {
        const COUNT: u32 = 20_000;
        let one = |per: u32, offsets: Vec<u32>| Boxes {
            count: COUNT as usize,
            stts: be32(&[1, COUNT, 1]),
            sizes: be32(&[1, COUNT]),
            stsc: be32(&[1, 1, per, 1]),
            offsets: be32(&[&[offsets.len() as u32][..], &offsets].concat()),
            ctts: None,
            stss: None,
            kind: TrackKind::Audio,
            ..pictures([0; 10], &[], None)
        };
        let whole = vec![(u64::from(COUNT), 0); 100];
        assert_eq!(legs_of(&one(COUNT, vec![100]), &whole), (1 + 4, true));
        assert_eq!(legs_of(&one(COUNT, vec![100]), &whole[..5]), (5, false));
        // every chunk is looked at for where the few samples of an edit lie
        let backwards = one(1, (0..COUNT).rev().map(|at| 100 + at).collect());
        let few = vec![(1, 7); 100];
        assert_eq!(legs_of(&backwards, &few), (1 + 15, true));
    }

    /// Of generated audio without priming, the delay read off the runs alone is the one the
    /// folded tables declare, but where a `ctts` of a track of a sample an entry moves its times.
    #[test]
    fn generated_audio_declares_off_its_runs_the_delay_its_folded_tables_declare() {
        let (mut compared, mut split) = (0usize, [0usize; 2]);
        for seed in 1..=5_000u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let (boxes, _) = movie(&mut rng, false);
            for track_box in boxes.iter().filter(|b| b.kind == TrackKind::Audio && !b.primed) {
                let stbl = track_box.stbl();
                let Ok((table, _)) = TrackTable::fold(0, &stbl, &mut Room::of(None)) else {
                    continue;
                };
                if !table.grouped() && table.offsets.iter().any(|run| run.offset != 0) {
                    continue;
                }
                let folded = table.cut_delay();
                assert_eq!(cut_delay_of(&stbl), folded, "seed {seed}");
                compared += 1;
                split[usize::from(table.grouped())] += usize::from(folded.unwrap_or(0) > 0);
            }
        }
        let grouped_too = split.iter().all(|&tracks| tracks > 80);
        assert!(compared > 1_500 && grouped_too, "{compared} tracks, {split:?} split");
    }

    /// A plan that asked one sample too far walks back by it. In a file of two tracks stored
    /// one behind the other in a chunk each, that is a step from where each track stands and
    /// no read of a chunk from its start.
    #[test]
    fn a_step_back_in_a_huge_chunk_is_a_step() {
        const N: u32 = 120_000;
        let sizes: Vec<u32> = (0..N).map(|n| 1 + n % 7).collect();
        let bytes: u64 = sizes.iter().map(|&s| u64::from(s)).sum();
        let track = |at: u64| Boxes {
            count: N as usize,
            stts: be32(&[1, N, 1]),
            sizes: be32(&[&[0, N][..], &sizes].concat()),
            stsc: be32(&[1, 1, N, 1]),
            offsets: be32(&[1, at as u32]),
            co64: false,
            group: Group::NONE,
            ctts: None,
            stss: None,
            edits: None,
            kind: TrackKind::Audio,
            primed: true,
            text: false,
            away: Vec::new(),
        };
        let boxes = [track(100), track(100 + bytes)];
        let stbls: Vec<Option<Stbl<'_>>> = boxes.iter().map(|b| Some(b.stbl())).collect();
        let (stbl, count, _) = fold_all(&stbls, Limits::default()).expect("two tracks");
        assert_eq!(count, 2 * N as usize);
        let start = std::time::Instant::now();
        let mut cursor = Cursor::new(&stbl);
        let (mut seen, mut last) = (0usize, None);
        while let Some((id, _)) = cursor.peek() {
            cursor.advance(&stbl);
            // one too far, then back to it
            cursor.advance(&stbl);
            cursor.seek_id(&stbl, id);
            assert_eq!(cursor.peek().map(|next| next.0), Some(id));
            cursor.advance(&stbl);
            assert!(last < Some(id));
            (seen, last) = (seen + 1, Some(id));
        }
        assert_eq!(seen, count);
        // a chunk read again per step is ten thousand million sizes summed
        assert!(start.elapsed() < std::time::Duration::from_secs(20), "{:?}", start.elapsed());
    }

    /// Every MP4 fixture of the repository, whole and cut at half its length.
    #[test]
    fn every_fixtures_tables_hold_what_the_flat_index_held() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let dirs = [
            "plugins/containers/tests/fixtures/mp4",
            "plugins/containers/tests/fixtures/mp4/frag",
            "lib/probe/tests/fixtures",
            "lib/video/tests/fixtures",
        ];
        let (mut files, mut samples) = (0, 0);
        for dir in dirs {
            let mut paths: Vec<_> = std::fs::read_dir(root.join(dir))
                .unwrap_or_else(|e| panic!("{dir}: {e}"))
                .map(|e| e.expect("an entry").path())
                .filter(|p| {
                    let ext = p.extension().and_then(|e| e.to_str());
                    matches!(ext, Some("mp4" | "m4a" | "mov" | "m4s"))
                })
                .collect();
            paths.sort();
            for path in paths {
                let file = std::fs::read(&path).expect("a fixture");
                let name = path.display();
                for file_len in [None, Some(file.len() as u64 / 2)] {
                    let limits = Limits { file_len, ..Limits::default() };
                    let want = flat_of(&file, limits);
                    let got = Tables::resolve(&file, &[], limits);
                    match (want, got) {
                        (Ok(want), Ok(got)) => {
                            assert_eq!(got.sample_count(), want.len(), "{name}");
                            assert!(got.samples().eq(want.iter().copied()), "{name}");
                            samples += want.len();
                        }
                        (Err(_), Err(_)) => {}
                        (want, got) => {
                            panic!("{name}, flat {:?}, tables {:?}", want.err(), got.err())
                        }
                    }
                }
                files += 1;
            }
        }
        assert!(files >= 15 && samples > 500, "{files} files, {samples} samples");
    }

    /// Build a single-track `Boxes` with explicit chunk offsets, sample sizes, and `stsc` runs.
    fn make_track_boxes(
        kind: TrackKind,
        offsets: &[u32],
        sizes: &[u32],
        stsc_runs: &[(u32, u32)],
        stts_runs: &[(u32, u32)],
        ctts_runs: Option<&[(u32, i32)]>,
        edits: Option<EditList>,
    ) -> Boxes {
        let mut stts_words = Vec::with_capacity(1 + stts_runs.len() * 2);
        stts_words.push(stts_runs.len() as u32);
        for &(run_count, delta) in stts_runs {
            stts_words.push(run_count);
            stts_words.push(delta);
        }
        let mut size_words = Vec::with_capacity(2 + sizes.len());
        size_words.push(0);
        size_words.push(sizes.len() as u32);
        size_words.extend_from_slice(sizes);
        let mut stsc_words = Vec::with_capacity(1 + stsc_runs.len() * 3);
        stsc_words.push(stsc_runs.len() as u32);
        for &(first_chunk, per_chunk) in stsc_runs {
            stsc_words.push(first_chunk);
            stsc_words.push(per_chunk);
            stsc_words.push(1);
        }
        let mut off_words = Vec::with_capacity(1 + offsets.len());
        off_words.push(offsets.len() as u32);
        off_words.extend_from_slice(offsets);
        let ctts = ctts_runs.map(|runs| {
            let mut body = vec![1u8, 0, 0, 0];
            body.extend_from_slice(&(runs.len() as u32).to_be_bytes());
            for &(run_count, offset) in runs {
                body.extend_from_slice(&run_count.to_be_bytes());
                body.extend_from_slice(&offset.to_be_bytes());
            }
            body
        });
        Boxes {
            count: sizes.len(),
            stts: be32(&stts_words),
            sizes: be32(&size_words),
            stsc: be32(&stsc_words),
            offsets: be32(&off_words),
            co64: false,
            group: Group::NONE,
            ctts,
            stss: None,
            edits,
            kind,
            primed: true,
            text: false,
            away: Vec::new(),
        }
    }

    #[test]
    fn batched_disjoint_matches_flat_across_lockstep_and_boundaries() {
        let total_chunks = (DISJOINT_BATCH * 2 + 17) as u32;
        let mut sizes_first = Vec::with_capacity(total_chunks as usize);
        let mut sizes_second = Vec::with_capacity((total_chunks * 2) as usize);
        let mut strict_a = Vec::with_capacity(total_chunks as usize);
        let mut strict_b = Vec::with_capacity(total_chunks as usize);
        let mut strict_pos = 64u32;
        for chunk_idx in 0..total_chunks {
            let first_sz = 100 + (chunk_idx % 7);
            let second_a = 40 + (chunk_idx % 5);
            let second_b = 35 + (chunk_idx % 3);
            sizes_first.push(first_sz);
            sizes_second.push(second_a);
            sizes_second.push(second_b);
            strict_a.push(strict_pos);
            strict_pos += first_sz;
            strict_b.push(strict_pos);
            strict_pos += second_a + second_b;
        }
        let check_disjoint = |offsets_a: &[u32], offsets_b: &[u32], edit_b: Option<EditList>| {
            let box_a = make_track_boxes(
                TrackKind::Video,
                offsets_a,
                &sizes_first,
                &[(1, 1)],
                &[(total_chunks, 1000)],
                None,
                None,
            );
            let box_b = make_track_boxes(
                TrackKind::Audio,
                offsets_b,
                &sizes_second,
                &[(1, 2)],
                &[(total_chunks * 2, 500)],
                None,
                edit_b,
            );
            let stbls = [
                Some(box_a.stbl_with_stats(crate::mp4::reader::sizes_stats(&box_a.sizes, false))),
                Some(box_b.stbl_with_stats(crate::mp4::reader::sizes_stats(&box_b.sizes, false))),
            ];
            let limits = Limits::default();
            let (want, _) = crate::mp4::flat::fold(&stbls, limits).expect("disjoint flat fold");
            let (tables, count, _) = fold_all(&stbls, limits).expect("disjoint table fold");
            assert!(ChunkBatcher::can_batch(&tables[0], 0));
            assert!(ChunkBatcher::can_batch(&tables[1], 0));
            assert_eq!(count, want.len());
            let mut walk = Cursor::new(&tables);
            let mut got = Vec::with_capacity(count);
            while let Some((_, sample)) = walk.peek() {
                got.push(sample);
                walk.advance(&tables);
            }
            assert_eq!(got, want);
        };
        let check_overlap = |offsets_a: &[u32], offsets_b: &[u32]| {
            let box_a = make_track_boxes(
                TrackKind::Video,
                offsets_a,
                &sizes_first,
                &[(1, 1)],
                &[(total_chunks, 1000)],
                None,
                None,
            );
            let box_b = make_track_boxes(
                TrackKind::Audio,
                offsets_b,
                &sizes_second,
                &[(1, 2)],
                &[(total_chunks * 2, 500)],
                None,
                None,
            );
            let stbls = [
                Some(box_a.stbl_with_stats(crate::mp4::reader::sizes_stats(&box_a.sizes, false))),
                Some(box_b.stbl_with_stats(crate::mp4::reader::sizes_stats(&box_b.sizes, false))),
            ];
            let limits = Limits::default();
            let expected = Mp4Error::Inconsistent("samples overlap in the file");
            assert_eq!(crate::mp4::flat::fold(&stbls, limits).err(), Some(expected));
            let (tables, _, _) = fold_all(&stbls, limits).expect("tracks may share");
            assert_eq!(disjoint(&tables), None);
        };

        // Strict A-first lockstep across multiple batches.
        check_disjoint(&strict_a, &strict_b, None);
        // Strict B-first lockstep (swap track order so second precedes first).
        let box_b_first = make_track_boxes(
            TrackKind::Audio,
            &strict_a,
            &sizes_first,
            &[(1, 1)],
            &[(total_chunks, 1000)],
            None,
            None,
        );
        let box_a_second = make_track_boxes(
            TrackKind::Video,
            &strict_b,
            &sizes_second,
            &[(1, 2)],
            &[(total_chunks * 2, 500)],
            None,
            None,
        );
        let swapped = [
            Some(
                box_a_second
                    .stbl_with_stats(crate::mp4::reader::sizes_stats(&box_a_second.sizes, false)),
            ),
            Some(
                box_b_first
                    .stbl_with_stats(crate::mp4::reader::sizes_stats(&box_b_first.sizes, false)),
            ),
        ];
        let (want_swapped, _) = crate::mp4::flat::fold(&swapped, Limits::default()).unwrap();
        let (tables_swapped, count_swapped, _) = fold_all(&swapped, Limits::default()).unwrap();
        assert!(ChunkBatcher::can_batch(&tables_swapped[0], 0));
        assert!(ChunkBatcher::can_batch(&tables_swapped[1], 0));
        assert_eq!(count_swapped, want_swapped.len());

        // Partial last chunk via edit list ending mid-chunk on track B.
        let partial_edit = EditList {
            edits: vec![Edit { start: 0, media: 0, len: i64::from((total_chunks * 2 - 1) * 500) }],
            ..EditList::default()
        };
        check_disjoint(&strict_a, &strict_b, Some(partial_edit));

        // Boundary gap where A[255] precedes B[254] without overlap.
        let mut non_alt_a = strict_a.clone();
        let mut non_alt_b = strict_b.clone();
        let base_at = strict_a[DISJOINT_BATCH - 1];
        non_alt_a[DISJOINT_BATCH - 1] = base_at;
        non_alt_a[DISJOINT_BATCH] = base_at + sizes_first[DISJOINT_BATCH - 1];
        non_alt_b[DISJOINT_BATCH - 1] = non_alt_a[DISJOINT_BATCH] + sizes_first[DISJOINT_BATCH];
        let mut shift_pos = non_alt_b[DISJOINT_BATCH - 1]
            + sizes_second[(DISJOINT_BATCH - 1) * 2]
            + sizes_second[(DISJOINT_BATCH - 1) * 2 + 1];
        non_alt_b[DISJOINT_BATCH] = shift_pos;
        shift_pos += sizes_second[DISJOINT_BATCH * 2] + sizes_second[DISJOINT_BATCH * 2 + 1];
        for idx in (DISJOINT_BATCH + 1)..(total_chunks as usize) {
            non_alt_a[idx] = shift_pos;
            shift_pos += sizes_first[idx];
            non_alt_b[idx] = shift_pos;
            shift_pos += sizes_second[idx * 2] + sizes_second[idx * 2 + 1];
        }
        check_disjoint(&non_alt_a, &non_alt_b, None);

        // Overlap right at the 256-chunk batch boundary must be rejected.
        let mut overlap_b = strict_b.clone();
        overlap_b[DISJOINT_BATCH] = strict_a[DISJOINT_BATCH] + 10;
        check_overlap(&strict_a, &overlap_b);
    }

    #[test]
    fn follow_ctts_single_handles_zero_delta_and_large_trimmed_run() {
        // Zero delta run where every sample shares one PTS inside or before the edit.
        let sizes_zero = vec![16u32; 8];
        let offsets_zero: Vec<u32> = (0..8).map(|idx| 100 + idx * 16).collect();
        let ctts_zero = [(4, 50), (4, 200)];
        for (kind, media, len) in [
            (TrackKind::Video, 50, 100),
            (TrackKind::Audio, 100, 150),
            (TrackKind::Video, 300, 100),
        ] {
            let track_box = make_track_boxes(
                kind,
                &offsets_zero,
                &sizes_zero,
                &[(1, 1)],
                &[(8, 0)],
                Some(&ctts_zero),
                Some(EditList {
                    edits: vec![Edit { start: 0, media, len }],
                    ..EditList::default()
                }),
            );
            let stbls = [Some(track_box.stbl())];
            let (want, want_unpresented) =
                crate::mp4::flat::fold(&stbls, Limits::default()).unwrap();
            let (tables, count, got_unpresented) = fold_all(&stbls, Limits::default()).unwrap();
            let want_tracks: Vec<usize> = want_unpresented.iter().map(|&(idx, _)| idx).collect();
            assert_eq!(got_unpresented, want_tracks);
            assert_eq!(count, want.len());
            let mut walk = Cursor::new(&tables);
            let mut got = Vec::with_capacity(count);
            while let Some((_, sample)) = walk.peek() {
                got.push(sample);
                walk.advance(&tables);
            }
            assert_eq!(got, want);
        }

        // Single huge ctts run trimmed by one sample at both ends must resolve in O(1).
        const HUGE_SAMPLES: u32 = 2_000_000;
        let huge_edit = EditList {
            edits: vec![Edit { start: 0, media: 1000, len: i64::from(HUGE_SAMPLES - 2) * 1000 }],
            ..EditList::default()
        };
        let huge_box = Boxes {
            count: HUGE_SAMPLES as usize,
            stts: be32(&[1, HUGE_SAMPLES, 1000]),
            sizes: be32(&[4, HUGE_SAMPLES]),
            stsc: be32(&[1, 1, HUGE_SAMPLES, 1]),
            offsets: be32(&[1, 64]),
            co64: false,
            group: Group::NONE,
            ctts: Some({
                let mut body = vec![1u8, 0, 0, 0];
                body.extend_from_slice(&1u32.to_be_bytes());
                body.extend_from_slice(&HUGE_SAMPLES.to_be_bytes());
                body.extend_from_slice(&0i32.to_be_bytes());
                body
            }),
            stss: None,
            edits: Some(huge_edit),
            kind: TrackKind::Video,
            primed: true,
            text: false,
            away: Vec::new(),
        };
        let mut room = Room::of(None);
        let (table, presented) = TrackTable::fold(0, &huge_box.stbl(), &mut room).unwrap();
        assert!(presented);
        assert_eq!(table.span(), Some((1, HUGE_SAMPLES - 1)));
    }

    #[test]
    fn size_stats_cutoff_and_zero_sizes_match_recomputed() {
        let cases: &[(&[u32], bool, bool)] = &[
            (&[100, u32::from(u16::MAX), 200], true, false),
            (&[100, u32::from(u16::MAX) + 1, 200], false, false),
            (&[0, u32::from(u16::MAX), 0], true, true),
            (&[0, u32::from(u16::MAX) + 1, 5], false, true),
        ];
        for &(sizes, expect_narrow, expect_zero) in cases {
            let mut offsets = Vec::with_capacity(sizes.len());
            let mut pos = 64u32;
            for &size in sizes {
                offsets.push(pos);
                pos += size.max(1);
            }
            let track_box = make_track_boxes(
                TrackKind::Audio,
                &offsets,
                sizes,
                &[(1, 1)],
                &[(sizes.len() as u32, 1000)],
                None,
                None,
            );
            let stats = crate::mp4::reader::sizes_stats(&track_box.sizes, false).unwrap();
            assert_eq!(stats.has_zero, expect_zero);
            let mut room_none = Room::of(None);
            let mut room_stats = Room::of(None);
            let (table_none, _) = TrackTable::fold(0, &track_box.stbl(), &mut room_none).unwrap();
            let (table_stats, _) =
                TrackTable::fold(0, &track_box.stbl_with_stats(Some(stats)), &mut room_stats)
                    .unwrap();
            assert_eq!(matches!(table_none.sizes, Sizes::Narrow(_)), expect_narrow);
            assert_eq!(matches!(table_stats.sizes, Sizes::Narrow(_)), expect_narrow);
            assert_eq!(table_none.has_zero, expect_zero);
            assert_eq!(table_stats.has_zero, expect_zero);
            assert_eq!(room_none.left(), room_stats.left());
        }
    }

    #[test]
    fn follow_ctts_single_matches_flat_on_runs_and_priming() {
        let sizes = vec![20u32; 16];
        let offsets: Vec<u32> = (0..16).map(|idx| 100 + idx * 20).collect();
        let ctts_runs = [(1, 200), (4, -50), (1, 300), (5, 0), (5, 150)];
        let cases = [
            (
                TrackKind::Video,
                EditList {
                    edits: vec![Edit { start: 0, media: 250, len: 800 }],
                    ..EditList::default()
                },
            ),
            (
                TrackKind::Audio,
                EditList {
                    edits: vec![Edit { start: 0, media: 350, len: 600 }],
                    ..EditList::default()
                },
            ),
            (
                TrackKind::Video,
                EditList {
                    edits: vec![Edit { start: 0, media: 50_000, len: 100 }],
                    ..EditList::default()
                },
            ),
        ];
        for (kind, edit_list) in cases {
            let track_box = make_track_boxes(
                kind,
                &offsets,
                &sizes,
                &[(1, 1)],
                &[(16, 100)],
                Some(&ctts_runs),
                Some(edit_list),
            );
            let stbls = [Some(track_box.stbl())];
            let (want, want_unpresented) =
                crate::mp4::flat::fold(&stbls, Limits::default()).unwrap();
            let (tables, count, got_unpresented) = fold_all(&stbls, Limits::default()).unwrap();
            let want_tracks: Vec<usize> = want_unpresented.iter().map(|&(idx, _)| idx).collect();
            assert_eq!(got_unpresented, want_tracks);
            assert_eq!(count, want.len());
            let mut walk = Cursor::new(&tables);
            let mut got = Vec::with_capacity(count);
            while let Some((_, sample)) = walk.peek() {
                got.push(sample);
                walk.advance(&tables);
            }
            assert_eq!(got, want);
        }
    }

    #[test]
    fn direct_parsers_and_validate_handle_malformed_and_trailing_empty_runs() {
        // Unsupported ctts version with count > 0 must fail, and entries == 0 with v0 is empty.
        let bad_ctts = [2u8, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0];
        assert!(parse_offset_runs(&bad_ctts, 1).is_err());
        let ok_ctts = [0u8, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 5];
        assert!(parse_offset_runs(&ok_ctts, 0).unwrap().is_empty());

        // stsc with first_chunk == 0 or non-increasing must fail.
        let zero_chunk = be32(&[1, 0, 1, 1]);
        let rows = stsc_rows(&zero_chunk).unwrap();
        assert!(build_stsc_runs(rows, 2, Group::NONE).is_err());
        let non_inc = be32(&[2, 2, 1, 1, 2, 1, 1]);
        let rows_non_inc = stsc_rows(&non_inc).unwrap();
        assert!(build_stsc_runs(rows_non_inc, 3, Group::NONE).is_err());

        // Non-ascending trailing empty chunk after `live` must still keep `by_offset == None`,
        // while a non-ascending empty chunk before `live` must set `by_offset == Some(...)`.
        let trailing_empty = make_track_boxes(
            TrackKind::Audio,
            &[100, 200, 50],
            &[10, 10],
            &[(1, 1), (3, 0)],
            &[(2, 100)],
            None,
            None,
        );
        let (tables_trailing, _, _) =
            fold_all(&[Some(trailing_empty.stbl())], Limits::default()).unwrap();
        assert!(tables_trailing[0].by_offset.is_none());

        let middle_empty = make_track_boxes(
            TrackKind::Audio,
            &[100, 50, 200],
            &[10, 10],
            &[(1, 1), (2, 0), (3, 1)],
            &[(2, 100)],
            None,
            None,
        );
        let (tables_middle, _, _) =
            fold_all(&[Some(middle_empty.stbl())], Limits::default()).unwrap();
        assert!(tables_middle[0].by_offset.is_some());
    }

    #[test]
    fn chunk_batches_read_every_width_as_one_by_one() {
        let count = CHUNK_BATCH + 3;
        let small: Vec<u32> = (0..count as u32 * 5 + 7).map(|n| n * 7919 % 60_000).collect();
        let narrow: Box<[u16]> = small.iter().map(|&size| size as u16).collect();
        let wide: Box<[u32]> = small.iter().map(|&size| size + (1 << 20)).collect();
        for sizes in [Sizes::Constant(1 << 20), Sizes::Narrow(narrow), Sizes::Wide(wide)] {
            for per in [1, 2, 3, 5] {
                let mut got = vec![0; count];
                chunk_bytes(&sizes, 7, per, &mut got);
                let want: Vec<u64> =
                    (0..count).map(|chunk| sizes.sum_range(7 + chunk * per, per)).collect();
                assert_eq!(got, want, "{per} a chunk");
            }
        }
        let starts: Vec<u32> = (0..count as u32 + 2).map(|n| u32::MAX - n).collect();
        let far: Box<[u64]> = starts.iter().map(|&start| u64::from(start) << 8).collect();
        for offsets in [Offsets::Narrow(starts.into_boxed_slice()), Offsets::Wide(far)] {
            let mut got = vec![0; count];
            chunk_starts(&offsets, 2, &mut got);
            let want: Vec<u64> = (2..count as u32 + 2).map(|chunk| offsets.get(chunk)).collect();
            assert_eq!(got, want);
        }
    }

    #[test]
    fn a_batch_ends_inside_a_chunk_where_the_samples_do() {
        // chunks of three, then of five past the first batch
        let (threes, fives) = (CHUNK_BATCH as u32 + 9, 40u32);
        let samples = threes * 3 + fives * 5;
        let offsets: Vec<u32> = (0..threes + fives).map(|chunk| 64 + chunk * 1000).collect();
        let sizes: Vec<u32> = (0..samples).map(|n| 1 + n % 90).collect();
        let boxes = make_track_boxes(
            TrackKind::Audio,
            &offsets,
            &sizes,
            &[(1, 3), (threes + 1, 5)],
            &[(samples, 100)],
            None,
            None,
        );
        let (tables, _, _) = fold_all(&[Some(boxes.stbl())], Limits::default()).unwrap();
        for to in [1, 3, 4, CHUNK_BATCH as u32 * 3, threes * 3 + 2, samples - 1, samples] {
            let mut want = Vec::new();
            let mut extents = Extents::new(&tables[0], 0, to);
            while let Some(extent) = extents.next_extent() {
                want.push(extent);
                extents.read();
            }
            let mut batcher = ChunkBatcher::new(&tables[0], to);
            let mut batch = [(0, 0); DISJOINT_BATCH];
            let mut got = Vec::new();
            loop {
                match batcher.fill(&mut batch) {
                    0 => break,
                    filled => got.extend_from_slice(&batch[..filled]),
                }
            }
            assert_eq!(got, want, "to sample {to}");
        }
    }

    #[test]
    fn chunks_at_one_offset_keep_their_order() {
        let boxes = make_track_boxes(
            TrackKind::Audio,
            &[300, 100, 100],
            &[10, 0, 10],
            &[(1, 1)],
            &[(3, 100)],
            None,
            None,
        );
        let (tables, _, _) = fold_all(&[Some(boxes.stbl())], Limits::default()).unwrap();
        assert_eq!(tables[0].by_offset.as_deref(), Some(&[1, 2, 0][..]));
    }
}
