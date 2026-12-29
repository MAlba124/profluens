//! Edit lists (`elst`, ISO/IEC 14496-12 8.6.6) folded onto each sample's times at resolution.
//! Samples outside every edit that a video edit needs are kept hidden, audio priming is kept as
//! delay, hidden behind an empty edit where the delay cuts none of it. Audio without priming
//! keeps only the sample its first edit splits, behind an empty edit only PCM.

use crate::mp4::boxes::ElstEntry;
use crate::mp4::reader::{Sample, TrackKind};

/// The most edits of one track the reader follows. A real list has a handful.
pub(crate) const MAX_EDITS: usize = 1024;

/// The 16.16 `media_rate` of an edit at the normal rate.
const RATE_ONE: i32 = 0x1_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditRefusal {
    Rate,
    Backwards,
    NothingPresented,
    TooMany,
    PastEnd,
}

impl std::fmt::Display for EditRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            EditRefusal::Rate => {
                "an edit at a rate other than 1 or 0 is not kept to and those after it not followed"
            }
            EditRefusal::Backwards => {
                "an edit that goes back in media time and those after it are not followed"
            }
            EditRefusal::NothingPresented => {
                "the edits present no sample, only the first media time is taken off"
            }
            EditRefusal::PastEnd => {
                "the edits that go back past the length the track states are not followed"
            }
            EditRefusal::TooMany => "the edits past the most the reader follows are not followed",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Edit {
    pub start: i64,
    pub media: i64,
    pub len: i64,
}

impl Edit {
    fn end_media(&self) -> i64 {
        self.media.saturating_add(self.len)
    }

