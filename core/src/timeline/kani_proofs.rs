use super::*;

const PUSHES: usize = PIECES + 2;

fn piece_of(id: usize, stream: u64, running: u64) -> Piece {
    let rate = Rate::unpack(id as u64 + 1 | 1 << 16);
    Piece { stream_start: Timestamp(stream), running_start: Timestamp(running), rate }
}

fn start_of(piece: &Piece, by_stream: bool) -> Timestamp {
    if by_stream { piece.stream_start } else { piece.running_start }
}

/// Pieces as `Control` writes them, each at or past the one before unless it restarts. The rate's
/// `num` names the piece.
fn fill<const COUNT: usize>(line: &Timeline) -> ([Piece; COUNT], [bool; COUNT]) {
    let mut pieces = [piece_of(0, 0, 0); COUNT];
    let mut restarts = [false; COUNT];
    for id in 0..COUNT {
        let piece = piece_of(id, kani::any(), kani::any());
        let restart = id == 0 || kani::any();
        kani::assume(piece.stream_start.is_some() && piece.running_start.is_some());
        if !restart {
            let last = &pieces[id - 1];
            kani::assume(piece.stream_start >= last.stream_start);
            kani::assume(piece.running_start >= last.running_start);
        }
        line.push(piece, restart);
        (pieces[id], restarts[id]) = (piece, restart);
    }
    (pieces, restarts)
}

fn find_is_newest_at_or_before<const COUNT: usize>() {
    let line = Timeline::new();
    let (pieces, restarts) = fill::<COUNT>(&line);
    let (at, by_stream) = (Timestamp(kani::any()), kani::any());

    let found = line.find(at, by_stream);
    let id = found.rate.num() as usize - 1;
    let oldest_kept = COUNT.saturating_sub(PIECES - 1);
    assert!(id < COUNT && id >= oldest_kept);
    assert!(found == pieces[id], "whole and not a mix of two");
    for later in id + 1..COUNT {
        assert!(!restarts[later], "never through a piece from before a seek");
        assert!(start_of(&pieces[later], by_stream) > at, "the newest that started");
    }
    let started = start_of(&found, by_stream) <= at;
    assert!(started || restarts[id] || id == oldest_kept);

    kani::cover!(!started && restarts[id] && id > oldest_kept, "before the last seek's target");
    kani::cover!(!started && !restarts[id], "before the oldest kept");
    kani::cover!(started && id + 1 < COUNT, "an older piece still holds");
    kani::cover!(at.is_none() && id + 1 == COUNT, "the newest, as a new piece is joined to");
}

#[kani::proof]
#[kani::unwind(11)]
fn a_time_maps_through_the_newest_piece_begun_and_never_one_from_before_a_seek() {
    find_is_newest_at_or_before::<PUSHES>();
}

const SLOWER: Rate = Rate::unpack(3 | 4 << 16);
const FASTER: Rate = Rate::unpack(3 | 2 << 16);

fn any_piece(rate: Rate) -> Piece {
    let (stream_start, running_start) = (Timestamp(kani::any()), Timestamp(kani::any()));
    kani::assume(stream_start.is_some() && running_start.is_some());
    Piece { stream_start, running_start, rate }
}

/// How far a round trip falls short at most, one nanosecond or what one covers at `rate`.
fn slack(rate: Rate) -> i128 {
    i128::from(rate.num().div_ceil(rate.den()))
}

fn round_trip(rate: Rate) {
    let piece = any_piece(rate);
    let stream: u64 = kani::any();
    kani::assume(stream != u64::MAX);
    let running = piece.running(stream);
    assert!(clamp(running).is_some(), "past the last time is still a time");
    let back = piece.stream(clamp(running).0);

    if running >= 0 {
        assert!(back <= i128::from(stream), "never presented ahead of what was asked");
    }
    let exact = running == i128::from(clamp(running).0);
    if exact {
        assert!(i128::from(stream) - back <= slack(rate));
    }
    if stream >= piece.stream_start.0 {
        assert!(running >= i128::from(piece.running_start.0));
    }
    kani::cover!(exact && stream > piece.stream_start.0, "behind the start");
    kani::cover!(exact && stream < piece.stream_start.0, "before the start");
    kani::cover!(running < 0, "before running time zero");
    kani::cover!(running > i128::from(Timestamp::MAX.0), "past the last running time");
}

