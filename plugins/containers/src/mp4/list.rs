//! Where a fragmented movie may restart, by its `sidx` and `mfra` (ISO/IEC 14496-12 8.16.3,
//! 8.8.10) and by the fragments read.

use std::borrow::Cow;

use crate::mp4::boxes;
use crate::mp4::frag::{self, Brief, FragmentRef, Rest, Sidx, SidxRef, Tail};
use crate::mp4::reader::{
    MAX_INDEX_ENTRIES, Restart, Sample, Track, TrackKind, in_order, ticks_to_ns,
};

/// What the references of a track's `sidx` atoms say of access points, taken together.
#[derive(Clone, Copy, Default)]
pub(crate) struct Saps {
    /// One states an access point, so one that states none has none. Else they are left out.
    stated: bool,
    /// One states a place that cannot be true, so none is.
    wrong: bool,
    /// One states none, or one past its start, so not every fragment listed is one to restart at.
    apart: bool,
    /// How many state one.
    points: usize,
}

impl Saps {
    fn weigh(&mut self, sidx: &Sidx) {
        for entry in sidx.refs.iter().filter(|entry| !entry.index) {
            let later = !entry.starts_with_sap && entry.sap_type != 0;
            let point = entry.starts_with_sap || later;
            self.stated |= point;
            self.points += usize::from(point);
            self.apart |= !entry.starts_with_sap;
            self.wrong |= later && !(1..=entry.duration).contains(&entry.sap_delta);
        }
    }

    /// The time the access point of `entry`, which starts at `time`, is shown. Where only that it
    /// has one is known, the last tick it may be.
    fn shown(&self, entry: &SidxRef, time: u64) -> Option<u64> {
        let last = u64::from(entry.duration).saturating_sub(1);
        match (entry.starts_with_sap || !self.stated, entry.sap_type) {
            (true, _) => Some(time),
            (false, 0) => None,
            (false, _) if self.wrong => Some(time.saturating_add(last)),
            (false, _) => Some(time.saturating_add(u64::from(entry.sap_delta).min(last))),
        }
    }
}

/// The `sidx` atoms of a chain with the byte each ends at, its anchor.
pub(crate) fn chain(tail: &Tail) -> impl Iterator<Item = (Sidx, u64)> + '_ {
    let mut at = 0usize;
    let atoms = tail.sidx_ends.iter().map_while(move |end| {
        let header = boxes::read_box_header(&tail.sidx, at).ok()?;
        at = header.end;
        Some((frag::parse_sidx(header.body(&tail.sidx)), *end))
    });
    atoms.filter_map(|(sidx, end)| Some((sidx.ok()?, end)))
}

/// The fragments that hold an access point of the pictures, each at the time that is shown, by
/// the atoms of the head in `led` and the chain behind it, thinned. None where every fragment
/// listed starts with one, or none is said to hold one.
// Cold path, twice per open.
#[allow(clippy::disallowed_methods)]
pub(crate) fn points(
    led: &[(Sidx, u64)],
    tail: Option<&Tail>,
    tracks: &[Track],
) -> Option<Vec<FragmentRef>> {
    let track = tracks.iter().find(|track| track.kind() == TrackKind::Video)?;
    let atoms = || {
        let own = |(sidx, _): &(Sidx, u64)| sidx.reference_id == track.track_id;
        let behind = tail.into_iter().flat_map(chain).filter(own);
        led.iter()
            .map(|(sidx, end)| (Cow::Borrowed(sidx), *end))
            .chain(behind.map(|(sidx, end)| (Cow::Owned(sidx), end)))
    };
    let mut saps = Saps::default();
    atoms().for_each(|(sidx, _)| saps.weigh(&sidx));
    if !saps.stated || !saps.apart {
        return None;
    }
    let stride = saps.points.div_ceil(MAX_INDEX_ENTRIES).max(1);
    let (mut points, mut seen) = (Vec::with_capacity(saps.points / stride + 1), 0usize);
    for (sidx, anchor) in atoms() {
        for (entry, time, offset) in frag::sidx_places(&sidx, anchor) {
            let Some(shown) = saps.shown(entry, time) else { continue };
            if seen.is_multiple_of(stride) {
                points.push(FragmentRef {
                    time_ns: frag::sidx_ns(&sidx, Some(track), shown),
                    offset,
                });
            }
            seen += 1;
        }
    }
    in_order(&mut points);
    Some(points)
}