    fn end(&self) -> i64 {
        self.start.saturating_add(self.len)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct EditList {
    pub edits: Vec<Edit>,
    /// The edits from the first that goes back in media time on, which only a source that goes
    /// back plays, see [`runs`].
    pub again: Vec<Edit>,
    /// The movie ticks each of those starts at.
    pub again_at: Vec<u64>,
    /// The track ends ahead of the end of those, see [`EditList::end_at`].
    pub past_end: bool,
    pub refused: Option<EditRefusal>,
    /// The movie ticks the list spans, 0 where it states no length, as empty edits alone or an
    /// edit open to the end of the media, the form a fragmented movie uses.
    pub movie_len: u64,
    /// The movie ticks to the end of the last edit presenting media, 0 where `movie_len` is.
    pub shown_end: u64,
    /// The media is PCM, a sample of it is cut anywhere.
    pub divides: bool,
}

impl EditList {
    pub fn first_media(&self) -> i64 {
        self.edits.first().map_or(0, |e| e.media)
    }

    /// Whether the first edit leaves a sample it splits its rest. A delay cuts ahead of 0 alone,
    /// so behind an empty edit only a sample that divides has one.
    pub fn splits(&self) -> bool {
        let divides = self.divides && self.refused.is_none();
        self.edits.first().is_some_and(|first| first.start == 0 || divides)
    }

    /// Ends the edits that go back with the track, which its `tkhd` says lasts `stated` movie
    /// ticks (8.3.2), one more is rounding. Some state the whole media once per edit. An edit open
    /// to the end of the media ends with its `media_len` ticks, 0 for not known.
    pub fn end_at(&mut self, stated: u64, media_len: u64, scales: (u32, u32)) {
        let Some((last, at)) = self.again.last().zip(self.again_at.last()) else { return };
        let open = last.len == i64::MAX;
        let end = match open {
            true if media_len == 0 => u64::MAX,
            true => {
                let rest = media_len.saturating_sub(last.media.max(0) as u64);
                at.saturating_add(to_movie(rest, scales))
            }
            false => self.shown_end,
        };
        self.past_end = end > stated.saturating_add(1);
        if self.past_end {
            self.again = until((&self.again, &self.again_at), stated, scales);
            self.again_at.truncate(self.again.len());
        }
        if self.past_end || open {
            (self.movie_len, self.shown_end) = (stated, stated);
        }
    }
}

/// Those of `edits`, which start at the movie ticks `at`, ahead of the tick `end`, the last cut
/// there. `scales` are the timescales of the media and the movie.
// Cold path, once per track with edits that go back.
#[allow(clippy::disallowed_methods)]
pub(crate) fn until(
    (edits, at): (&[Edit], &[u64]),
    end: u64,
    (media, movie): (u32, u32),
) -> Vec<Edit> {
    let ahead = edits.iter().zip(at).take_while(|(_, at)| **at < end);
    let cut = |(edit, at): (&Edit, &u64)| Edit {
        len: edit.len.min(to_media(end - at, media, movie)),
        ..*edit
    };
    ahead.map(cut).collect()
}

/// The media ticks `edit` presents, to the end of the media for one that states no length.
pub(crate) fn media_len(edit: &ElstEntry, media: u32, movie: u32) -> i64 {
    // a segment of zero is the form a fragmented movie uses
    let open = edit.segment_duration == 0 || movie == 0;
    if open { i64::MAX } else { to_media(edit.segment_duration, media, movie) }
}

/// The movie ticks `ticks` of the media last, rounded down.
fn to_movie(ticks: u64, (media, movie): (u32, u32)) -> u64 {
    let ticks = u128::from(ticks) * u128::from(movie) / u128::from(media.max(1));
    u64::try_from(ticks).unwrap_or(u64::MAX)
}

/// Rounded up, so a sample inside a segment rounded down into the coarse movie timescale stays
/// inside.
fn to_media(ticks: u64, media: u32, movie: u32) -> i64 {
    if movie == 0 {
        return i64::MAX;
    }
    let t = (u128::from(ticks) * u128::from(media)).div_ceil(u128::from(movie));
    t.min(i64::MAX as u128) as i64
}

// Cold path, once per track.
#[allow(clippy::disallowed_methods)]
pub(crate) fn follow(entries: &[ElstEntry], media: u32, movie: u32) -> Option<EditList> {
    if entries.is_empty() {
        return None;
    }
    let mut list = EditList::default();
    // Movie ticks so the starts do not drift by rounding.
    let (mut at, mut open) = (0u64, false);
    for (n, e) in entries.iter().enumerate() {
        let seg = e.segment_duration;
        let start = if movie == 0 { 0 } else { to_media(at, media, movie) };
        let start_at = at;
        at = at.saturating_add(seg);
        if e.media_time == -1 || e.media_rate == 0 {
            continue;
        }
        if list.refused.is_some() {
            continue;
        }
        let refused = match e.media_rate {
            RATE_ONE if n < MAX_EDITS => None,
            RATE_ONE => Some(EditRefusal::TooMany),
            _ => Some(EditRefusal::Rate),
        };
        if refused.is_some() {
            list.refused = refused;
            // the first one says when the track starts all the same, or it is out of step
            if list.edits.is_empty() {
                list.edits.push(Edit { start, media: e.media_time.max(0), len: i64::MAX });
                open = true;
            }
            continue;
        }
        let again = !list.again.is_empty();
        let last = if again { list.again.last_mut() } else { list.edits.last_mut() };
        // one behind the rest of the media has no time of its own
        if e.media_time < 0 || last.as_ref().is_some_and(|last| last.len == i64::MAX) {
            list.refused = Some(EditRefusal::Backwards);
            continue;
        }
        let len = media_len(e, media, movie);
        let edit = Edit { start, media: e.media_time, len };
        // Lengths are in movie ticks, so the edit before may be rounded up past this one's start
        let mut back = again;
        if let Some(last) = last {
            let over = last.end_media().saturating_sub(edit.media);
            if (1..=to_media(1, media, movie)).contains(&over) && edit.media > last.media {
                last.len = edit.media - last.media;
            }
            back |= edit.media < last.end_media();
        }
        open |= len == i64::MAX;
        if back {
            list.again.push(edit);
            list.again_at.push(start_at);
        } else {
            list.edits.push(edit);
        }
        list.shown_end = at;
    }
    list.movie_len = if open || list.edits.is_empty() { 0 } else { at };
    list.shown_end = if list.movie_len == 0 { 0 } else { list.shown_end };
    Some(list)
}

/// The runs of `edits` that each go forward in media time.
pub(crate) fn runs(edits: &[Edit]) -> impl Iterator<Item = &[Edit]> {
    edits.chunk_by(|last, next| next.media >= last.end_media())
}

/// What an audio or a caption track keeps of the media before its first edit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lead {
    Nothing,
    /// All of it, the decoder priming.
    Priming,
    /// The decoder priming behind an empty edit, hidden but for the samples from this media
    /// time on, the one the edit splits.
    Late(i64),
    /// The samples from this media time on, the one the edit splits.
    Split(i64),
    /// Of captions the one up where an edit starts, from there on. None of the others.
    Up,
    /// Behind a step back the sound each edit splits, from ahead of its start as [`Lead::Split`].
    Each,
}

impl Lead {
    /// Whether a sample at media time `media` before the first edit is kept.
    pub(crate) fn keeps(self, media: i64) -> bool {
        match self {
            Lead::Nothing | Lead::Up | Lead::Each => false,
            Lead::Priming | Lead::Late(_) => true,
            Lead::Split(from) => media >= from,
        }
    }

