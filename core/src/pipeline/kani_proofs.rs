//! The time to byte [`Index`]. Entries ascend strictly by time below `NONE`, as every demuxer
//! builds them. Their bytes are in any order, Cues may be out of it.

use super::*;

/// An index of up to `N` entries and which of them the stretch before was not read.
struct Case<const N: usize> {
    index: Index,
    skipped: [bool; N],
}

fn some_time() -> Timestamp {
    let time = Timestamp(kani::any());
    kani::assume(time.is_some());
    time
}

fn any_case<const N: usize>() -> Case<N> {
    let mut entries = [IndexEntry::default(); N];
    for at in 0..N {
        let time_ns = some_time().0;
        kani::assume(at == 0 || entries[at - 1].time_ns < time_ns);
        let (byte, restart, restart_ns) = (kani::any(), kani::any(), kani::any());
        // a track is read from its keyframe or from ahead of it
        kani::assume(restart <= byte && restart_ns <= time_ns);
        entries[at] = IndexEntry { time_ns, byte, restart, restart_ns };
    }
    let count: usize = kani::any();
    kani::assume(count <= N);
    let skipped: [bool; N] = kani::any();
    let (mut unread, mut listed) = ([0; N], 0);
    for at in 0..N {
        if at < count && skipped[at] {
            unread[listed] = entries[at].time_ns;
            listed += 1;
        }
    }
    let mut unread = Vec::from(unread);
    unread.truncate(listed);
    let mut entries = Vec::from(entries);
    entries.truncate(count);
    let index = Index {
        entries,
        unread,
        file_len: kani::any(),
        duration: Timestamp(kani::any()),
        complete: kani::any(),
        ..Index::default()
    };
    Case { index, skipped }
}

/// Any byte the estimate may give, by `index_estimate_stays_in_the_file`.
fn any_estimate(index: &Index, _target: u64) -> Option<u64> {
    let len = index.file_len.filter(|_| index.duration.nanos().is_some_and(|ns| ns > 0))?;
    let byte = kani::any();
    kani::assume(byte <= len);
    Some(byte)
}

/// Any byte between two entries, as the two `index_between` proofs have it.
fn any_between(before: &IndexEntry, after: &IndexEntry, target: u64) -> u64 {
    assert!(before.time_ns < target && target < after.time_ns);
    let byte = kani::any();
    kani::assume(byte == before.byte || (before.byte < byte && byte < after.byte));
    byte
}

/// What is around a target, read off the entries one by one.
struct Truth {
    floor: Option<IndexEntry>,
    next: Option<IndexEntry>,
    unknown: bool,
}

fn truth<const N: usize>(case: &Case<N>, target: u64) -> Truth {
    let (mut floor, mut next, mut skipped) = (None, None, false);
    for at in 0..case.index.entries.len() {
        let entry = case.index.entries[at];
        if entry.time_ns <= target {
            floor = Some(entry);
        } else if next.is_none() {
            (next, skipped) = (Some(entry), case.skipped[at]);
        }
    }
    let on_entry = floor.is_some_and(|entry: IndexEntry| entry.time_ns == target);
    let unread = if next.is_some() { skipped } else { floor.is_some() };
    Truth { floor, next, unknown: !case.index.complete && unread && !on_entry }
}

/// A keyframe named is the last one at or before the target, and a stretch that was not read
/// is never reported as known.
#[kani::proof]
#[kani::unwind(5)]
fn index_keyframe_is_the_last_at_or_before_the_target_and_never_a_guess() {
    let case = any_case::<3>();
    let target = some_time();
    let around = truth(&case, target.0);

    let key = case.index.keyframe(target).copied();
    assert!(key == around.floor.filter(|_| !around.unknown));
    assert!(case.index.keyframe(Timestamp::NONE).is_none());

    kani::cover!(key.is_some() && around.next.is_some(), "between two entries");
    kani::cover!(key.is_some() && around.next.is_none(), "past the last of a whole index");
    kani::cover!(around.unknown && around.next.is_some(), "inside a stretch not read");
    kani::cover!(around.unknown && around.next.is_none(), "past the last of a growing index");
    kani::cover!(around.unknown && around.floor.is_none(), "ahead of a first not read back from");
    kani::cover!(!case.index.complete && key.is_some(), "known inside a growing index");
}