#[kani::proof]
#[kani::solver(kissat)]
fn stream_time_to_running_time_and_back_at_a_faster_rate() {
    round_trip(FASTER);
}

#[kani::proof]
#[kani::solver(kissat)]
fn stream_time_to_running_time_and_back_at_a_slower_rate() {
    round_trip(SLOWER);
}

#[kani::proof]
#[kani::solver(kissat)]
fn stream_time_to_running_time_and_back_at_the_extreme_rates() {
    round_trip(Rate::unpack(64 | 1 << 16));
    round_trip(Rate::unpack(1 | 64 << 16));
}

/// The piece `extend` joins to `old` at `start`, by the proof below.
fn joined_to(old: &Piece, start: Timestamp) -> Piece {
    Piece { stream_start: start, running_start: clamp(old.running(start.0)), rate: FASTER }
}

#[kani::proof]
#[kani::unwind(9)]
fn a_change_of_rate_joins_the_newest_piece_and_never_before_its_start() {
    let line = Timeline::new();
    let old = any_piece(SLOWER);
    line.push(old, true);
    let asked = Timestamp(kani::any());
    line.extend(asked, SLOWER);
    assert!(line.head.load(Ordering::Relaxed) == 1, "no change is no piece");
    line.extend(asked, FASTER);
    let newest = line.find(Timestamp::MAX, true);
    if asked.is_none() {
        assert!(newest == old);
    } else {
        assert!(newest == joined_to(&old, asked.max(old.stream_start)));
        assert!(newest.running_start.is_some());
    }
    kani::cover!(asked < old.stream_start, "asked for before the newest piece");
    kani::cover!(newest.running_start == Timestamp::MAX, "joined past the last running time");
    kani::cover!(asked.is_none(), "asked for at no time");
}

/// A piece from anywhere and the one a change of rate joins to it.
fn joined() -> (Timeline, Piece) {
    let line = Timeline::new();
    let old = any_piece(SLOWER);
    line.push(old, true);
    let start = Timestamp(kani::any());
    kani::assume(start.is_some() && start >= old.stream_start);
    let new = joined_to(&old, start);
    line.push(new, false);
    (line, new)
}

fn any_two_times() -> (Timestamp, Timestamp) {
    let (early, late) = (Timestamp(kani::any()), Timestamp(kani::any()));
    kani::assume(early <= late && late.is_some());
    (early, late)
}

#[kani::proof]
#[kani::unwind(9)]
#[kani::solver(kissat)]
fn running_time_never_goes_back_across_a_change_of_rate() {
    let ((line, new), (early, late)) = (joined(), any_two_times());
    // Two times in one piece are the next proof.
    kani::assume(early <= new.stream_start && new.stream_start <= late);
    // Every caller clamps, a join past the last running time stands at it.
    assert!(clamp(line.running(early)) <= new.running_start);
    assert!(new.running_start <= clamp(line.running(late)));
    kani::cover!(early < new.stream_start && late > new.stream_start, "on both sides of the join");
}

// From one nanosecond to the next, so by induction from any time to any later one.
#[kani::proof]
#[kani::solver(kissat)]
fn running_time_never_goes_back_in_a_piece() {
    let (piece, at): (Piece, u64) = (any_piece(FASTER), kani::any());
    kani::assume(at < Timestamp::MAX.0);
    let (now, next) = (piece.running(at), piece.running(at + 1));
    assert!(now <= next && next <= now + 1);
    kani::cover!(now == next && at < piece.stream_start.0, "before its start");
    kani::cover!(now < next && at >= piece.stream_start.0, "behind its start");
}

#[kani::proof]
#[kani::unwind(9)]
fn what_is_presented_never_goes_back_where_the_rate_changes() {
    let ((line, new), (early, late)) = (joined(), any_two_times());
    kani::assume(new.running_start < Timestamp::MAX);
    assert!(line.stream(early) <= line.stream(late));
    kani::cover!(early < new.running_start && late > new.running_start, "on both sides");
}