/// The ticks an unknown decode time is counted from, room for any composition offset below it.
pub(crate) const UNKNOWN: u64 = 1 << 40;

/// Which time a list states for a fragment.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
enum Stated {
    /// The earliest shown of its samples (8.16.3).
    #[default]
    Earliest,
    /// When its first sync sample is shown (8.8.10).
    Key,
    /// When that is decoded, as Bento4 and GStreamer write a `tfra`.
    Decode,
}

/// The fragments a list names for one track, ascending, each with the ticks stated.
#[derive(Default)]
pub(crate) struct Rows {
    stated: Stated,
    /// How far ahead of the samples on the edit list's timeline the ticks are.
    bias: i64,
    /// The first fragment told both, or the last.
    weighed: bool,
    at: Vec<(u64, i64)>,
}

impl Rows {
    /// The rows of a `tfra`, those of `sidx` atoms leave for them.
    // Cold path, once per open.
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn of_tfra(&mut self, rows: &[(u64, u64)]) {
        self.stated = Stated::Key;
        self.at.clear();
        self.at.extend(rows.iter().map(|&(time, at)| (at, time.min(i64::MAX as u64) as i64)));
        self.at.sort_unstable();
        self.at.dedup_by_key(|row| row.0);
    }

    /// Adds the references of `sidx`, anchored at `anchor`, that times a track of `timescale`.
    // Cold path, once per open.
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn of_sidx(&mut self, sidx: &Sidx, anchor: u64, timescale: u32) {
        if self.stated != Stated::Earliest || self.at.len() >= MAX_ROWS {
            return;
        }
        let (own, theirs) = (u128::from(timescale), u128::from(sidx.timescale.max(1)));
        self.at.extend(frag::sidx_places(sidx, anchor).map(|(_, time, offset)| {
            let ticks = (u128::from(time) * own).div_ceil(theirs);
            (offset, ticks.min(i64::MAX as u128) as i64)
        }));
        if !self.at.is_sorted() {
            self.at.sort_unstable();
        }
    }

    pub(crate) fn is_tfra(&self) -> bool {
        self.stated != Stated::Earliest
    }

    pub(crate) fn is_weighed(&self) -> bool {
        self.weighed
    }

    /// When the samples of `row` are shown, by the edit list.
    fn shown(&self, row: &(u64, i64), timescale: u32) -> u64 {
        ticks_to_ns(row.1.saturating_sub(self.bias), timescale)
    }

    /// The last fragment a `tfra` lists.
    pub(crate) fn last_moof(&self) -> Option<u64> {
        self.at.last().filter(|_| self.is_tfra()).map(|row| row.0)
    }

    pub(crate) fn lists(&self, at: u64) -> bool {
        self.row(at).is_some()
    }

    fn row(&self, at: u64) -> Option<i64> {
        let row = self.at.binary_search_by_key(&at, |row| row.0).ok()?;
        Some(self.at[row].1)
    }

    /// The time of `track`'s samples in `run` that the list states, None without one.
    fn seen(stated: Stated, track: usize, run: &[(Sample, Rest)]) -> Option<i64> {
        let mut own = run.iter().map(|(sample, _)| sample).filter(|sample| sample.track() == track);
        match stated {
            Stated::Earliest => own.map(Sample::pts).min(),
            Stated::Key => own.clone().find(|sample| sample.sync()).or(own.next()).map(Sample::pts),
            Stated::Decode => {
                own.clone().find(|sample| sample.sync()).or(own.next()).map(Sample::dts)
            }
        }
    }