/// A snap names the entry of its side, the other one only where its side has none, and nothing
/// where a keyframe may be unread.
#[kani::proof]
#[kani::unwind(5)]
fn index_snap_is_the_entry_of_its_side_and_never_a_guess() {
    let case = any_case::<3>();
    let target = some_time();
    let around = truth(&case, target.0);
    let side = match kani::any::<u8>() % 3 {
        0 => Snap::Before,
        1 => Snap::After,
        _ => Snap::Nearest,
    };

    let key = case.index.snap(target, side).copied();

    assert!(key.is_none() == (around.unknown || case.index.entries.is_empty()));
    if let (Some(key), Some(floor), Some(next)) = (key, around.floor, around.next) {
        let (behind, ahead) = (target.0 - floor.time_ns, next.time_ns - target.0);
        let takes_next = match side {
            Snap::Before => false,
            Snap::After => behind > 0,
            Snap::Nearest => ahead < behind,
        };
        assert!(key == if takes_next { next } else { floor });
    } else if let Some(key) = key {
        assert!(Some(key) == around.floor.or(around.next));
    }
    assert!(case.index.snap(Timestamp::NONE, side).is_none());

    kani::cover!(key.is_some() && key == around.next && side == Snap::Nearest, "nearer after");
    kani::cover!(key.is_some() && around.floor.is_none(), "ahead of the first");
    kani::cover!(around.unknown, "where one may be unread");
}

/// A seek lands at or before its target, at the keyframe where that is known, never behind the
/// entry before and never past the entry after. Only ahead of the first entry is it that entry.
#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(Index::estimate, any_estimate)]
#[kani::stub(between, any_between)]
fn index_resolve_lands_between_the_entries_around_the_target() {
    let case = any_case::<3>();
    let target = some_time();
    let around = truth(&case, target.0);

    let place = case.index.resolve(target);
    let Some((byte, at)) = place else {
        assert!(case.index.entries.is_empty());
        kani::cover!(true, "nothing to seek by");
        return;
    };
    let entry = |entry: IndexEntry| (entry.byte, Timestamp(entry.time_ns));
    let guess = place != around.floor.or(around.next).map(entry);
    assert!(!guess || at == target);
    assert!(!guess || around.unknown || case.index.entries.is_empty());
    if let Some(floor) = around.floor {
        assert!(at <= target && at.0 >= floor.time_ns && byte >= floor.byte);
        // what lies at the entry's byte is stamped the entry's time, not the target
        assert!(!guess || byte > floor.byte);
    }
    if let Some(next) = around.next.filter(|_| guess) {
        assert!(byte < next.byte);
    }

    kani::cover!(guess && around.floor.is_some() && around.next.is_some(), "placed between");
    kani::cover!(guess && around.floor.is_some() && around.next.is_none(), "estimated past");
    kani::cover!(guess && around.floor.is_none() && around.next.is_some(), "estimated ahead");
    kani::cover!(guess && case.index.entries.is_empty(), "estimated by no entry");
    kani::cover!(!guess && around.unknown, "a guess behind the entry is not taken");
    kani::cover!(at > target, "the first entry");
}

/// The proportional estimate never overflows, never aims past the file and is there whenever a
/// length and a duration are.
#[kani::proof]
fn index_estimate_stays_in_the_file() {
    let (len, duration, target): (u64, u64, u64) = (kani::any(), kani::any(), some_time().0);
    let index = Index { file_len: Some(len), duration: Timestamp(duration), ..Index::default() };

    let byte = index.estimate(target);
    assert!(byte.is_some() == (duration > 0 && duration < u64::MAX));
    assert!(byte.is_none_or(|byte| byte <= len));

    kani::cover!(byte.is_some_and(|byte| byte > 0 && byte < len), "inside the file");
    kani::cover!(byte == Some(len) && target > duration, "past the end");
    kani::cover!(byte.is_none(), "no duration");
}

/// The estimate is the byte as far into the file as the target is into the duration, rounded
/// down. Up to 8 bits wide, the solver does not divide by wider ones.
#[kani::proof]
fn index_estimate_is_in_proportion() {
    let (len, duration, target): (u8, u8, u8) = (kani::any(), kani::any(), kani::any());
    kani::assume(duration > 0);
    let index = Index {
        file_len: Some(len.into()),
        duration: Timestamp(duration.into()),
        ..Index::default()
    };

    let Some(byte) = index.estimate(target.into()) else {
        panic!("a length and a duration give one");
    };
    let (len, duration, target) = (u64::from(len), u64::from(duration), u64::from(target));
    if target < duration {
        assert!(byte * duration <= target * len && target * len < (byte + 1) * duration);
    } else {
        assert!(byte == len);
    }

    kani::cover!(byte > 0 && byte < len, "inside the file");
    kani::cover!(target > duration, "past the end");
}

