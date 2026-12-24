use super::*;
use crate::buffer::BufferFlags;
use crate::id::FormatId;
use crate::memory::Memory;

/// The deepest feed an element starts.
const WINDOWS: usize = 4;

/// A pool slot larger than any window, so [`Memory::set_len`] keeps the length it is given.
fn roomy(_: &Memory) -> usize {
    u32::MAX as usize
}

/// The buffers here are views of no slot, whose drop gives nothing back to a pool.
fn drop_nothing(_: &mut Memory) {}

/// `VecDeque::remove` an element at a time, std's moves of a computed length cost the solver
/// gigabytes.
fn remove_in_steps<T, A: std::alloc::Allocator>(
    deque: &mut VecDeque<T, A>,
    index: usize,
) -> Option<T> {
    if index >= deque.len() {
        return None;
    }
    let mut carried = deque.pop_back()?;
    for left in (index..deque.len()).rev() {
        carried = std::mem::replace(&mut deque[left], carried);
    }
    Some(carried)
}

/// A window of `len` bytes read at `from`, told apart by its `pts`.
fn bytes_at(from: u64, len: u32) -> Buffer {
    let mut memory = Memory::EMPTY;
    memory.set_len(len as usize);
    Buffer {
        memory,
        pts: Timestamp(from),
        dts: Timestamp::NONE,
        duration: Timestamp::NONE,
        flags: BufferFlags::empty(),
        format: FormatId(0),
        sync: None,
    }
}

fn any_restarts() -> u64 {
    let count: u8 = kani::any();
    kani::assume(count < 128);
    u64::from(count) * RESTART
}

/// Up to [`WINDOWS`] windows asked back to back from `next` on, the first still out or early. This
/// is every state `take` and `ask` leave a feed in that has not met its end, whatever ran before.
struct Asked {
    count: usize,
    offsets: [u64; WINDOWS],
    wants: [u32; WINDOWS],
    /// Bytes each comes back with. The file may change length between two reads.
    gets: [u32; WINDOWS],
    /// The order they come in, the early ones first.
    order: [usize; WINDOWS],
    restarts: u64,
}

impl Asked {
    /// Window `index` as the source serves it.
    fn served(&self, index: usize) -> (u64, Buffer) {
        let at = self.offsets[index];
        (self.restarts | at, bytes_at(at, self.gets[index]))
    }
}

/// The first `EARLY` of `order` wait in the feed in that order, whichever windows they are.
fn any_feed<const EARLY: usize>() -> (Feed, Asked) {
    let mut feed = Feed::new(kani::any(), WINDOWS as u32);
    let start: u64 = kani::any();
    // Past it nothing is asked, see `a_restart_at_any_byte_reaches_the_end`.
    kani::assume(start <= OFFSET);
    (feed.next, feed.asked, feed.restarts) = (start, start, any_restarts());
    (feed.held, feed.end) = (kani::any(), kani::any());
    let mut asked = Asked {
        count: kani::any(),
        offsets: [0; WINDOWS],
        wants: kani::any(),
        gets: kani::any(),
        order: kani::any(),
        restarts: feed.restarts,
    };
    kani::assume(asked.count >= EARLY && asked.count <= WINDOWS);
    let mut upto = start;
    for index in 0..WINDOWS {
        kani::assume(asked.wants[index] > 0 && asked.gets[index] <= asked.wants[index]);
        asked.offsets[index] = feed.asked;
        feed.sent(asked.wants[index]);
        if index < asked.count {
            upto = feed.asked;
            kani::assume(asked.order[index] < asked.count);
            kani::assume(!asked.order[..index].contains(&asked.order[index]));
        }
    }
    feed.asks.truncate(asked.count);
    (feed.asked, feed.out) = (upto, (asked.count - EARLY) as u32);
    kani::assume(upto <= OFFSET);
    // `an_ask_goes_on_where_the_last_ended_and_never_past_the_end` keeps this.
    kani::assume(asked.count == 0 || feed.end.is_none_or(|end| upto <= end));
    for &index in &asked.order[..EARLY] {
        feed.early
            .push_back((asked.offsets[index], bytes_at(asked.offsets[index], asked.gets[index])));
    }
    (feed, asked)
}

