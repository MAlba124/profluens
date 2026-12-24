use super::*;
use crate::buffer::BufferFlags;
use crate::format::FixedFormat;
use crate::memory::Memory;

const ROWS: usize = 3;
const EVENTS: usize = 2;

/// What a consumer sees of a batch: its live rows, and its events by the rows ahead of each.
struct View<const N: usize, const M: usize> {
    rows: [(u8, u64); N],
    len: usize,
    events: [(u32, u8); M],
    waiting: usize,
}

/// A row with `id` in every field but its stamp, which is any. Its length is a bit of its own, so
/// a byte sum names the rows it counts.
fn row(id: u8) -> Buffer {
    Buffer {
        memory: Memory::stating(1 << id),
        pts: Timestamp(kani::any()),
        dts: Timestamp(id.into()),
        duration: Timestamp(100 + u64::from(id)),
        flags: BufferFlags(id.into()),
        format: FormatId(200 + u32::from(id)),
        sync: None,
    }
}

/// The id and stamp of a live row, whose other fields must still be its own.
fn seen_row(row: &Buffer) -> (u8, u64) {
    let id = row.dts.0 as u8;
    assert!(row.memory.len() == 1 << id && row.duration.0 == 100 + u64::from(id));
    assert!(row.flags.0 == u32::from(id) && row.format.0 == 200 + u32::from(id));
    (id, row.pts.0)
}

/// Stands in for the drop of a `Memory`, which gives its slot back. Rows here hold none.
fn drop_of_no_slot(memory: &mut Memory) {
    assert!(memory.slot_id().is_none());
}

fn state(id: u8) -> Event {
    Event::FormatChange(FixedFormat::new(FormatId(id.into())))
}

fn positional(id: u8) -> Event {
    Event::Offset { by: id.into() }
}

fn event_id(event: &Event) -> u8 {
    match event {
        Event::FormatChange(format) => format.family.0 as u8,
        Event::Offset { by } => *by as u8,
        _ => unreachable!(),
    }
}

/// How many rows a batch stores, how many of those are drained, and how many events wait.
#[derive(Clone, Copy)]
struct Shape {
    stored: usize,
    head: usize,
    waiting: usize,
}

/// Every way a batch of `stored` rows rests with `EVENTS` events. A batch drained to its end
/// holds no row at all. Walked one by one, a symbolic shape costs the solver far more.
fn each_drain(stored: usize, step: impl Fn(Shape)) {
    for head in 0..stored.max(1) {
        step(shape(stored, head, EVENTS));
    }
}

/// A batch of `shape` in any state its operations leave: the drained rows emptied, the events in
/// order and none past the last row, the sums kept. Rows are numbered from `first`, events too.
/// Storage is held for `spare` more rows and an event, growing it is `Vec`'s affair and dear.
fn any_batch(shape: Shape, first: u8, spare: usize) -> Batch {
    let Shape { stored, head, waiting } = shape;
    let mut batch = Batch::new(FormatId(0));
    batch.rows = Vec::with_capacity(stored + spare);
    for at in 0..stored {
        let mut new = row(first + at as u8);
        if at < head {
            new.memory = Memory::EMPTY;
        } else {
            batch.bytes += new.memory.len() as u64;
            batch.newest = later(batch.newest, new.pts);
        }
        batch.rows.push(new);
    }
    batch.head = head;
    // A row popped since may have been the newest, compacted away or not.
    if stored > 0 {
        batch.newest = later(batch.newest, Timestamp(kani::any()));
    }
    batch.events = VecDeque::with_capacity(waiting + 1);
    let mut least = 0;
    for at in 0..waiting {
        let pos: u32 = kani::any();
        kani::assume(pos >= least && pos as usize <= stored);
        least = pos;
        batch.events.push_back((pos, positional(first + at as u8)));
    }
    batch
}