/// A target strictly between two entries is placed from the byte of the first to below that of
/// the second, wherever the first lies. The entries are up to 8 bits apart, the solver does not
/// divide by wider spans. Wider the claim rests on `into` being below `span`.
#[kani::proof]
fn index_between_stays_below_the_entry_after() {
    let (span, bytes, into): (u8, u8, u8) = (kani::any(), kani::any(), kani::any());
    kani::assume(0 < into && into < span);
    let before = IndexEntry::key(kani::any(), kani::any());
    kani::assume(before.time_ns <= u64::MAX - 255 && before.byte <= u64::MAX - 255);
    let time_ns = before.time_ns + u64::from(span);
    let after = IndexEntry::key(time_ns, before.byte + u64::from(bytes));

    let placed = between(&before, &after, before.time_ns + u64::from(into));
    assert!(placed == before.byte || (before.byte < placed && placed < after.byte));

    kani::cover!(placed > before.byte && before.time_ns > 0, "part of the way");
    kani::cover!(placed == before.byte && bytes > 0, "less than a byte on");
}

/// Entries whose bytes are out of order place a target between them at the first.
#[kani::proof]
fn index_between_of_bytes_out_of_order_is_the_first() {
    let before = IndexEntry::key(kani::any(), kani::any());
    let after = IndexEntry::key(kani::any(), kani::any());
    let target: u64 = kani::any();
    kani::assume(before.time_ns < target && target < after.time_ns);
    kani::assume(after.byte <= before.byte);

    assert!(between(&before, &after, target) == before.byte);

    kani::cover!(after.byte < before.byte, "out of order");
}

fn any_mode() -> SeekMode {
    match kani::any::<u8>() {
        0 => SeekMode::Accurate,
        1 => SeekMode::Keyframe,
        2 => SeekMode::Key,
        _ => SeekMode::Preview,
    }
}

/// A skip goes forward to the target only over what was demuxed, inside the group being
/// presented where the reach ends there. A seek that could have been such a skip is none.
#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(Index::estimate, any_estimate)]
#[kani::stub(between, any_between)]
fn index_plan_skips_only_over_what_was_read_and_no_further_than_its_reach() {
    let case = any_case::<3>();
    let (target, position) = (some_time(), Timestamp(kani::any()));
    let around = truth(&case, target.0);
    let out = Timestamp(kani::any());
    let demuxed = kani::any::<bool>().then_some(out);
    let (mode, group) = (any_mode(), kani::any::<bool>());
    let reach = if group { Reach::Group } else { Reach::Read };

    let plan = case.index.plan(target, mode, position, demuxed, reach);
    let key = around.floor.or(around.next).filter(|_| !around.unknown);
    let read = demuxed
        .is_some_and(|out| out.is_some() && out.0 >= key.map_or(target.0, |entry| entry.time_ns));
    // a keyframe after the position and up to the target starts another group
    let leaves = !around.unknown && around.floor.is_some_and(|key| key.time_ns > position.0);
    let accurate = matches!(mode, SeekMode::Accurate | SeekMode::Preview);
    let skips = accurate && read && position < target && !(group && leaves);
    match plan {
        SeekPlan::Skip { to_time } => assert!(skips && to_time == target),
        SeekPlan::Seek { .. } => assert!(!skips),
        SeekPlan::Deferred => assert!(false),
        SeekPlan::Unseekable => assert!(case.index.entries.is_empty()),
    }

    let skip = matches!(plan, SeekPlan::Skip { .. });
    kani::cover!(skip && group && key.is_some(), "inside the group");
    kani::cover!(skip && !group && leaves, "over groups that were read");
    kani::cover!(skip && around.unknown, "where the keyframe is unknown");
    kani::cover!(!skip && accurate && read && position < target, "into a later group");
    kani::cover!(!skip && accurate && position.is_none(), "no position");
}