/// What one `take` did, for the covers.
struct Took {
    count: usize,
    handed: usize,
    short: bool,
    end: Option<u64>,
    /// Bytes of the first window.
    got: u32,
    ended: bool,
}

/// Takes once from a feed with `EARLY` windows waiting and one of those out served, if any is. A
/// window is handed exactly when the first is there, and the state left is again one of
/// `any_feed` or an ended one, so the claim holds over any number of takes.
fn take_one<const EARLY: usize>() -> Took {
    let (mut feed, asked) = any_feed::<EARLY>();
    let (end, count) = (feed.end, asked.count);
    let mut served = (EARLY < count).then(|| asked.served(asked.order[EARLY]));
    let first_early = asked.order[..EARLY].contains(&0);
    let fed = feed.take_from(|| served.take());

    let taken = !first_early && EARLY < count;
    assert!(served.is_some() == (first_early && EARLY < count), "an early window goes out first");
    let out = count - EARLY - usize::from(taken);
    assert!(feed.out as usize == out, "a window is out until it comes");
    let came = first_early || (taken && asked.order[EARLY] == 0);
    let handed = usize::from(came);
    match &fed {
        Some(Fed::Window { at, buf }) => {
            assert!(came, "a window ahead of its turn");
            assert!(*at == asked.offsets[0] && buf.pts.0 == *at, "a window misplaced");
            assert!(buf.memory.len() == asked.gets[0] as usize);
            assert!(feed.pos() == *at + u64::from(asked.gets[0]));
        }
        Some(Fed::Aside { .. }) => panic!("a window came back as an aside"),
        None => assert!(!came, "a window kept back"),
    }
    let short = came && asked.gets[0] < asked.wants[0];
    if short {
        assert!(feed.ended() && feed.end == Some(feed.next) && feed.asked > feed.next);
        assert!(feed.early.is_empty() && feed.asks.is_empty(), "windows past the end kept");
        assert!(count == 1 || asked.offsets[1] > feed.next);
    } else {
        assert!(feed.end == end);
        assert!(feed.next == if handed < count { asked.offsets[handed] } else { feed.asked });
        assert!(feed.asks.len() == count - handed && feed.held() as usize == count - handed);
        for index in 0..WINDOWS {
            if index >= handed && index < count {
                assert!(feed.asks[index - handed] == (asked.offsets[index], asked.wants[index]));
            }
        }
        // What came and was not handed waits in the order it came.
        let mut waits = feed.early.iter();
        for &index in &asked.order[..(EARLY + usize::from(taken)).min(WINDOWS)] {
            if index > 0 {
                let Some((at, buf)) = waits.next() else { panic!("an early window lost") };
                assert!(*at == asked.offsets[index] && buf.pts.0 == *at);
            }
        }
        assert!(waits.next().is_none());
    }
    let took = Took { count, short, handed, end, got: asked.gets[0], ended: feed.ended() };
    std::mem::forget((feed, fed, served));
    took
}

/// What a proof compares a feed by, the buffers aside.
fn marks(feed: &Feed) -> (u64, u64, u32, Option<u64>, usize, usize, bool, u64) {
    let (early, asks) = (feed.early.len(), feed.asks.len());
    (feed.asked, feed.next, feed.out, feed.end, early, asks, feed.over, feed.restarts)
}