fn view<const N: usize, const M: usize>(batch: &Batch) -> View<N, M> {
    let mut seen = View { rows: [(0, 0); N], len: batch.len(), events: [(0, 0); M], waiting: 0 };
    assert!(seen.len <= N && batch.events.len() <= M);
    for at in 0..N {
        if let Some(row) = batch.rows().get(at) {
            seen.rows[at] = seen_row(row);
        }
    }
    seen.waiting = batch.events.len();
    for at in 0..M {
        if let Some((pos, event)) = batch.events.get(at) {
            seen.events[at] = (pos.saturating_sub(batch.head as u32), event_id(event));
        }
    }
    seen
}

/// What `any_batch` starts from holds again, so no step leaves a state the proofs did not start
/// from, sizes aside.
fn assert_batch_state<const N: usize>(batch: &Batch) {
    assert!(batch.head < batch.rows.len() || batch.head == 0);
    assert!(!batch.rows.is_empty() || batch.newest.is_none());
    // A taken row gives its memory up at once, not when the prefix goes.
    assert!(batch.rows[..batch.head].iter().all(|row| row.memory.len() == 0));
    let mut bytes = 0;
    for at in 0..N {
        if let Some(row) = batch.rows().get(at) {
            bytes += row.memory.len() as u64;
            assert!(row.pts.is_none() || batch.newest.is_some() && batch.newest >= row.pts);
        }
    }
    assert!(batch.total_bytes() == bytes);
    let mut least = 0;
    for (pos, _) in &batch.events {
        assert!(*pos >= least && *pos as usize <= batch.rows.len());
        least = *pos;
    }
}

#[kani::proof]
#[kani::unwind(8)]
#[kani::stub(<Memory as std::ops::Drop>::drop, drop_of_no_slot)]
fn batch_pop_takes_the_next_row_and_never_passes_an_event() {
    for stored in 0..ROWS {
        each_drain(stored, pop_step);
    }
    pop_step(shape(1, 0, 0));
}

#[kani::proof]
#[kani::unwind(8)]
#[kani::stub(<Memory as std::ops::Drop>::drop, drop_of_no_slot)]
fn batch_pop_of_the_most_rows_takes_the_next_and_never_passes_an_event() {
    each_drain(ROWS, pop_step);
    pop_step(shape(3, 1, 0));
}

fn pop_step(shape: Shape) {
    let mut batch = any_batch(shape, 0, 0);
    let before: View<ROWS, EVENTS> = view(&batch);
    let barred = before.waiting > 0 && before.events[0].0 == 0;

    let front = batch.front().map(seen_row);
    let popped = batch.pop_front();
    let got = popped.as_ref().map(seen_row);
    assert!(front == got);
    let expect = if barred || before.len == 0 { None } else { Some(before.rows[0]) };
    assert!(got == expect);

    let gone = usize::from(got.is_some());
    let after: View<ROWS, EVENTS> = view(&batch);
    assert!(after.len == before.len - gone && after.waiting == before.waiting);
    for at in 0..after.len {
        assert!(after.rows[at] == before.rows[at + gone]);
    }
    for at in 0..after.waiting {
        assert!(after.events[at] == (before.events[at].0 - gone as u32, before.events[at].1));
    }
    assert_batch_state::<ROWS>(&batch);
    let empty_and_drained = batch.is_empty() && batch.has_events();
    // Where no row comes an event is due, so a span never sticks.
    let due = if got.is_none() { batch.due_event() } else { None };
    let expect = got.is_none() && before.waiting > 0;
    assert!(due.as_ref().map(event_id) == expect.then_some(before.events[0].1));

    kani::cover!(barred && before.len > 0, "a row waits behind an event");
    kani::cover!(got.is_some() && empty_and_drained, "drained to its event");
    kani::cover!(
        got.is_some() && shape.head > 0 && after.waiting == 2,
        "part drained with events ahead"
    );
    std::mem::forget((batch, popped, due));
}