    /// Whether a sample it keeps at media time `media` is decoded and not shown.
    pub(crate) fn hides(self, media: i64) -> bool {
        matches!(self, Lead::Late(from) if media < from)
    }
}

pub(crate) fn edit_of(edits: &[Edit], m: i64) -> Option<usize> {
    let after = edits.partition_point(|e| e.media <= m);
    let k = after.checked_sub(1)?;
    (m < edits[k].end_media()).then_some(k)
}

/// When a sample at media time `m` is shown that the edit behind it splits, ahead of its start.
pub(crate) fn split_stamp(edits: &[Edit], m: i64) -> i64 {
    let next = edits.get(edits.partition_point(|edit| edit.media <= m));
    next.map_or(m, |next| next.start.saturating_sub(next.media.saturating_sub(m)))
}

/// The start of the first edit presenting media past `m`, or the end of the last edit.
pub(crate) fn hidden_stamp(edits: &[Edit], m: i64) -> i64 {
    let after = edits.partition_point(|e| e.media <= m);
    match edits.get(after) {
        Some(next) => next.start,
        None => edits.last().map_or(0, Edit::end),
    }
}

// Cold path, once per track.
#[allow(clippy::disallowed_methods)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn apply(samples: &mut [Sample], kind: TrackKind, list: &EditList) -> Option<usize> {
    apply_lead(samples, &[], (kind, true, false), list)
}