#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(Memory::capacity, roomy)]
#[kani::stub(std::collections::VecDeque::remove, remove_in_steps)]
#[kani::stub(<Memory as std::ops::Drop>::drop, drop_nothing)]
fn windows_go_out_in_file_order_with_none_early() {
    let took = take_one::<0>();

    kani::cover!(took.count == 0, "none is out");
    kani::cover!(took.handed == 0 && took.count == WINDOWS, "a later window waits");
    kani::cover!(took.handed == 1 && !took.short, "the first goes out at once");
    kani::cover!(took.short && took.got == 0, "nothing at all was read");
    kani::cover!(took.short && took.end.is_some(), "the file ends before the length told");
    kani::cover!(took.ended && took.count == 1 && !took.short, "the length told is met");
}

#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(Memory::capacity, roomy)]
#[kani::stub(std::collections::VecDeque::remove, remove_in_steps)]
#[kani::stub(<Memory as std::ops::Drop>::drop, drop_nothing)]
fn windows_go_out_in_file_order_with_one_early() {
    let took = take_one::<1>();

    kani::cover!(took.handed == 0, "two wait behind the first");
    kani::cover!(took.count == 1 && took.short, "the last one out waited and is short");
    kani::cover!(took.count == WINDOWS && took.short, "short with two out past it");
}

#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(Memory::capacity, roomy)]
#[kani::stub(std::collections::VecDeque::remove, remove_in_steps)]
#[kani::stub(<Memory as std::ops::Drop>::drop, drop_nothing)]
fn windows_go_out_in_file_order_with_two_early() {
    let took = take_one::<2>();

    kani::cover!(took.handed == 0, "three wait behind the first");
    kani::cover!(took.count == 2 && !took.short, "none is out, the next goes out");
    kani::cover!(took.count == WINDOWS && took.short, "early ones past the end are let go");
}

#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(Memory::capacity, roomy)]
#[kani::stub(std::collections::VecDeque::remove, remove_in_steps)]
#[kani::stub(<Memory as std::ops::Drop>::drop, drop_nothing)]
fn windows_go_out_in_file_order_with_three_early() {
    let took = take_one::<3>();

    kani::cover!(took.count == 3 && !took.short, "none is out, the next goes out");
    kani::cover!(took.count == WINDOWS && !took.short, "the first goes out past the early ones");
    kani::cover!(took.count == WINDOWS && took.short, "early ones past the end are let go");
}

#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(Memory::capacity, roomy)]
#[kani::stub(std::collections::VecDeque::remove, remove_in_steps)]
#[kani::stub(<Memory as std::ops::Drop>::drop, drop_nothing)]
fn windows_go_out_in_file_order_with_all_early() {
    let took = take_one::<4>();

    kani::cover!(!took.short, "the next goes out");
    kani::cover!(took.short, "a short one waited");
}

#[kani::proof]
#[kani::unwind(4)]
#[kani::stub(Memory::capacity, roomy)]
#[kani::stub(std::collections::VecDeque::remove, remove_in_steps)]
#[kani::stub(<Memory as std::ops::Drop>::drop, drop_nothing)]
fn windows_past_a_short_one_are_let_go_as_they_come() {
    // The state a short window leaves, see `take_one`.
    let mut feed = Feed::new(kani::any(), WINDOWS as u32);
    let (end, offset): (u64, u64) = (kani::any(), kani::any());
    kani::assume(end < offset && offset <= OFFSET);
    (feed.next, feed.end, feed.restarts) = (end, Some(end), any_restarts());
    (feed.held, feed.asked, feed.out) = (kani::any(), kani::any(), kani::any());
    kani::assume(feed.asked > offset && feed.out > 0);
    let (out, len) = (feed.out, kani::any());

    let mut served = Some((feed.restarts | offset, bytes_at(offset, len)));
    let fed = feed.take_from(|| served.take());

    assert!(fed.is_none() && served.is_none(), "a window past the end");
    assert!(feed.held() == out - 1 && feed.asks.is_empty(), "a slot kept past the end");
    assert!(feed.ended() && feed.end == Some(end) && feed.pos() == end);
    assert!(!feed.wants(u32::MAX), "asked past the end");
    assert!(feed.spent() == !feed.held, "the source is never told");

    kani::cover!(len > 0, "bytes past the end, the file grew");
    kani::cover!(feed.held() == 0, "the last one out");
    kani::cover!(feed.held, "a consumer that may go back");
    std::mem::forget((feed, fed, served));
}