    /// The ns the key the fragment at `at` starts with is shown past its time in a `tfra`.
    pub(crate) fn shift(&self, at: u64, track: &Track, brief: &Brief) -> Option<i64> {
        let key = brief.key.filter(|_| self.is_tfra() && brief.key == brief.first)?;
        let shown = i128::from(track.stamp_ns(key.0.saturating_sub(track.ahead())));
        let shift = shown - i128::from(track.stamp_ns(self.row(at)?));
        let shift = shift.clamp(i64::MIN.into(), i64::MAX.into()) as i64;
        Some(if shift.unsigned_abs() > LIST_TICK { shift } else { 0 })
    }

    /// The fragment at `at` says with what it states of `track` which time its list means.
    pub(crate) fn weigh(&mut self, at: u64, track: &Track, brief: &Brief) {
        let (Some(row), Some(key)) = (self.row(at), brief.key.or(brief.first)) else { return };
        if self.stated != Stated::Key {
            return;
        }
        // a tfra may leave the edit list out
        self.weighed = true;
        let shown = key.0.saturating_sub(track.ahead());
        let decoded = key.1.saturating_sub(track.ahead());
        (self.stated, self.bias) = match row {
            row if row == shown || row == key.0 => (Stated::Key, row - shown),
            row if row == decoded || row == key.1 => (Stated::Decode, row - decoded),
            row => (Stated::Key, row.saturating_sub(shown)),
        };
    }
}

impl Brief {
    /// Whether the fragment, listed at `listed_ns`, holds no key by then. Not where that lies
    /// outside of it, another is meant.
    pub(crate) fn lacks_key(&self, track: &Track, listed_ns: u64) -> bool {
        let ns = |ticks: i64| ticks_to_ns(ticks.saturating_sub(track.ahead()), track.timescale);
        let (Some(least), Some(end)) = (self.least, self.end) else { return false };
        let until = listed_ns.saturating_add(LIST_TICK);
        self.timed
            && (ns(least)..ns(end)).contains(&until)
            && self.key != self.first
            && self.key.is_none_or(|key| ns(key.0) > until)
    }
}

/// A list may state a time in ticks of its own, so much in ns past it is the same.
pub(crate) const LIST_TICK: u64 = 1_000_000;

/// The most rows held a track, eight sources of an index's entries.
const MAX_ROWS: usize = 8 * MAX_INDEX_ENTRIES;

/// The decode time every track starts a fragment at, as the walk came to it.
#[derive(Clone, Default)]
struct Clocks {
    at: Vec<u64>,
    dts: Vec<u64>,
}

/// Whether a `moof` listed has its data ahead of it, so a restart goes to the one before.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Ahead {
    #[default]
    No,
    /// An `mdat` lies before the first, which is not read yet.
    Maybe,
    Yes,
}

/// What reading a file's fragments shows that its lists do not say.
#[derive(Clone, Default)]
pub(crate) struct Found {
    /// A fragment listed past the first states its decode times, the others are taken to.
    pub(crate) sure: bool,
    /// A fragment listed states no decode time, so a restart there has to know it.
    pub(crate) untimed: bool,
    /// One read does, listed or not.
    bare: bool,
    clocks: Clocks,
    /// The most ns the sound stored from a fragment on starts behind its pictures, so much of it
    /// lies before the fragment. In whole [`SKEW_STEP`]s.
    skew: u64,
    ahead: Ahead,
    /// A place listed holds no key at the time stated, so one not read may hold none.
    keyless: bool,
    /// The places listed that were read, ascending, and whether each holds its key.
    judged: Vec<(FragmentRef, bool)>,
    /// The longest stretch from a key over places without one, in ns.
    stretch: u64,
    /// One of these was found since the index was built last, which knew so many `clocks`.
    pub(crate) fresh: bool,
    told: usize,
}

impl Found {
    /// A fragment that states no decode time was read.
    pub(crate) fn bare(&mut self) {
        (self.bare, self.fresh) = (true, self.fresh || !self.bare);
    }

    /// A `moof` is listed at itself and its data lies ahead of it.
    pub(crate) fn ahead(&mut self) {
        (self.ahead, self.fresh) = (Ahead::Yes, self.fresh || !self.is_ahead());
    }

    /// The first `moof` listed may be one.
    pub(crate) fn maybe_ahead(&mut self) {
        self.ahead = Ahead::Maybe;
    }