/// [`apply`], audio keeping what lies before its first edit as priming when `primed`, else only
/// the sample the edit splits, see [`EditList::splits`]. A caption of a `text` track up where an
/// edit starts is shown from there, as sound with `text` set is, which one behind a step back
/// splits, from ahead of it. `ends` holds when each sample does, none for right at the next.
// Cold path, once per track.
#[allow(clippy::disallowed_methods)]
pub(crate) fn apply_lead(
    samples: &mut [Sample],
    ends: &[i64],
    (kind, primed, text): (TrackKind, bool, bool),
    list: &EditList,
) -> Option<usize> {
    let edits = &list.edits;
    let reaches = |i: usize, media: i64| ends.get(i).is_none_or(|&end| end > media);
    let mut needed: Vec<(usize, usize)> = Vec::new();
    for (i, s) in samples.iter().enumerate().filter(|_| text) {
        let up = |edit: &Edit| s.pts() < edit.media && reaches(i, edit.media);
        if edit_of(edits, s.pts()).is_none() && edits.iter().any(up) {
            needed.push((i, i));
        }
    }
    let mut shown = vec![(usize::MAX, 0usize); edits.len()];
    let mut any = false;
    for (i, s) in samples.iter().enumerate() {
        if let Some(k) = edit_of(edits, s.pts()) {
            let (first, last) = &mut shown[k];
            (*first, *last, any) = ((*first).min(i), (*last).max(i), true);
        }
    }
    if !any && needed.is_empty() {
        return None;
    }
    if kind == TrackKind::Video {
        let mut firsts: Vec<(usize, usize, Edit)> = (shown.iter().zip(edits))
            .filter(|(range, _)| range.0 != usize::MAX)
            .map(|(range, edit)| (range.0, range.1, *edit))
            .collect();
        firsts.sort_unstable_by_key(|&(first, last, _)| (first, last));
        let (mut key, mut before, mut at) = (0usize, 0usize, 0usize);
        for (i, s) in samples.iter().enumerate() {
            if at == firsts.len() {
                break;
            }
            if s.sync() {
                (before, key) = (key, i);
            }
            while let Some(&(_, last, edit)) = firsts.get(at).filter(|f| f.0 == i) {
                // a picture the edit shows ahead of the key it follows needs the key before
                let (shown, end) = (samples[key].pts(), edit.end_media());
                let led = |s: &Sample| !s.sync() && (edit.media..end.min(shown)).contains(&s.pts());
                let back = samples[key + 1..].iter().take(32).any(led);
                needed.push((if back { before } else { key }, last));
                at += 1;
            }
        }
        needed.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::with_capacity(needed.len());
        for (a, b) in needed {
            match merged.last_mut() {
                Some(m) if a <= m.1.saturating_add(1) => m.1 = m.1.max(b),
                _ => merged.push((a, b)),
            }
        }
        needed = merged;
    }
    let first = edits[0];
    let split = || {
        let early = samples.iter().enumerate().filter(|(_, sample)| sample.pts() < first.media);
        // the first of those at the latest time
        let before = early.rev().max_by_key(|(_, sample)| sample.pts());
        let at_edit = samples.iter().any(|sample| sample.pts() == first.media);
        before.filter(|(i, _)| !at_edit && reaches(*i, first.media)).map(|(_, one)| one.pts())
    };
    let lead = match (kind, primed, first.start) {
        _ if text => Lead::Nothing,
        (TrackKind::Audio, true, 0) => Lead::Priming,
        (TrackKind::Audio, true, _) => Lead::Late(split().unwrap_or(first.media)),
        (TrackKind::Audio, false, _) if list.splits() => split().map_or(Lead::Nothing, Lead::Split),
        _ => Lead::Nothing,
    };
    let (mut kept, mut range) = (0usize, 0usize);
    for i in 0..samples.len() {
        let mut s = samples[i];
        let m = s.pts();
        while needed.get(range).is_some_and(|r| r.1 < i) {
            range += 1;
        }
        let pts = match edit_of(edits, m) {
            Some(k) => Some(edits[k].start.saturating_add(m - edits[k].media)),
            None if needed.get(range).is_some_and(|r| r.0 <= i) => {
                if !text {
                    s.hide();
                }
                let sound = kind == TrackKind::Audio;
                Some(if sound { split_stamp(edits, m) } else { hidden_stamp(edits, m) })
            }
            None if m < first.media && lead.keeps(m) => {
                if lead.hides(m) {
                    s.hide();
                }
                Some(first.start.saturating_add(m - first.media))
            }
            None => None,
        };
        let Some(pts) = pts else { continue };
        s.present_at(pts);
        samples[kept] = s;
        kept += 1;
    }
    Some(kept)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(segment_duration: u64, media_time: i64) -> ElstEntry {
        ElstEntry { segment_duration, media_time, media_rate: RATE_ONE }
    }

    fn track(rows: &[(i64, bool)]) -> Vec<Sample> {
        rows.iter()
            .enumerate()
            .map(|(i, &(pts, sync))| Sample::new(0, i as u64 * 10, 10, i as i64, pts, sync))
            .collect::<Result<_, _>>()
            .expect("samples")
    }

    fn times(samples: &[Sample]) -> Vec<(i64, bool)> {
        samples.iter().map(|s| (s.pts(), s.hidden())).collect()
    }

    #[test]
    fn a_list_is_followed_in_media_ticks() {
        let list = follow(&[entry(500, -1), entry(1000, 0)], 90_000, 1000).unwrap();
        assert_eq!(list.edits, [Edit { start: 45_000, media: 0, len: 90_000 }]);
        assert_eq!((list.movie_len, list.refused), (1500, None));
        let dwell = ElstEntry { media_rate: 0, ..entry(100, 3000) };
        let list = follow(&[entry(100, 0), dwell, entry(100, 9000)], 600, 1000).unwrap();
        assert_eq!(
            list.edits.iter().map(|e| (e.start, e.media)).collect::<Vec<_>>(),
            [(0, 0), (120, 9000)]
        );
        let fast = ElstEntry { media_rate: 2 * RATE_ONE, ..entry(100, 500) };
        let list = follow(&[entry(100, 0), fast, entry(100, 900)], 1000, 1000).unwrap();
        assert_eq!((list.edits.len(), list.refused), (1, Some(EditRefusal::Rate)));
        // as the first one it says when the track starts
        let list = follow(&[entry(200, -1), fast, entry(100, 900)], 1000, 1000).unwrap();
        assert_eq!(list.edits, [Edit { start: 200, media: 500, len: i64::MAX }]);
        assert_eq!((list.movie_len, list.refused), (0, Some(EditRefusal::Rate)));
        assert_eq!(follow(&[entry(1, 0)], 44_100, 1000).unwrap().edits[0].len, 45);
        assert_eq!(follow(&[entry(0, 7)], 1000, 1000).unwrap().edits[0].len, i64::MAX);
        assert!(follow(&[], 1000, 1000).is_none());
    }

    #[test]
    fn an_overlap_of_a_rounded_movie_tick_is_no_step_back() {
        // 44.1 kHz cut at 76645, 1028.98 ticks of 600 behind 1014, rounded to 1029
        let list = follow(&[entry(1029, 1014), entry(600, -1), entry(1800, 76_645)], 44_100, 600);
        let list = list.unwrap();
        assert_eq!(list.refused, None);
        assert_eq!(
            list.edits,
            [
                Edit { start: 0, media: 1014, len: 75_631 },
                Edit { start: 119_732, media: 76_645, len: 132_300 }
            ]
        );
        // a tick is 74 of the media here, the first edit ends at 76646
        let back = |media_time: i64| {
            let entries = [entry(1029, 1014), entry(1800, media_time)];
            follow(&entries, 44_100, 600).unwrap().again.len()
        };
        assert_eq!((back(76_572), back(76_571)), (0, 1));
        // no overlap reaches back to where the edit before starts, nor into one that is open
        let list = follow(&[entry(1, 1000), entry(100, 1000)], 44_100, 600).unwrap();
        assert_eq!((list.edits.len(), list.again.len(), list.refused), (1, 1, None));
        let list = follow(&[entry(0, 0), entry(100, 5000)], 44_100, 0).unwrap();
        assert_eq!((list.edits.len(), list.refused), (1, Some(EditRefusal::Backwards)));
    }

    #[test]
    fn what_goes_back_is_kept_apart_in_runs_that_go_forward() {
        let entries = [(100, 500), (50, 0), (50, 80), (30, -1), (100, 500), (100, 550), (0, 0)];
        let entries = entries.map(|(len, media)| entry(len, media));
        let list = follow(&entries, 1000, 1000).unwrap();
        assert_eq!(list.edits, [Edit { start: 0, media: 500, len: 100 }]);
        let starts = |run: &[Edit]| run.iter().map(|e| (e.start, e.media)).collect::<Vec<_>>();
        let of: Vec<_> = runs(&list.again).map(starts).collect();
        let want = [vec![(100, 0), (150, 80), (230, 500)], vec![(330, 550)], vec![(430, 0)]];
        assert_eq!((of, list.refused, list.shown_end), (Vec::from(want), None, 0));
        // nothing is told apart from the rest of the media, and no edit starts before it
        for last in [entry(100, 0), entry(100, -7)] {
            let list = follow(&[entries.as_slice(), &[last]].concat(), 1000, 1000).unwrap();
            assert_eq!((list.again.len(), list.refused), (5, Some(EditRefusal::Backwards)));
        }
        let list = follow(&[entry(100, 500), entry(70, 0), entry(9, -1)], 1000, 1000).unwrap();
        assert_eq!((list.movie_len, list.shown_end), (179, 170));
    }

    #[test]
    fn an_empty_edit_or_one_open_to_the_end_states_no_length() {
        // ffmpeg's fragmented form, 80 ms empty, then the media to its end
        let list = follow(&[entry(80, -1), entry(0, 1024)], 12_800, 1000).unwrap();
        assert_eq!(list.edits, [Edit { start: 1024, media: 1024, len: i64::MAX }]);
        assert_eq!(list.movie_len, 0);
        assert_eq!(follow(&[entry(80, -1)], 12_800, 1000).unwrap().movie_len, 0);
        assert_eq!(follow(&[entry(80, -1), entry(920, 0)], 12_800, 1000).unwrap().movie_len, 1000);
    }

    #[test]
    fn the_shown_end_is_the_last_presenting_edits_not_a_trailing_empty_ones() {
        let ends = |entries: &[ElstEntry]| {
            let list = follow(entries, 12_800, 1000).unwrap();
            (list.movie_len, list.shown_end)
        };
        assert_eq!(ends(&[entry(80, -1), entry(920, 0), entry(100, -1)]), (1100, 1000));
        assert_eq!(ends(&[entry(500, 0), entry(400, 9000)]), (900, 900));
        assert_eq!(ends(&[entry(80, -1), entry(0, 1024)]), (0, 0));
    }

    #[test]
    fn video_hides_what_an_edit_decodes_and_drops_the_rest() {
        let rows: Vec<(i64, bool)> = (0..10).map(|i| (i * 10, i % 5 == 0)).collect();
        let list = follow(&[entry(20, 0), entry(30, 70)], 1, 1).unwrap();
        let mut v = track(&rows);
        let kept = apply(&mut v, TrackKind::Video, &list).unwrap();
        let want = [
            (0, false),
            (10, false),
            (20, true),
            (20, true),
            (20, false),
            (30, false),
            (40, false),
        ];
        assert_eq!(times(&v[..kept]), want);
        assert_eq!(v[2].offset(), 50, "the sync sample the second edit decodes from");
    }

    #[test]
    fn a_reference_presented_past_the_edit_is_hidden() {
        // I0 P30 B10 B20 P60 B40 B50, decode order.
        let rows = [
            (0, true),
            (30, false),
            (10, false),
            (20, false),
            (60, false),
            (40, false),
            (50, false),
        ];
        let list = follow(&[entry(25, 0)], 1, 1).unwrap();
        let mut v = track(&rows);
        let kept = apply(&mut v, TrackKind::Video, &list).unwrap();
        assert_eq!(times(&v[..kept]), [(0, false), (25, true), (10, false), (20, false)]);
    }

    #[test]
    fn audio_keeps_its_priming_and_text_only_what_is_shown() {
        let rows: Vec<(i64, bool)> = (0..8).map(|i| (i * 10, true)).collect();
        let list = follow(&[entry(20, 15), entry(20, 60)], 1, 1).unwrap();
        let mut a = track(&rows);
        let kept = apply(&mut a, TrackKind::Audio, &list).unwrap();
        assert_eq!(
            times(&a[..kept]),
            [(-15, false), (-5, false), (5, false), (15, false), (20, false), (30, false)]
        );
        let mut t = track(&rows);
        let kept = apply(&mut t, TrackKind::Other, &list).unwrap();
        assert_eq!(times(&t[..kept]), [(5, false), (15, false), (20, false), (30, false)]);
    }

    #[test]
    fn a_list_that_shows_nothing_is_not_applied() {
        let list = follow(&[entry(20, 1000)], 1, 1).unwrap();
        let mut v = track(&[(0, true), (10, false)]);
        assert!(apply(&mut v, TrackKind::Video, &list).is_none());
        assert_eq!(times(&v), [(0, false), (10, false)]);
    }
}