#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(Memory::capacity, roomy)]
#[kani::stub(<Memory as std::ops::Drop>::drop, drop_nothing)]
fn a_restart_starts_over_at_its_byte_with_nothing_held() {
    let (mut feed, asked) = any_feed::<1>();
    let at: u64 = kani::any();
    // A short window may have left more out than the asks say.
    (feed.over, feed.out) = (kani::any(), kani::any());
    let kept = (feed.end, feed.held, feed.window, feed.depth);

    feed.restart(at);

    assert!(feed.pos() == at && feed.asked == at && feed.held() == 0 && !feed.over);
    assert!(feed.early.is_empty() && feed.asks.is_empty());
    assert!((feed.end, feed.held, feed.window, feed.depth) == kept, "what was told is forgotten");
    assert!(feed.restarts & (ASIDE | OFFSET) == 0);
    assert!(feed.restarts / RESTART == (asked.restarts / RESTART + 1) % 128);

    kani::cover!(asked.count == WINDOWS, "windows out and early");
    kani::cover!(asked.count > 0 && feed.restarts == 0, "the count of restarts wraps");
    std::mem::forget(feed);
}

#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(Memory::capacity, roomy)]
#[kani::stub(std::collections::VecDeque::remove, remove_in_steps)]
#[kani::stub(<Memory as std::ops::Drop>::drop, drop_nothing)]
fn a_window_from_before_a_restart_is_dropped_and_moves_nothing() {
    let mut feed = Feed::new(kani::any(), WINDOWS as u32);
    (feed.asked, feed.next, feed.out) = (kani::any(), kani::any(), kani::any());
    (feed.end, feed.restarts) = (kani::any(), any_restarts());
    // 127 restarts are told apart, a window still out after 128 is taken for a new one.
    let (stale, offset): (u64, u64) = (any_restarts(), kani::any());
    kani::assume(stale != feed.restarts && offset <= OFFSET);
    let before = marks(&feed);

    let mut served = Some((stale | offset, bytes_at(offset, kani::any())));
    let fed = feed.take_from(|| served.take());

    assert!(fed.is_none() && served.is_none(), "a window from before the restart");
    assert!(marks(&feed) == before, "a dropped window moved the feed");

    kani::cover!(feed.out > 0 && offset == feed.next, "at the byte waited for");
    kani::cover!(feed.ended(), "nothing more is waited for");
    std::mem::forget((feed, fed, served));
}

#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(Memory::capacity, roomy)]
#[kani::stub(std::collections::VecDeque::remove, remove_in_steps)]
#[kani::stub(<Memory as std::ops::Drop>::drop, drop_nothing)]
fn an_aside_is_handed_at_once_and_moves_no_window() {
    let (mut feed, asked) = any_feed::<1>();
    kani::assume(asked.order[0] != 0);
    let (tag, len): (u32, u32) = (kani::any(), kani::any());
    let before = marks(&feed);

    let mut served = Some((ASIDE | u64::from(tag), bytes_at(9, len)));
    let fed = feed.take_from(|| served.take());

    let Some(Fed::Aside { tag: back, buf }) = &fed else { panic!("an aside taken for a window") };
    assert!(*back == tag && buf.pts.0 == 9 && buf.memory.len() == len as usize);
    assert!(marks(&feed) == before);

    kani::cover!(u64::from(tag) == asked.offsets[0], "tagged as the window waited for");
    kani::cover!(tag == u32::MAX, "the last tag");
    std::mem::forget((feed, fed, served));
}