    /// It has its data behind it.
    pub(crate) fn behind(&mut self) {
        if self.ahead == Ahead::Maybe {
            (self.ahead, self.fresh) = (Ahead::No, true);
        }
    }

    pub(crate) fn is_ahead(&self) -> bool {
        self.ahead != Ahead::No
    }

    /// Whether some fragments state no decode time.
    pub(crate) fn timeless(&self) -> bool {
        self.bare || self.untimed
    }

    /// The walk came to the fragment at `at` with the decode times `dts`. Whether they are held.
    // At most once per fragment of a file that leaves decode times out.
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn clocked(&mut self, at: u64, dts: &[u64]) -> bool {
        let Err(place) = self.clocks.at.binary_search(&at) else { return true };
        if self.clocks.at.len() >= MAX_INDEX_ENTRIES {
            return false;
        }
        self.clocks.at.insert(place, at);
        let to = place * dts.len();
        self.clocks.dts.splice(to..to, dts.iter().copied());
        true
    }

    /// The pictures of a fragment are shown from `shown` on, the sound of `track` stored from there
    /// on is from `sound` on. Within one packet none that starts behind the pictures lies before.
    pub(crate) fn skewed(&mut self, track: &Track, shown: u64, sound: u64) {
        let ns = sound.saturating_sub(shown).saturating_sub(packet_ns(track));
        let steps = ns.div_ceil(SKEW_STEP).saturating_mul(SKEW_STEP).min(SKEW_MAX);
        if steps > self.skew {
            (self.skew, self.fresh) = (steps, true);
        }
    }

    /// What the `moof` that `briefs` tell of says of the skew, the pictures those of `lead`. The
    /// next goes on behind its end unless it is the `last`.
    pub(crate) fn skew_in(&mut self, briefs: &[Brief], tracks: &[Track], lead: usize, last: bool) {
        let ns = |track: usize, ticks: Option<i64>| {
            Some(ticks_to_ns(ticks?.saturating_sub(tracks[track].ahead()), tracks[track].timescale))
        };
        for track in (0..briefs.len()).filter(|track| tracks[*track].kind() == TrackKind::Audio) {
            let (own, shown) = (&briefs[track], &briefs[lead]);
            if own.timed != shown.timed && shown.held {
                continue;
            }
            // without pictures, those of its time come behind it
            let end = match shown.held {
                true => ns(lead, shown.end),
                false => ns(track, own.least),
            };
            let ends = (end.filter(|_| !last), own.end);
            for (from, sound) in [(ns(lead, shown.least), own.least), ends] {
                if let (Some(from), Some(sound)) = (from, ns(track, sound)) {
                    self.skewed(&tracks[track], from, sound);
                }
            }
        }
    }

    /// A place listed that is not said where holds no key at the time stated.
    pub(crate) fn keyless(&mut self) {
        (self.keyless, self.fresh) = (true, self.fresh || !self.keyless);
    }

    /// The walk read the place `listed`, which holds a key at the time stated where `holds`.
    // At most once per place listed.
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn judge(&mut self, listed: FragmentRef, holds: bool) {
        let at = self.judged.partition_point(|(place, _)| place.offset < listed.offset);
        let known = self.judged.get(at).is_some_and(|(place, _)| place.offset == listed.offset);
        if known || self.judged.len() >= MAX_INDEX_ENTRIES {
            return;
        }
        self.judged.insert(at, (listed, holds));
        if !holds {
            let key = self.judged[..at].iter().rev().find(|(_, holds)| *holds);
            let from = key.map_or(0, |(key, _)| key.time_ns);
            self.stretch = self.stretch.max(listed.time_ns.saturating_sub(from));
            self.keyless();
        }
    }