/// Presentation starts at the target or at the keyframe before it, and the source restarts at or
/// before both, at what the keyframe's own entry says and never at an entry a guess hit by
/// chance. Only ahead of the first entry with nothing known to lie there is it that entry.
#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(Index::estimate, any_estimate)]
#[kani::stub(between, any_between)]
fn index_restart_is_at_or_before_where_presentation_starts() {
    let mut case = any_case::<3>();
    let lead: [(u64, u64); 2] = [(0, kani::any()), (kani::any(), kani::any())];
    kani::assume(lead[1].0 > 0);
    if kani::any() {
        case.index.lead = Vec::from(lead);
    }
    let target = some_time();
    let around = truth(&case, target.0);
    let mode = any_mode();

    let plan = case.index.plan(target, mode, Timestamp::NONE, None, Reach::Read);
    let SeekPlan::Seek { to_byte, key, to_time } = plan else {
        assert!(case.index.entries.is_empty() && case.index.restart(plan).is_none());
        return;
    };
    let Some((byte, at)) = case.index.restart(plan) else {
        assert!(false);
        return;
    };
    let accurate = matches!(mode, SeekMode::Accurate | SeekMode::Preview);
    let ahead = around.floor.is_none() && !case.index.entries.is_empty();
    let first = ahead && !around.unknown;
    assert!(key.is_some() && at <= key && (at <= to_time || ahead));
    assert!(!accurate || to_time == target);
    assert!(to_time <= target || (first && !accurate));
    let led = first && accurate && !case.index.lead.is_empty();
    if led {
        let last = if lead[1].0 <= target.0 { lead[1] } else { lead[0] };
        assert!((at.0, byte) == last);
    } else {
        let entry = around.floor.or(around.next);
        let named = entry.filter(|entry| (entry.byte, entry.time_ns) == (to_byte, key.0));
        let from = named.map_or((to_byte, key.0), |entry| (entry.restart, entry.restart_ns));
        assert!((byte, at.0) == from);
    }

    kani::cover!(led && at.0 > 0, "from what lies ahead of the first entry");
    kani::cover!(first && !led && accurate && at > target, "from a first entry past the target");
    kani::cover!(byte < to_byte && at < key && !led, "a track restarts ahead of the keyframe");
    kani::cover!(around.unknown && key == target, "at a guess");
    kani::cover!(around.unknown && key < target, "at the entry behind a guess");
}

const CAPTIONS: usize = 2;

fn any_captions() -> [Caption; CAPTIONS] {
    let caption = || Caption {
        stream: kani::any(),
        time_ns: kani::any(),
        end_ns: kani::any(),
        byte: kani::any(),
    };
    let captions = [caption(), caption()];
    kani::assume(captions[0].time_ns <= captions[1].time_ns);
    captions
}

/// A stream linked while running restarts no later than its keyframe asks and at or before the
/// block of every caption that is up, and goes back for nothing else.
#[kani::proof]
#[kani::unwind(5)]
fn index_restart_for_goes_back_for_every_caption_that_is_up() {
    let mut case = any_case::<3>();
    let captions = any_captions();
    case.index.captions = Vec::from(captions);
    let (stream, at) = (kani::any(), some_time());
    let around = truth(&case, at.0);
    kani::assume(!around.unknown);

    let Some((byte, from)) = case.index.restart_for(stream, at) else {
        assert!(case.index.entries.is_empty());
        return;
    };
    let key = around.floor.or(around.next).unwrap_or_default();
    assert!(byte <= key.restart && from.0 <= key.time_ns);
    // ahead of the first entry it is the first that is read from, up to the second
    let second = case.index.entries.get(1).copied();
    let after = if around.floor.is_some() { around.next } else { second };
    let until = after.map_or(u64::MAX, |entry| entry.time_ns);
    let reach = at.0.saturating_sub(CAPTION_REACH);
    let mut asked = false;
    for caption in captions {
        let up = caption.end_ns > at.0 && caption.time_ns >= reach && caption.time_ns < until;
        if up && caption.stream == stream {
            assert!(byte <= caption.byte);
            asked = true;
        }
    }
    assert!(asked || (byte, from.0) == (key.restart, key.time_ns));

    kani::cover!(asked && byte < key.restart && from.0 < key.time_ns, "back for a caption");
    kani::cover!(!asked && around.floor.is_some(), "at the keyframe");
    kani::cover!(from > at, "the first entry");
}

/// A caption is gone back for to its block or to the entry nearest below it, no further.
#[kani::proof]
#[kani::unwind(4)]
fn index_restart_for_goes_back_no_further_than_the_caption_asks() {
    let mut case = any_case::<2>();
    let caption = any_captions()[0];
    case.index.captions = Vec::from([caption]);
    let at = some_time();
    let around = truth(&case, at.0);
    kani::assume(!around.unknown && case.index.entries.len() == 2);
    let (first, second) = (case.index.entries[0], case.index.entries[1]);

    let Some((byte, _)) = case.index.restart_for(caption.stream, at) else {
        panic!("there is an entry");
    };
    let key = around.floor.unwrap_or(first);
    let below = |entry: IndexEntry, other: IndexEntry| {
        let nearer = entry.byte < other.byte && other.byte <= caption.byte;
        byte == entry.restart && !nearer
    };
    let asked = byte == key.restart || byte == caption.byte;
    assert!(asked || below(first, second) || below(second, first));

    kani::cover!(byte < key.restart && byte < caption.byte, "from the entry below the block");
    kani::cover!(byte < key.restart && byte == caption.byte, "from the block");
}