/// `after` is `before` with `moved` behind it, every event still behind the same rows.
fn assert_joined<const N: usize, const M: usize>(
    after: &View<N, M>,
    before: &View<N, M>,
    moved: &View<N, M>,
) {
    assert!(after.len == before.len + moved.len);
    assert!(after.waiting == before.waiting + moved.waiting);
    for at in 0..before.len {
        assert!(after.rows[at] == before.rows[at]);
    }
    for at in 0..moved.len {
        assert!(after.rows[before.len + at] == moved.rows[at]);
    }
    for at in 0..before.waiting {
        assert!(after.events[at] == before.events[at]);
    }
    for at in 0..moved.waiting {
        let (ahead, id) = moved.events[at];
        assert!(after.events[before.waiting + at] == (before.len as u32 + ahead, id));
    }
}

#[kani::proof]
#[kani::unwind(8)]
#[kani::stub(<Memory as std::ops::Drop>::drop, drop_of_no_slot)]
fn batch_push_keeps_order_and_events_and_bounds_the_drained_prefix() {
    for stored in 0..=ROWS {
        each_drain(stored, push_step);
    }
}

fn push_step(shape: Shape) {
    let mut batch = any_batch(shape, 0, 1);
    let before: View<{ ROWS + 1 }, { EVENTS + 1 }> = view(&batch);
    let new = row(9);
    let stamp = new.pts.0;
    let bytes = batch.total_bytes() + new.memory.len() as u64;

    batch.push(new);
    batch.push_event(positional(9));

    let pushed = View { rows: [(9, stamp); _], len: 1, events: [(1, 9); _], waiting: 1 };
    assert_joined(&view(&batch), &before, &pushed);
    assert!(batch.total_bytes() == bytes);
    assert_batch_state::<{ ROWS + 1 }>(&batch);
    // The storage of a span topped up and never emptied stays within twice its live rows.
    assert!(batch.head < batch.len());

    kani::cover!(shape.head > 0 && batch.head == 0, "compacted");
    kani::cover!(batch.head > 0, "the prefix is kept while live rows outweigh it");
    std::mem::forget(batch);
}

const fn shape(stored: usize, head: usize, waiting: usize) -> Shape {
    Shape { stored, head, waiting }
}

/// Spans to join, one that can hand its storage over, one part drained and one of an event alone.
const FROM: [Shape; 3] = [shape(2, 0, 1), shape(2, 1, 1), shape(0, 0, 1)];

#[kani::proof]
#[kani::unwind(6)]
#[kani::stub(<Memory as std::ops::Drop>::drop, drop_of_no_slot)]
fn batch_append_onto_an_empty_batch_moves_every_row_and_event() {
    for onto in [shape(0, 0, 0), shape(0, 0, 1)] {
        for from in FROM {
            append_step(onto, from);
        }
    }
}

#[kani::proof]
#[kani::unwind(6)]
#[kani::stub(<Memory as std::ops::Drop>::drop, drop_of_no_slot)]
fn batch_append_behind_rows_keeps_every_row_and_event_in_place() {
    // The first compacts, the second brings no row.
    append_step(shape(2, 1, 1), FROM[1]);
    append_step(shape(3, 1, 1), FROM[2]);
}

#[kani::proof]
#[kani::unwind(6)]
#[kani::stub(<Memory as std::ops::Drop>::drop, drop_of_no_slot)]
fn batch_append_behind_a_kept_drained_prefix_keeps_every_row_and_event_in_place() {
    append_step(shape(3, 1, 1), FROM[0]);
    append_step(shape(3, 1, 1), FROM[1]);
}

fn append_step(onto: Shape, from: Shape) {
    let mut batch = any_batch(onto, 0, 2);
    let mut other = any_batch(from, 4, 0);
    let before: View<4, 2> = view(&batch);
    let moved: View<4, 2> = view(&other);
    let bytes = batch.total_bytes() + other.total_bytes();

    batch.append(&mut other);

    assert_joined(&view(&batch), &before, &moved);
    assert!(batch.total_bytes() == bytes);
    assert_batch_state::<4>(&batch);
    assert!(other.is_inert() && other.head == 0 && other.rows.is_empty());
    assert!(other.total_bytes() == 0 && other.newest().is_none());

    let last = moved.events[0].0 as usize == moved.len;
    kani::cover!(last && from.head == 1, "an event trails a part drained span");
    kani::cover!(moved.events[0].0 == 0 && from.head == 0, "an event leads the span");
    std::mem::forget((batch, other));
}