    /// For each of `points` the last at or before it that was not read to hold no key, and
    /// whether that one was read. None where all are taken to hold one.
    // Cold path, once per index.
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn keys(&self, points: &[FragmentRef]) -> Option<Vec<Option<(FragmentRef, bool)>>> {
        if !self.keyless {
            return None;
        }
        let mut last = None;
        let mut judged = self.judged.iter().peekable();
        let keys = points.iter().map(|point| {
            while judged.next_if(|(place, _)| place.offset < point.offset).is_some() {}
            match judged.peek().filter(|(place, _)| place.offset == point.offset) {
                Some((_, false)) => {}
                read => last = Some((*point, read.is_some())),
            }
            last
        });
        Some(keys.collect())
    }

    /// How far before a place not read its key may lie in ns.
    pub(crate) fn key_back(&self) -> u64 {
        self.stretch.saturating_mul(2).max(KEY_BACK)
    }

    /// Whether the index is to be built again, for the clocks once as many are new as pay for it
    /// unless `now`.
    pub(crate) fn due(&self, now: bool) -> bool {
        let new = self.read() - self.told;
        self.fresh || (new > 0 && (now || new >= self.told / 2))
    }

    /// An index is built that knows all of this.
    pub(crate) fn told(&mut self) {
        (self.fresh, self.told) = (false, self.read());
    }

    /// How many fragments read an index is built by.
    fn read(&self) -> usize {
        let clocks = if self.untimed { self.clocks.at.len() } else { 0 };
        clocks + if self.keyless { self.judged.len() } else { 0 }
    }

    pub(crate) fn skew(&self) -> u64 {
        self.skew
    }

    /// The decode time of `track` of `tracks` at the fragment at `at`, where the walk came by it.
    pub(crate) fn clock(&self, at: u64, track: usize, tracks: usize) -> Option<u64> {
        self.clocks_at(at, tracks)?.get(track).copied()
    }

    /// The decode time of each of `tracks` there.
    pub(crate) fn clocks_at(&self, at: u64, tracks: usize) -> Option<&[u64]> {
        let place = self.clocks.at.binary_search(&at).ok()?;
        self.clocks.dts.get(place * tracks..(place + 1) * tracks)
    }
}

/// How long a packet of `track` lasts, 0 where unknown.
fn packet_ns(track: &Track) -> u64 {
    ticks_to_ns(i64::from(track.frame_ticks), track.timescale)
}

/// The skew is noted in steps, so an index is not built again for each packet more of it.
const SKEW_STEP: u64 = 100_000_000;
/// The least ns a restart goes back for a key where the list names places without one, past the
/// 250 pictures an encoder's groups last by default.
const KEY_BACK: u64 = 12_000_000_000;
/// The most skew a restart goes back for.
const SKEW_MAX: u64 = 30_000_000_000;

/// Whether a restart has to time the samples of `track`.
fn counts(track: &Track) -> bool {
    track.kind() != TrackKind::Other || track.is_text()
}

/// The decode time `track` starts the fragment at `at` with, whose samples `run` counts from
/// [`UNKNOWN`]. By the walk, else by its own list. None where neither says.
pub(crate) fn decode_time(
    track: usize,
    at: u64,
    run: &[(Sample, Rest)],
    (rows, tracks): (&[Rows], &[Track]),
    found: &Found,
) -> Option<u64> {
    found.clock(at, track, tracks.len()).or_else(|| {
        let rows = rows.get(track)?;
        let seen = i128::from(Rows::seen(rows.stated, track, run)?) - i128::from(UNKNOWN);
        let dts = i128::from(rows.row(at)?) - i128::from(rows.bias) - seen;
        Some(dts.clamp(0, i128::from(i64::MAX)) as u64)
    })
}

/// A decode time near `ns`, where another track starts. Whole packets of `lasts` ticks from the
/// start, the nearest.
pub(crate) fn decode_near(ns: u64, timescale: u32, lasts: u32) -> u64 {
    let (ticks, lasts) =
        (u128::from(ns) * u128::from(timescale) / 1_000_000_000, u128::from(lasts.max(1)));
    ((ticks + lasts / 2) / lasts * lasts).min(i64::MAX as u128) as u64
}