/// Ahead of the first entry a stream linked while running restarts by the last of `lead` at or
/// before that time, and from the start of the media for a caption stream with one up or uncued.
#[kani::proof]
#[kani::unwind(5)]
fn index_restart_for_ahead_of_the_first_entry_goes_by_the_lead() {
    let mut case = any_case::<2>();
    let lead: [(u64, u64); 2] = [(0, kani::any()), (kani::any(), kani::any())];
    kani::assume(lead[1].0 > 0);
    case.index.lead = Vec::from(lead);
    let caption = any_captions()[0];
    // the media starts ahead of every caption
    kani::assume(lead[0].1 <= caption.byte);
    case.index.captions = Vec::from([caption]);
    let (stream, uncued, at) = (kani::any(), kani::any::<bool>(), some_time());
    if uncued {
        case.index.uncued = Vec::from([stream]);
    }
    let around = truth(&case, at.0);
    kani::assume(!around.unknown && around.floor.is_none() && around.next.is_some());

    let Some((byte, from)) = case.index.restart_for(stream, at) else {
        panic!("there is an entry");
    };
    let last = if lead[1].0 <= at.0 { lead[1] } else { lead[0] };
    let up = caption.stream == stream && caption.end_ns > at.0;
    assert!(!up || byte <= caption.byte);
    let asked = uncued || (up && caption.byte < last.1);
    assert!(from == at && byte == if asked { lead[0].1 } else { last.1 });

    kani::cover!(asked && !uncued && byte < last.1, "back for a caption");
    kani::cover!(uncued && byte < last.1, "back for an uncued stream");
    kani::cover!(!asked && last == lead[1], "by the last lead");
}

/// Where the keyframe is unknown a stream linked while running restarts at a guess strictly
/// between the entries around it, or by the restart of the entry behind it.
#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(Index::estimate, any_estimate)]
#[kani::stub(between, any_between)]
fn index_restart_for_where_the_keyframe_is_unknown_is_a_guess_or_an_entry() {
    let case = any_case::<3>();
    let (stream, at) = (kani::any(), some_time());
    let around = truth(&case, at.0);
    kani::assume(around.unknown);

    let Some((byte, from)) = case.index.restart_for(stream, at) else {
        panic!("there is an entry");
    };
    let guess = from == at;
    if guess {
        assert!(around.floor.is_none_or(|entry| byte > entry.byte));
        assert!(around.next.is_none_or(|entry| byte < entry.byte));
    } else if let Some(floor) = around.floor {
        assert!((byte, from.0) == (floor.restart, floor.time_ns));
    } else {
        // the first entry lies past `at`, none is behind it
        assert!(around.next.is_some_and(|next| from.0 == next.time_ns));
    }

    kani::cover!(guess && around.next.is_some(), "a guess before an entry");
    kani::cover!(guess && around.next.is_none(), "a guess past the last");
    kani::cover!(!guess && around.floor.is_some(), "at the entry behind");
    kani::cover!(!guess && around.floor.is_none(), "at the first entry");
}

/// A stream whose captions the container indexes none of restarts the whole reach back, one may
/// be up from there.
#[kani::proof]
#[kani::unwind(5)]
fn index_restart_for_an_uncued_stream_goes_the_reach_back() {
    let mut case = any_case::<3>();
    let (stream, at) = (kani::any(), some_time());
    case.index.uncued = Vec::from([stream]);
    let around = truth(&case, at.0);
    kani::assume(!around.unknown);

    let Some((byte, from)) = case.index.restart_for(stream, at) else {
        assert!(case.index.entries.is_empty());
        return;
    };
    let key = around.floor.or(around.next).unwrap_or_default();
    assert!(byte <= key.restart && from.0 <= key.time_ns);
    let back = truth(&case, at.0.saturating_sub(CAPTION_REACH)).floor;
    // no further than the reach asks
    let asks = back.map_or(key.restart, |back| back.restart.min(key.restart));
    assert!(byte == asks && from.0 == back.map_or(key.time_ns, |back| back.time_ns));

    kani::cover!(from.0 < key.time_ns, "entries back");
    kani::cover!(back.is_none() && around.floor.is_some(), "no entry as far back");
}