#[kani::proof]
#[kani::unwind(8)]
#[kani::stub(<Memory as std::ops::Drop>::drop, drop_of_no_slot)]
fn batch_share_copies_every_row_and_event_and_leaves_the_source() {
    let head = share_step(shape(3, 1, 1), shape(2, 1, 1));
    kani::cover!(head == 1, "a part drained span shared onto another");
}

#[kani::proof]
#[kani::unwind(8)]
#[kani::stub(<Memory as std::ops::Drop>::drop, drop_of_no_slot)]
fn batch_share_of_an_event_alone_goes_behind_the_rows_there() {
    share_step(shape(2, 1, 1), shape(0, 0, 1));
}

fn share_step(onto: Shape, from: Shape) -> usize {
    let mut other = any_batch(onto, 0, 2);
    let batch = any_batch(from, 4, 0);
    let before: View<4, 2> = view(&other);
    let shared: View<4, 2> = view(&batch);
    let bytes = batch.total_bytes() + other.total_bytes();

    batch.share_into(&mut other);

    assert_joined(&view(&other), &before, &shared);
    assert!(other.total_bytes() == bytes);
    assert_batch_state::<4>(&other);
    let none = View { rows: [(0, 0); 4], len: 0, events: [(0, 0); 2], waiting: 0 };
    assert_joined(&view(&batch), &shared, &none);
    assert_batch_state::<4>(&batch);

    let head = other.head;
    std::mem::forget((batch, other));
    head
}

/// Hands a span on under any limit, against taking its rows one by one. Returns the limit, how
/// many rows moved and how many stayed.
fn forward_step(from: Shape, onto: Shape) -> (usize, usize, usize) {
    let mut batch = any_batch(from, 4, 0);
    let mut out = any_batch(onto, 0, from.stored);
    let source: View<4, 2> = view(&batch);
    let before: View<4, 2> = view(&out);
    let bytes = batch.total_bytes() + out.total_bytes();
    let open = if source.waiting == 0 { source.len } else { source.events[0].0 as usize };
    let limit: usize = kani::any();

    let mut inputs = Inputs::limited(&mut batch, limit);
    let moved = OutBatch::new(&mut out).forward(&mut inputs);

    assert!(moved == open.min(limit) && inputs.rows_left == limit - moved);
    let front = View { rows: source.rows, len: moved, events: [(0, 0); 2], waiting: 0 };
    assert_joined(&view(&out), &before, &front);
    let left: View<4, 2> = view(&batch);
    assert!(left.len == source.len - moved && left.waiting == source.waiting);
    for at in 0..left.len {
        assert!(left.rows[at] == source.rows[moved + at]);
    }
    for at in 0..left.waiting {
        let (ahead, id) = source.events[at];
        assert!(left.events[at] == (ahead - moved as u32, id));
    }
    assert!(batch.total_bytes() + out.total_bytes() == bytes);
    assert_batch_state::<4>(&batch);
    assert_batch_state::<4>(&out);

    std::mem::forget((batch, out));
    (limit, moved, left.len)
}

fn cover_split((limit, moved, left): (usize, usize, usize)) {
    kani::cover!(moved == 0 && limit > 0, "an event holds every row");
    kani::cover!(moved == 1 && limit > 1 && left > 0, "stopped at the event");
    kani::cover!(moved == 1 && limit == 1 && left > 0, "stopped at the limit");
    kani::cover!(moved == 2 && left == 0, "all rows leave, the event stays");
}

#[kani::proof]
#[kani::unwind(6)]
#[kani::stub(<Memory as std::ops::Drop>::drop, drop_of_no_slot)]
fn batch_forward_onto_an_empty_output_splits_at_the_limit_or_the_event() {
    cover_split(forward_step(shape(2, 0, 1), shape(0, 0, 1)));
}