/// Where a movie of fragments may restart, by its lists and by what the walk read.
pub(crate) struct Places<'a> {
    pub(crate) points: &'a [FragmentRef],
    pub(crate) fragments: &'a [FragmentRef],
    pub(crate) walked: &'a [FragmentRef],
    /// See [`Found::keys`] and [`Found::key_back`].
    pub(crate) keys: Option<Vec<Option<(FragmentRef, bool)>>>,
    pub(crate) key_back: u64,
    /// What the lists say of each sound track, none for one they leave out.
    pub(crate) sounds: Vec<Option<(&'a Rows, &'a Track)>>,
    /// See [`Found::skew`].
    pub(crate) skew: u64,
    /// The first byte a fragment may take.
    pub(crate) start: u64,
    /// See [`Found::ahead`].
    pub(crate) ahead: bool,
    /// The fragments whose decode times are known, None where each states its own.
    pub(crate) timed: Option<Vec<u64>>,
    /// The most bytes read to come from one of those, a fragment further on is taken to state its
    /// own.
    pub(crate) back: u64,
}

/// The most a restart goes back while no fragment was read that says whether they state their
/// decode times, 16 s of an 8 Mbit/s film.
const UNSURE_BACK: u64 = 16 << 20;

/// The fragments a restart can time, ascending, and the bytes it goes back to one. `anchors` start
/// a segment each, and a segment states its times.
// Cold path, once per index.
#[allow(clippy::disallowed_methods)]
pub(crate) fn timed(
    rows: &[Rows],
    tracks: &[Track],
    anchors: &[u64],
    found: &Found,
) -> (Option<Vec<u64>>, u64) {
    // a list for each track times a fragment that does not
    let bare =
        |(track, rows): (&Track, &Rows)| track.kind() != TrackKind::Other && rows.at.is_empty();
    let unsure = !found.sure && tracks.iter().zip(rows).any(bare);
    let listed = rows.iter().any(|rows| !rows.at.is_empty());
    let back = match (found.untimed, unsure && listed) {
        (true, _) => u64::MAX,
        (false, true) => UNSURE_BACK,
        (false, false) => return (None, 0),
    };
    let mut timed = [anchors, &found.clocks.at].concat();
    let own: Vec<&Rows> =
        tracks.iter().zip(rows).filter(|(track, _)| counts(track)).map(|(_, rows)| rows).collect();
    if let Some((lead, others)) = own.split_first() {
        let mut next = vec![0usize; others.len()];
        for (n, (at, _)) in lead.at.iter().enumerate() {
            // each track has a row before the next fragment of the first
            let until = lead.at.get(n + 1).map_or(u64::MAX, |row| row.0);
            let all = others.iter().zip(&mut next).all(|(rows, next)| {
                *next += rows.at[*next..].iter().take_while(|row| row.0 < *at).count();
                rows.at.get(*next).is_some_and(|row| row.0 < until)
            });
            if all {
                timed.push(*at);
            }
        }
    }
    timed.sort_unstable();
    timed.dedup();
    (Some(timed), back)
}

/// The lists of the sound tracks of `tracks`, none for one that names no fragment, not in the
/// order they are shown, or by times nothing was read to check.
// Cold path, once per index.
#[allow(clippy::disallowed_methods)]
pub(crate) fn sounds<'a>(
    rows: &'a [Rows],
    tracks: &'a [Track],
) -> Vec<Option<(&'a Rows, &'a Track)>> {
    let own = tracks.iter().enumerate().filter(|(_, track)| track.kind() == TrackKind::Audio);
    own.map(|(n, track)| {
        let rows = rows.get(n).filter(|rows| rows.at.len() > 1)?;
        // the times of a tfra may be others than the fragments'
        let known = rows.weighed || !rows.is_tfra();
        (known && rows.at.is_sorted_by_key(|row| row.1)).then_some((rows, track))
    })
    .collect()
}

/// The last of `list` at or before `time_ns`.
fn floor(list: &[FragmentRef], time_ns: u64) -> Option<FragmentRef> {
    let past = list.partition_point(|fragment| fragment.time_ns <= time_ns);
    past.checked_sub(1).map(|last| list[last])
}

