//! The access points a `sidx` states for the fragments it lists (ISO/IEC 14496-12 8.16.3).

use std::borrow::Cow;

use crate::mp4::boxes;
use crate::mp4::frag::{self, FragmentRef, Sidx, SidxRef, Tail};
use crate::mp4::reader::{MAX_INDEX_ENTRIES, Track, TrackKind, in_order};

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
fn chain(tail: &Tail) -> impl Iterator<Item = (Sidx, u64)> + '_ {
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