/// The drained rows must not come along with the storage.
#[kani::proof]
#[kani::unwind(6)]
#[kani::stub(<Memory as std::ops::Drop>::drop, drop_of_no_slot)]
fn batch_forward_of_a_part_drained_span_onto_an_empty_output_moves_only_live_rows() {
    let (_, moved, left) = forward_step(shape(2, 1, 0), shape(0, 0, 1));
    kani::cover!(moved == 1 && left == 0, "the live rows leave");
}

#[kani::proof]
#[kani::unwind(6)]
#[kani::stub(<Memory as std::ops::Drop>::drop, drop_of_no_slot)]
fn batch_forward_of_a_span_with_no_event_moves_up_to_the_limit() {
    let (limit, moved, left) = forward_step(shape(2, 0, 0), shape(0, 0, 0));
    kani::cover!(moved == 2 && limit == 2, "the whole span leaves");
    kani::cover!(moved == 1 && left == 1, "stopped at the limit");
}

#[kani::proof]
#[kani::unwind(6)]
#[kani::stub(<Memory as std::ops::Drop>::drop, drop_of_no_slot)]
fn batch_forward_behind_rows_already_out_splits_at_the_limit_or_the_event() {
    cover_split(forward_step(shape(3, 1, 1), shape(1, 0, 1)));
}

#[kani::proof]
#[kani::unwind(3)]
#[kani::stub(<Memory as std::ops::Drop>::drop, drop_of_no_slot)]
fn batch_flush_drops_the_rows_and_keeps_a_state_event_due_at_once() {
    // Drained by one row, so the event's place has to move with the front.
    let shape = shape(2, 1, 0);
    let mut batch = any_batch(shape, 0, 0);
    let keeps: bool = kani::any();
    let pos: u32 = kani::any();
    kani::assume(shape.head as u32 <= pos && pos as usize <= shape.stored);
    batch.events = VecDeque::with_capacity(1);
    batch.events.push_back((pos, if keeps { state(1) } else { positional(1) }));
    batch.eos = kani::any();

    batch.retain_state();

    assert!(batch.is_empty() && !batch.eos);
    assert!(batch.total_bytes() == 0 && batch.newest().is_none());
    assert!(batch.events.len() == usize::from(keeps));
    let due = batch.due_event();
    assert!(due.as_ref().map(event_id) == keeps.then_some(1));
    assert!(batch.is_inert());

    kani::cover!(keeps && pos == 2, "a state event behind the last row");
    kani::cover!(!keeps && pos == 1, "a positional event ahead of the rows goes with them");
    std::mem::forget((batch, due));
}

#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(<Memory as std::ops::Drop>::drop, drop_of_no_slot)]
fn batch_within_shows_the_longest_run_inside_the_room_and_never_nothing() {
    for (stored, head) in [(0, 0), (1, 0), (3, 0), (3, 1)] {
        within_step(Shape { stored, head, waiting: 0 });
    }
}

fn within_step(shape: Shape) {
    let batch = any_batch(shape, 0, 0);
    let room = Timestamp(kani::any());
    kani::assume(room.is_some());

    let shown = batch.within(room);

    let rows = batch.rows();
    // At least one, so a pass always gets on.
    assert!(shown >= 1 && shown <= rows.len().max(1));
    let first = rows.first().map_or(Timestamp::NONE, |row| row.pts);
    let inside = |at: usize| {
        let pts = rows[at].pts;
        // A row stamped before the first is no way behind it.
        let behind = if pts < first { 0 } else { pts.0.wrapping_sub(first.0) };
        first.is_none() || pts.is_none() || behind < room.0
    };
    if room == Timestamp::ZERO && first.is_some() {
        assert!(shown == 1);
    } else {
        for at in 0..shown.min(rows.len()) {
            assert!(inside(at));
        }
        assert!(shown >= rows.len() || !inside(shown));
    }

    kani::cover!(shown == 2 && rows.len() == 3, "the third row is past the room");
    kani::cover!(rows.len() == 2 && rows[1].pts < first, "a row stamped before the first");
    kani::cover!(rows.len() == 3 && first.is_none(), "an unstamped span shows whole");
    kani::cover!(room == Timestamp::ZERO && shown == 1, "no room still shows one row");
    std::mem::forget(batch);
}