impl Places<'_> {
    /// `at` or the last place before it whose times are known, or that comes ahead of its data.
    fn known(&self, at: u64) -> u64 {
        // a walked fragment was timed when it was listed, at its data
        if self.walked.binary_search_by_key(&at, |fragment| fragment.offset).is_ok() {
            return at;
        }
        // the one before is read for its times alone, so those are what has to be known
        let at = match self.ahead {
            true => {
                let before = self.fragments.partition_point(|fragment| fragment.offset < at);
                before.checked_sub(1).map_or(self.start, |last| self.fragments[last].offset)
            }
            false => at,
        };
        self.timed.as_ref().map_or(at, |timed| {
            let past = timed.partition_point(|place| *place <= at);
            let from = past.checked_sub(1).map_or(self.start, |last| timed[last]);
            if at.saturating_sub(from) > self.back { at } else { from }
        })
    }

    /// Where pictures from the key at or before `video_from` on are read from.
    pub(crate) fn key(&self, video_from: u64) -> u64 {
        let key = floor(self.walked, video_from).or_else(|| self.listed(video_from));
        key.map_or(self.start, |key| self.known(key.offset))
    }

    /// The last place listed at or before `video_from` with a key by then.
    fn listed(&self, video_from: u64) -> Option<FragmentRef> {
        let Some(keys) = &self.keys else { return floor(self.points, video_from) };
        let near = |time| {
            let past = self.points.partition_point(|point| point.time_ns <= time);
            past.checked_sub(1).and_then(|last| keys[last])
        };
        let (key, read) = near(video_from)?;
        match read {
            true => Some(key),
            false => near(key.time_ns.checked_sub(self.key_back)?).map(|(key, _)| key),
        }
    }

    /// Whether the place listed at `at` was read and holds no key.
    pub(crate) fn is_false(&self, at: u64) -> bool {
        let n = self.points.partition_point(|point| point.offset < at);
        let last = self.keys.as_ref().and_then(|keys| keys.get(n));
        self.points.get(n).is_some_and(|point| point.offset == at)
            && last.is_some_and(|last| last.is_none_or(|(key, _)| key.offset != at))
    }

    /// Where the sound from `bound` on lies, by the list of its track, else by the pictures stored
    /// with it.
    fn sound(&self, rows: Option<(&Rows, &Track)>, bound: u64) -> u64 {
        let near = |list: &[FragmentRef]| floor(list, bound.checked_sub(self.skew)?);
        let walked = near(self.walked);
        let place = match rows {
            Some((rows, track)) if walked.is_none() => {
                let past = rows.at.partition_point(|row| rows.shown(row, track.timescale) <= bound);
                let last = past.checked_sub(1).map_or(self.start, |last| rows.at[last].0);
                // never past the pictures shown then
                let near =
                    floor(self.fragments, bound).map_or(self.start, |fragment| fragment.offset);
                last.clamp(self.start, near.max(self.start))
            }
            _ => walked
                .or_else(|| near(self.fragments))
                .map_or(self.start, |fragment| fragment.offset),
        };
        self.known(place)
    }

    /// Where a seek to `point` reads from, pictures from the key at or before `video_from` and
    /// sound from `lead` ns ahead of the point.
    pub(crate) fn restart(&self, point: u64, video_from: u64, lead: u64) -> Restart {
        self.restart_of(self.key(video_from), point, video_from, lead)
    }

    /// The same with the place [`Self::key`] gives for `video_from`.
    pub(crate) fn restart_of(&self, key: u64, point: u64, video_from: u64, lead: u64) -> Restart {
        let bound = point.saturating_sub(lead);
        let least = self.sounds.iter().map(|rows| self.sound(*rows, bound)).min();
        let sound = least.unwrap_or_else(|| self.sound(None, bound));
        let to_byte = key.min(sound);
        let shown = |list: &[FragmentRef]| {
            let past = list.partition_point(|fragment| fragment.offset <= to_byte);
            past.checked_sub(1).map(|last| list[last].time_ns)
        };
        let at_ns = shown(self.walked).or_else(|| shown(self.fragments));
        Restart { to_byte, at_ns: at_ns.map_or(0, |at| at.min(video_from)) }
    }
}