/// Asks once from a feed with `EARLY` windows waiting, which hold a slot as those out do. Whether
/// it stood past the end.
fn ask_one<const EARLY: usize>() -> bool {
    let (mut feed, asked) = any_feed::<EARLY>();
    let (capacity, most): (usize, u32) = (kani::any(), kani::any());
    kani::assume(capacity > 0 && asked.count < WINDOWS);
    feed.set_window(kani::any());
    let (from, held) = (feed.asked, asked.count as u32);
    // No file reaches the last byte a tag holds, so asking ends there in any case.
    let end = feed.end.unwrap_or(OFFSET).min(OFFSET);

    if feed.wants(most) {
        let (tag, len) = feed.next_ask(capacity);
        assert!(!feed.spent(), "the end is told with a window to ask");
        assert!(tag & ASIDE == 0 && tag & OFFSET == from);
        assert!(tag & !(ASIDE | OFFSET) == asked.restarts);
        assert!(len > 0 && len <= feed.window && len as usize <= capacity);
        feed.sent(len);
        assert!(feed.asked == from + u64::from(len), "a gap between two windows");
        assert!(feed.asks.back() == Some(&(from, len)));
        assert!(feed.held() == held + 1 && held < most);
        assert!(feed.asked <= end, "asked past the end");
        kani::cover!(feed.end == Some(feed.asked) && len < feed.window, "the last is cut");
        kani::cover!(len as usize == capacity && len < feed.window, "a window of a small slot");
        kani::cover!(feed.end.is_none(), "a file of no length known");
    } else {
        assert!(held >= most || from >= end);
    }
    // Asked to the end, the source is told once, or not while the consumer may go back.
    let all = feed.asked >= end;
    assert!(feed.spent() == (all && !feed.held));
    assert!(!all || !feed.wants(u32::MAX), "asked again at the end");
    feed.over |= feed.spent();
    assert!(!feed.spent(), "told twice");

    kani::cover!(all && !feed.held, "the end is told");
    kani::cover!(all && feed.held, "the end is held");
    kani::cover!(asked.count == WINDOWS - 1 && held == most, "the slots are all held");
    let past = feed.end.is_some_and(|end| from > end);
    std::mem::forget(feed);
    past
}

#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(Memory::capacity, roomy)]
#[kani::stub(<Memory as std::ops::Drop>::drop, drop_nothing)]
fn an_ask_goes_on_where_the_last_ended_and_never_past_the_end() {
    let past = ask_one::<0>();

    kani::cover!(past, "restarted past the end");
}

#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(Memory::capacity, roomy)]
#[kani::stub(<Memory as std::ops::Drop>::drop, drop_nothing)]
fn an_ask_counts_the_windows_that_wait_as_held() {
    ask_one::<2>();
}

/// A seek takes its byte from a file's index, which may name any. Nothing lies there, so the
/// first window comes back empty and has to reach the consumer, or the run never ends.
#[kani::proof]
#[kani::unwind(3)]
#[kani::stub(Memory::capacity, roomy)]
#[kani::stub(std::collections::VecDeque::remove, remove_in_steps)]
#[kani::stub(<Memory as std::ops::Drop>::drop, drop_nothing)]
fn a_restart_at_any_byte_reaches_the_end() {
    let mut feed = Feed::new(kani::any(), 1);
    let (at, capacity): (u64, usize) = (kani::any(), kani::any());
    kani::assume(capacity > 0);
    feed.restart(at);

    if feed.wants(1) {
        let (tag, len) = feed.next_ask(capacity);
        feed.sent(len);
        let mut served = Some((tag, bytes_at(at, 0)));
        let fed = feed.take_from(|| served.take());
        assert!(matches!(&fed, Some(Fed::Window { at: from, .. }) if *from == at));
        std::mem::forget((fed, served));
    }
    assert!(feed.ended() && feed.held() == 0 && feed.spent());

    kani::cover!(at < OFFSET, "a byte a tag holds");
    kani::cover!(at > OFFSET, "a byte past what a tag holds");
    std::mem::forget(feed);
}
