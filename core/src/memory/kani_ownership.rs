//! Who owns a slot and a region, one step at a time from any well formed state of a region of
//! [`SLOTS`] slots, so a claim holds after any number of steps. One thread, loom has the orderings.
use super::*;

const SLOTS: usize = 4;
const SLOT_SIZE: usize = 64;

static MAPS: AtomicU32 = AtomicU32::new(0);
static UNMAPS: AtomicU32 = AtomicU32::new(0);
/// Whether [`map_counted`] refuses.
static REFUSES: AtomicU32 = AtomicU32::new(NEVER);
const NEVER: u32 = 0;
const MAYBE: u32 = 1;
const ALWAYS: u32 = 2;

const LAYOUT: std::alloc::Layout = match std::alloc::Layout::from_size_align(SLOTS * 64, 64) {
    Ok(layout) => layout,
    Err(_) => panic!("a valid layout"),
};

unsafe fn map_counted(_: *mut (), len: usize, _: usize, _: &CStr) -> *mut u8 {
    assert!(len <= LAYOUT.size());
    match REFUSES.load(Ordering::Relaxed) {
        NEVER => {}
        MAYBE if kani::any() => {}
        _ => return std::ptr::null_mut(),
    }
    MAPS.fetch_add(1, Ordering::Relaxed);
    unsafe { std::alloc::alloc_zeroed(LAYOUT) }
}

/// Frees the mapping, so a second unmap or a late access is a memory error to Kani.
unsafe fn unmap_counted(_: *mut (), base: *mut u8, _: usize, _: usize, _: u64) {
    UNMAPS.fetch_add(1, Ordering::Relaxed);
    unsafe { std::alloc::dealloc(base, LAYOUT) }
}

const COUNTING: Allocator =
    Allocator { ctx: std::ptr::null_mut(), map: map_counted, unmap: unmap_counted, register: None };

fn unmaps() -> u32 {
    UNMAPS.load(Ordering::Relaxed)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    Free,
    Spare,
    /// On the return stack, not folded yet.
    Returned,
    Out,
}

fn any_place() -> Place {
    match kani::any::<u8>() {
        0 => Place::Free,
        1 => Place::Spare,
        2 => Place::Returned,
        _ => Place::Out,
    }
}

type Places = [Place; SLOTS];

fn how_many(places: &Places, place: Place) -> u32 {
    places.iter().filter(|at| **at == place).count() as u32
}

/// Buffers and bytes other regions of the pool have out, small enough not to wrap the sums.
fn any_counts() -> Counts {
    let elsewhere = || {
        let count: u16 = kani::any();
        count as u64
    };
    Counts {
        out: elsewhere(),
        sized_out: elsewhere(),
        bytes_out: elsewhere(),
        recycles: elsewhere(),
        ..Counts::default()
    }
}

struct Model {
    held: Held,
    places: Places,
    counted: [bool; SLOTS],
    counts: Counts,
}

fn region_of(held: &Held) -> &Region {
    unsafe { held.region.as_ref() }
}

/// A region as [`Region::map`] makes it, `a_mapped_region_has_every_slot_free_once` is the link.
fn detached_region(kind: Kind) -> NonNull<Region> {
    let base = unsafe { map_counted(std::ptr::null_mut(), LAYOUT.size(), 64, unnamed()) };
    let small = matches!(kind, Kind::Small(_));
    let sized = || Sized { charge: AtomicU32::new(0), touched: AtomicU32::new(0) };
    let sized: Box<[Sized]> =
        if small { Box::new([sized(), sized(), sized(), sized()]) } else { Box::new([]) };
    NonNull::from(Box::leak(Box::new(Region {
        base: NonNull::new(base).unwrap(),
        len: LAYOUT.size(),
        align: 64,
        token: 0,
        stride: SLOT_SIZE,
        slot_size: SLOT_SIZE,
        allocator: COUNTING,
        kind,
        locked: false,
        counts: Box::new([const { AtomicU32::new(1) }; SLOTS]),
        next: Box::new([Next::new(1), Next::new(2), Next::new(3), Next::new(END)]),
        sized,
        pool: Weak::new(),
        head: Line(Word::new(END as u64)),
        state: Word::new(0),
        side: OnceLock::new(),
    })))
}

/// Any region whose slots lie on the free, spare and return stacks in any order, or are out.
fn any_model(kind: Kind) -> Model {
    model_with(kind, std::array::from_fn(|_| any_place()))
}

/// As [`any_model`], for a region that releases under the lock, so with nothing to fold.
fn any_locked_model() -> Model {
    let place = || if kani::any() { Place::Free } else { Place::Out };
    model_with(Kind::Small(0), std::array::from_fn(|_| place()))
}

fn model_with(kind: Kind, places: Places) -> Model {
    let region = detached_region(kind);
    let mut held = Held::new(region, false, Keep::Budget);
    held.free = END;
    let mut counts = any_counts();
    let counted: [bool; SLOTS] = std::array::from_fn(|_| kani::any());
    let order: [u8; SLOTS] = kani::any();
    let mut placed = [false; SLOTS];
    let mut word = END as u64 | if kani::any() { WANT } else { 0 };
    let shared = unsafe { region.as_ref() };
    for slot in order {
        let slot = slot as usize;
        kani::assume(slot < SLOTS && !placed[slot]);
        placed[slot] = true;
        if matches!(kind, Kind::Small(_)) {
            let charge = SLOT_SIZE as u32 | if counted[slot] { COUNTED } else { 0 };
            shared.sized[slot].charge.store(charge, Ordering::Relaxed);
        }
        let top = match places[slot] {
            Place::Free => std::mem::replace(&mut held.free, slot as u32),
            Place::Spare => std::mem::replace(&mut held.spare, slot as u32),
            Place::Returned => {
                let top = word as u32;
                let add = PUSHED + if is_counted(kind, counted[slot]) { PUSHED_COUNTED } else { 0 };
                word = ((word & !TOP) + add) | slot as u64;
                top
            }
            Place::Out => END,
        };
        shared.next[slot].store(top, Ordering::Relaxed);
        if matches!(places[slot], Place::Returned | Place::Out) {
            held.out += 1;
            charge_out(&mut counts, kind, counted[slot]);
        }
    }
    shared.head.0.store(word, Ordering::Relaxed);
    Model { held, places, counted, counts }
}

fn is_counted(kind: Kind, counted: bool) -> bool {
    matches!(kind, Kind::Small(_)) && counted
}

fn charge_out(counts: &mut Counts, kind: Kind, counted: bool) {
    match kind {
        Kind::Main => counts.out += 1,
        Kind::Small(_) => {
            counts.bytes_out += SLOT_SIZE as u64;
            counts.sized_out += counted as u64;
        }
        Kind::Exact => {}
    }
}

/// Walks the three stacks of an open region. No slot is on two or twice on one, and the pushed
/// counts of the return word match its chain.
fn places_of(model: &Model) -> Places {
    let region = region_of(&model.held);
    let word = region.head.0.load(Ordering::Relaxed);
    let mut places = [Place::Out; SLOTS];
    let mut counted = 0;
    let stacks = [
        (model.held.free, Place::Free),
        (model.held.spare, Place::Spare),
        (word as u32, Place::Returned),
    ];
    for (top, place) in stacks {
        let mut at = top;
        for _ in 0..SLOTS {
            if at == END {
                break;
            }
            assert!((at as usize) < SLOTS, "a link names a slot");
            assert!(places[at as usize] == Place::Out, "a slot is on one stack, once");
            places[at as usize] = place;
            counted += (place == Place::Returned && model.counted[at as usize]) as u64;
            at = region.next[at as usize].load(Ordering::Relaxed);
        }
        assert!(at == END, "a stack ends");
    }
    let returned = how_many(&places, Place::Returned);
    assert!((word >> 33) as u32 & 0x7FFF == returned);
    if matches!(region.kind, Kind::Small(_)) {
        assert!(word >> 48 == counted);
    } else {
        assert!(word >> 48 == 0);
    }
    assert!(model.held.out == returned + how_many(&places, Place::Out));
    places
}

fn check_take(kind: Kind) {
    let mut model = any_model(kind);
    let before = model.places;
    let keep = if kani::any() { WANT } else { 0 };
    let raised: bool = kani::any();
    let head = &unsafe { model.held.region.as_ref() }.head.0;
    let seen = head.load(Ordering::Relaxed);
    let word = if raised { raise(head) } else { take(head, keep) };
    let left = head.load(Ordering::Relaxed);
    let (out, bytes, sized) = (model.counts.out, model.counts.bytes_out, model.counts.sized_out);
    fold(&mut model.held, word, &mut model.counts);

    let after = places_of(&model);
    let mut returned = 0;
    let mut returned_counted = 0;
    for slot in 0..SLOTS {
        match before[slot] {
            Place::Out => assert!(after[slot] == Place::Out, "a slot out stays its owner's"),
            _ => assert!(
                matches!(after[slot], Place::Free | Place::Spare),
                "a returned slot is free again, none is lost"
            ),
        }
        if before[slot] == Place::Returned {
            returned += 1;
            returned_counted += model.counted[slot] as u64;
        }
    }
    // A want lost here is a group no return wakes.
    if raised {
        assert!(left == END as u64 | WANT);
    } else {
        assert!(left == if returned > 0 { END as u64 | keep } else { seen });
    }
    match kind {
        Kind::Main => {
            assert!(model.counts.out == out - returned);
            assert!(model.counts.bytes_out == bytes && model.counts.sized_out == sized);
        }
        _ => {
            assert!(model.counts.out == out);
            assert!(model.counts.bytes_out == bytes - returned * SLOT_SIZE as u64);
            assert!(model.counts.sized_out == sized - returned_counted);
        }
    }
    let is = |place| before.contains(&place);
    kani::cover!(returned == SLOTS as u64, "every slot returned");
    kani::cover!(returned == 2 && is(Place::Free) && is(Place::Spare), "a fold walks the chain");
    kani::cover!(returned == 1 && is(Place::Free) && !is(Place::Spare), "onto the spare stack");
    kani::cover!(returned == 0 && is(Place::Out), "nothing came back");
    kani::cover!(raised && returned > 0, "taken by a raise");
}

#[kani::proof]
#[kani::unwind(6)]
#[kani::solver(cadical)]
fn a_take_of_main_returns_frees_each_once_and_loses_none() {
    check_take(Kind::Main);
}

#[kani::proof]
#[kani::unwind(6)]
#[kani::solver(cadical)]
fn a_take_of_class_returns_frees_each_once_and_uncharges_exactly() {
    check_take(Kind::Small(0));
}

#[kani::proof]
#[kani::unwind(6)]
#[kani::solver(cadical)]
fn a_slot_out_is_never_handed_out_again_and_a_free_one_is_found() {
    let mut model = any_model(Kind::Main);
    let before = model.places;
    let buffers = model.counts.buffers_out();
    let keep = if kani::any() { WANT } else { 0 };
    let max: u64 = kani::any();
    let mut cursor: u32 = kani::any();
    let list = std::slice::from_mut(&mut model.held);
    let taken =
        next_slot(list, &mut cursor, &mut model.counts, keep, |counts| counts.buffers_out() < max);

    let after = places_of(&model);
    let returned = how_many(&before, Place::Returned) as u64;
    let folded = !after.contains(&Place::Returned);
    assert!(folded || how_many(&after, Place::Returned) as u64 == returned);
    assert!(model.counts.buffers_out() == buffers - if folded { returned } else { 0 });
    let under = model.counts.buffers_out() < max;
    match taken {
        Some((region, slot)) => {
            assert!(under, "nothing past the cap");
            assert!(region == model.held.region && (slot as usize) < SLOTS);
            assert!(before[slot as usize] != Place::Out, "a slot out is not handed out again");
            assert!(after[slot as usize] == Place::Out);
        }
        None => {
            assert!(folded, "refused with returns not looked at");
            assert!(!under || before == [Place::Out; SLOTS], "refused with a slot free");
        }
    }
    for slot in 0..SLOTS {
        let popped = taken.is_some_and(|(_, taken)| taken as usize == slot);
        assert!(popped || (before[slot] == Place::Out) == (after[slot] == Place::Out));
    }
    kani::cover!(taken.is_some() && before[0] == Place::Out, "a slot beside one out");
    kani::cover!(taken.is_some() && returned == 2 && folded, "a slot of the returns");
    kani::cover!(taken.is_some() && returned == 2 && !folded, "a free slot leaves the returns");
    kani::cover!(taken.is_some() && buffers >= max, "the returns bring it under the cap");
    kani::cover!(taken.is_none() && under, "every slot is out");
    kani::cover!(taken.is_none() && !under, "at the cap");
}

/// Two regions with their first slot free or none, the rest out, from any cursor.
#[kani::proof]
#[kani::unwind(6)]
fn a_take_goes_on_to_the_region_with_a_slot_free_and_leaves_a_reserve_alone() {
    let mut counts = Counts::default();
    let mut cursor: u32 = kani::any();
    let started = cursor as usize % 2;
    let free: [bool; 2] = kani::any();
    let mut list = free.map(|free| {
        let mut held = Held::new(detached_region(Kind::Small(0)), false, any_keep());
        region_of(&held).next[0].store(END, Ordering::Relaxed);
        held.free = if free { 0 } else { END };
        held
    });
    let serves = [0, 1].map(|at: usize| free[at] && list[at].keep != Keep::Reserved);
    let taken = next_slot(&mut list, &mut cursor, &mut counts, 0, |_| true);

    let Some((region, slot)) = taken else {
        assert!(serves == [false; 2], "refused with a slot free");
        kani::cover!(free == [true; 2], "only reserves have some");
        return;
    };
    let from = if region == list[0].region { 0 } else { 1 };
    assert!(region == list[from].region && slot == 0 && serves[from]);
    assert!(list[from].free == END && list[from].out == 1);
    let beside = 1 - from;
    assert!(list[beside].out == 0 && list[beside].free == if free[beside] { 0 } else { END });
    kani::cover!(from != started, "on to the other region");
}

fn no_pool<T: ?std::marker::Sized, A: std::alloc::Allocator + Clone>(
    _: &Weak<T, A>,
) -> Option<Arc<T, A>> {
    None
}

/// A view that holds the one count of `slot`.
fn view_of(region: NonNull<Region>, slot: usize) -> Memory {
    Memory { region: Some(region), slot: slot as u32, offset: 0, len: 0, side: 0 }
}

#[kani::proof]
#[kani::unwind(6)]
#[kani::solver(cadical)]
#[kani::stub(std::sync::Weak::upgrade, no_pool)]
fn a_dropped_view_puts_its_slot_back_once_and_moves_no_other() {
    let model = any_model(Kind::Small(0));
    let before = model.places;
    let slot: usize = kani::any();
    kani::assume(slot < SLOTS && before[slot] == Place::Out);
    let head = region_of(&model.held).head.0.load(Ordering::Relaxed);
    // Claims with no bytes behind them, a release touches only the claim.
    let claimed: [bool; SLOTS] = kani::any();
    let sided: bool = kani::any();
    if sided {
        let claims = Box::new(claimed.map(|taken| AtomicU32::new(taken as u32)));
        let _ = region_of(&model.held).side.set(SideArena { claims, bytes: Box::new([]) });
    }
    drop(view_of(model.held.region, slot));

    let region = region_of(&model.held);
    let mut expected = before;
    expected[slot] = Place::Returned;
    assert!(places_of(&model) == expected);
    let now = region.head.0.load(Ordering::Relaxed);
    assert!(now & WANT == 0, "the push takes the want, so it wakes once");
    assert!(now as u32 as usize == slot);
    assert!(region.counts[slot].load(Ordering::Relaxed) == 1);
    assert!(unmaps() == 0, "an open region stays mapped");
    if let Some(side) = region.side.get() {
        for at in 0..SLOTS {
            let left = side.claims[at].load(Ordering::Relaxed) != 0;
            assert!(left == (claimed[at] && at != slot), "the next owner may claim the area");
        }
    }
    kani::cover!(sided && claimed[slot], "a view with side data");
    kani::cover!(head & WANT != 0, "a return somebody waits for");
    kani::cover!(before.contains(&Place::Returned), "onto returns not folded yet");
    kani::cover!(how_many(&before, Place::Out) == SLOTS as u32, "the first return");
}

/// The state word after a close, `DETACHED` and what is out, is what the next proof starts from.
#[kani::proof]
#[kani::unwind(6)]
#[kani::solver(cadical)]
fn a_close_unmaps_a_region_with_nothing_out_and_leaves_the_rest_to_the_views() {
    let mut model = any_model(Kind::Main);
    let left = how_many(&model.places, Place::Out);
    let buffers = model.counts.out;
    let closed = close(model.held, &mut model.counts);
    assert!(closed.is_some() == (left == 0), "the closer unmaps what nobody holds");
    let returned = how_many(&model.places, Place::Returned);
    assert!(model.counts.out == buffers - returned as u64);
    let region = region_of(&model.held);
    assert!(region.state.load(Ordering::Relaxed) == DETACHED + left as u64);
    assert!(region.head.0.load(Ordering::Relaxed) == CLOSED as u64);
    let mapped = AtomicU64::new(LAYOUT.size() as u64);
    unmap_closed(closed, &mapped);
    assert!(unmaps() == (left == 0) as u32);
    assert!(left > 0 || mapped.load(Ordering::Relaxed) == 0);
    kani::cover!(left == 0 && returned == SLOTS as u32, "unmapped by the closer");
    kani::cover!(left == SLOTS as u32, "every slot out at the close");
}

/// One drop with any number of slots still out, so the views left at a close may go in any order.
#[kani::proof]
#[kani::unwind(6)]
#[kani::solver(cadical)]
#[kani::stub(std::sync::Weak::upgrade, no_pool)]
fn a_view_dropped_after_the_close_unmaps_only_as_the_last_one_out() {
    let slot: usize = kani::any();
    let left: u32 = kani::any();
    kani::assume(slot < SLOTS && left >= 1);
    let region = closed_region(slot, 1);
    unsafe { region.as_ref() }.state.store(DETACHED + left as u64, Ordering::Relaxed);
    drop(view_of(region, slot));
    assert!(unmaps() == (left == 1) as u32, "mapped until the last view goes");
    if left > 1 {
        let shared = unsafe { region.as_ref() };
        assert!(shared.state.load(Ordering::Relaxed) == DETACHED + left as u64 - 1);
        assert!(shared.head.0.load(Ordering::Relaxed) == CLOSED as u64, "nothing is pushed");
    }
    kani::cover!(left == 1, "the last one out");
    kani::cover!(left == SLOTS as u32, "the first of four");
}

/// A pool region just mapped is the state every other proof here starts its steps from.
#[kani::proof]
#[kani::unwind(6)]
#[kani::solver(cadical)]
#[kani::stub(std::sync::Weak::upgrade, no_pool)]
fn a_mapped_region_has_every_slot_free_once() {
    let slots = SLOTS as u32;
    REFUSES.store(MAYBE, Ordering::Relaxed);
    let small: bool = kani::any();
    let kind = if small { Kind::Small(0) } else { Kind::Main };
    let register: Option<RegisterFn> = if kani::any() { Some(register_or_refuse) } else { None };
    let allocator = Allocator { register, ..COUNTING };
    let mapped = Region::map(allocator, SLOT_SIZE, slots, 64, kind, false, Weak::new());
    let maps = MAPS.load(Ordering::Relaxed);
    let Some(region) = mapped else {
        assert!(register.is_some() || maps == 0);
        assert!(unmaps() == maps, "a refused region is unmapped, and only if it was mapped");
        kani::cover!(maps == 1, "a registration refused");
        kani::cover!(maps == 0, "a map refused");
        return;
    };
    assert!(maps == 1 && unmaps() == 0);
    let held = Held::new(region, false, Keep::Budget);
    let shared = region_of(&held);
    assert!(shared.next.len() == slots as usize && shared.counts.len() == slots as usize);
    assert!(shared.sized.len() == if small { slots as usize } else { 0 });
    assert!(shared.len == slots as usize * SLOT_SIZE);
    assert!(shared.state.load(Ordering::Relaxed) == 0);
    assert!(shared.head.0.load(Ordering::Relaxed) == END as u64);
    let mut at = held.free;
    let mut seen = [false; SLOTS];
    for _ in 0..slots {
        assert!(at < slots && !seen[at as usize], "each slot is free once");
        seen[at as usize] = true;
        assert!(shared.counts[at as usize].load(Ordering::Relaxed) == 1);
        at = shared.next[at as usize].load(Ordering::Relaxed);
    }
    assert!(at == END && held.spare == END && held.out == 0);
    kani::cover!(small && register.is_some(), "a class region, registered");
}

unsafe fn register_or_refuse(_: *mut (), _: *mut u8, _: usize, _: usize) -> Option<u64> {
    kani::any::<bool>().then_some(7)
}

/// A region the pool let go of with `views` on one slot, as [`exact`] makes it with one.
fn closed_region(slot: usize, views: u32) -> NonNull<Region> {
    let region = detached_region(Kind::Exact);
    let shared = unsafe { region.as_ref() };
    shared.head.0.store(CLOSED as u64, Ordering::Relaxed);
    shared.state.store(DETACHED + 1, Ordering::Relaxed);
    shared.counts[slot].store(views, Ordering::Relaxed);
    region
}

fn any_window(region: NonNull<Region>, slot: usize) -> Memory {
    let (offset, len): (u32, u32) = (kani::any(), kani::any());
    kani::assume(offset as usize <= SLOT_SIZE && len as usize <= SLOT_SIZE - offset as usize);
    Memory { region: Some(region), slot: slot as u32, offset, len, side: 0 }
}

#[kani::proof]
#[kani::unwind(6)]
#[kani::solver(cadical)]
#[kani::stub(std::sync::Weak::upgrade, no_pool)]
fn a_view_operation_moves_the_count_by_the_views_it_makes_or_ends() {
    let slot: usize = kani::any();
    let views: u32 = kani::any();
    // Past the top a clone aborts, `clones_abort_before_the_view_count_wraps` has it.
    kani::assume(slot < SLOTS && views >= 1 && views <= i32::MAX as u32);
    let region = closed_region(slot, views);
    let mut view = any_window(region, slot);
    let (offset, len) = (view.offset as usize, view.len());
    let count = || unsafe { region.as_ref() }.counts[slot].load(Ordering::Relaxed);
    assert!(view.is_unique() == (views == 1));

    match kani::any::<u8>() {
        0 => {
            let twin = std::mem::ManuallyDrop::new(view.clone());
            assert!(count() == views + 1 && twin.slot_id() == view.slot_id());
            assert!(twin.data().as_ptr() == view.data().as_ptr() && twin.len() == len);
        }
        1 => {
            let (from, wanted): (usize, usize) = (kani::any(), kani::any());
            let part = std::mem::ManuallyDrop::new(view.slice(from, wanted));
            let fits = from <= len && wanted <= len - from;
            assert!(part.is_some() == fits && count() == views + fits as u32);
            if let Some(part) = &*part {
                assert!(part.slot_id() == view.slot_id() && part.len() == wanted);
                assert!(part.offset as usize == offset + from);
            }
            kani::cover!(fits && from > 0 && wanted > 0, "a window inside the view");
            kani::cover!(from.checked_add(wanted).is_none(), "a range that wraps");
        }
        2 => {
            let taken = std::mem::ManuallyDrop::new(view.take());
            assert!(view.slot_id().is_none() && view.data().is_empty());
            drop(view);
            assert!(count() == views && taken.slot == slot as u32, "the husk ends no view");
            return;
        }
        _ => {
            drop(view);
            assert!(unmaps() == (views == 1) as u32, "the last view unmaps, no other does");
            if views > 1 {
                assert!(count() == views - 1);
            }
            kani::cover!(views == 1, "the last view");
            kani::cover!(views == i32::MAX as u32, "one of very many");
            return;
        }
    }
    assert!(unmaps() == 0);
    std::mem::forget(view);
}

const WRITTEN: usize = 1;

/// A view about to be written, one of `views`, with one byte of its slot known.
struct Written {
    region: NonNull<Region>,
    view: std::mem::ManuallyDrop<Memory>,
    at: usize,
    byte: *mut u8,
    old: u8,
}

fn any_written(views: u32) -> Written {
    let region = closed_region(WRITTEN, views);
    let at: usize = kani::any();
    kani::assume(at < SLOT_SIZE);
    let byte = unsafe { region.as_ref().slot_ptr(WRITTEN as u32).add(at) };
    let old = kani::any();
    unsafe { byte.write(old) };
    let view = std::mem::ManuallyDrop::new(any_window(region, WRITTEN));
    Written { region, view, at, byte, old }
}

fn count_of(region: NonNull<Region>, slot: usize) -> u32 {
    unsafe { region.as_ref() }.counts[slot].load(Ordering::Relaxed)
}

fn any_shared() -> u32 {
    let views = kani::any();
    kani::assume(views > 1);
    views
}

/// Stands for [`release`] where a view is left, so a copy that gave the slot back fails.
fn never_released(_: NonNull<Region>, _: u32) {
    panic!("released with a view left");
}

/// Stands for [`exact`], `a_mapped_region_has_every_slot_free_once` has the mapping.
fn exact_as_mapped(size: usize) -> Option<Memory> {
    assert!(size == SLOT_SIZE);
    Some(view_of(closed_region(0, 1), 0))
}

/// Stands for [`Memory::set_side`] where the view states no side data.
fn never_sided(_: &mut Memory, _: &[u8]) -> Result<(), SideError> {
    panic!("side data out of nowhere");
}

// The copy is written through `as_mut_full` again, the low bound keeps that from nesting.
#[kani::proof]
#[kani::unwind(2)]
#[kani::solver(cadical)]
#[kani::stub(std::sync::Weak::upgrade, no_pool)]
#[kani::stub(exact, exact_as_mapped)]
#[kani::stub(release, never_released)]
#[kani::stub(Memory::set_side, never_sided)]
fn a_write_to_a_shared_view_reaches_no_other_view() {
    let views = any_shared();
    let Written { region, mut view, at, byte, old } = any_written(views);
    let (offset, len) = (view.offset as usize, view.len());
    let new: u8 = kani::any();
    let window = view.as_mut_full();
    assert!(window.len() == SLOT_SIZE - offset, "the window is kept");
    if at >= offset {
        assert!(window[at - offset] == old, "the copy has the bytes");
        window[at - offset] = new;
    }
    assert!(unsafe { byte.read() } == old, "the others read what they had");
    assert!(view.region != Some(region) && count_of(region, WRITTEN) == views - 1);
    assert!(view.offset as usize == offset && view.len() == len && view.is_unique());
    kani::cover!(old != new && at >= offset && offset > 0, "written past an offset");
}

#[kani::proof]
#[kani::unwind(2)]
#[kani::solver(cadical)]
#[kani::stub(std::sync::Weak::upgrade, no_pool)]
#[kani::stub(heap_map, map_counted)]
#[kani::stub(release, never_released)]
fn a_refused_copy_costs_the_other_views_nothing() {
    let views = any_shared();
    let Written { region, mut view, byte, old, .. } = any_written(views);
    REFUSES.store(ALWAYS, Ordering::Relaxed);
    assert!(view.as_mut_full().is_empty() && view.slot_id().is_none(), "nothing to write to");
    assert!(count_of(region, WRITTEN) == views - 1 && unsafe { byte.read() } == old);
    assert!(take_heap_refused() == Some(Refused { bytes: SLOT_SIZE }), "and it is told");
    kani::cover!(views == 2, "the other view is alone now");
}

/// Any free stack of a region that releases under the lock, with any bytes touched.
#[kani::proof]
#[kani::unwind(6)]
#[kani::solver(cadical)]
fn a_reserve_hands_out_the_tightest_free_slot_and_keeps_the_rest() {
    let mut model = any_locked_model();
    let before = model.places;
    let touched: [u32; SLOTS] = kani::any();
    for slot in 0..SLOTS {
        region_of(&model.held).sized[slot].touched.store(touched[slot], Ordering::Relaxed);
    }
    let want: u32 = kani::any();
    let taken = pop_fit(&mut model.held, want);

    let mut expected = before;
    if let Some(slot) = taken {
        expected[slot as usize] = Place::Out;
    }
    assert!(places_of(&model) == expected, "one slot leaves the stack, the rest stay on it");
    let Some(slot) = taken else {
        assert!(before == [Place::Out; SLOTS], "refused with a slot free");
        kani::cover!(true, "every slot is out");
        return;
    };
    assert!(before[slot as usize] == Place::Free, "a slot out is not handed out again");
    let got = touched[slot as usize];
    for other in 0..SLOTS {
        if before[other] == Place::Free {
            let better = touched[other] >= want && (got < want || touched[other] < got);
            assert!(!better && (got >= want || touched[other] <= got));
        }
    }
    kani::cover!(got >= want && how_many(&before, Place::Free) == 4, "a fit among four");
    kani::cover!(got < want && how_many(&before, Place::Free) == 2, "the most touched of two");
}

/// The regions of a pool that has mapped none.
fn no_regions() -> Regions {
    Regions {
        slot_size: SLOT_SIZE,
        retired: false,
        main: Vec::new(),
        cursor: 0,
        small_cursor: [0; SMALL_CLASSES],
        since_take: 0,
        mapped: 0,
        small: [const { Vec::new() }; SMALL_CLASSES],
        classes: 0,
        reserves: 0,
        class_bytes: 0,
        takes: 0,
        asked: [0; SMALL_CLASSES],
        counts: Counts::default(),
    }
}

fn any_keep() -> Keep {
    match kani::any::<u8>() {
        0 => Keep::Budget,
        1 => Keep::Reserved,
        _ => Keep::Burst,
    }
}

/// A return to one of two regions that release under the lock.
#[kani::proof]
#[kani::unwind(6)]
#[kani::solver(cadical)]
fn a_return_under_the_lock_frees_its_slot_and_sheds_only_an_empty_region() {
    let mut model = any_locked_model();
    let before = model.places;
    let slot: usize = kani::any();
    kani::assume(slot < SLOTS && before[slot] == Place::Out);
    model.held.locked = true;
    model.held.keep = any_keep();
    let keep = model.held.keep;
    let other = Held::new(NonNull::dangling(), true, any_keep());
    let mut regions = std::mem::ManuallyDrop::new(no_regions());
    let first: bool = kani::any();
    regions.small[0] = if first { vec![model.held, other] } else { vec![other, model.held] };
    let elsewhere: u16 = kani::any();
    regions.class_bytes = LAYOUT.size() + elsewhere as usize;
    let (class_bytes, budget): (usize, u64) = (regions.class_bytes, kani::any());
    let (bytes, sized) = (model.counts.bytes_out, model.counts.sized_out);
    regions.counts = model.counts;
    let region = model.held.region;
    let closed = put_back(&mut regions, 0, region, slot as u32, budget);

    assert!(regions.counts.bytes_out == bytes - SLOT_SIZE as u64);
    assert!(regions.counts.sized_out == sized - model.counted[slot] as u64);
    let last = how_many(&before, Place::Out) == 1;
    let past = class_bytes as u64 > budget;
    let sheds = match keep {
        Keep::Budget => !first && past,
        Keep::Reserved => false,
        Keep::Burst => past,
    };
    let list = &regions.small[0];
    assert!(list.iter().any(|held| held.region == other.region), "the other region stays");
    if last && sheds {
        assert!(closed == Some(region), "nothing is out, so the closer unmaps it");
        assert!(list.len() == 1 && regions.class_bytes == elsewhere as usize);
        assert!(region_of(&model.held).head.0.load(Ordering::Relaxed) as u32 == CLOSED);
        kani::cover!(keep == Keep::Burst && first, "a burst region shed");
        kani::cover!(keep == Keep::Budget, "a second region of its class shed");
        return;
    }
    assert!(closed.is_none() && list.len() == 2 && regions.class_bytes == class_bytes);
    model.held = list[if first { 0 } else { 1 }];
    assert!(model.held.region == region);
    model.counts = Counts::default();
    let mut expected = before;
    expected[slot] = Place::Free;
    assert!(places_of(&model) == expected);
    kani::cover!(last && past, "kept past the budget");
    kani::cover!(!last && sheds, "kept for the views still out");
}

/// Stands for [`SideArena::len`], read only where a put makes the area, which is there here.
fn never_measured(_: &SideArena) -> u64 {
    panic!("the area is made twice");
}

/// One put on two slots with any claims, by a view that states no side data.
#[kani::proof]
#[kani::unwind(3)]
#[kani::solver(cadical)]
#[kani::stub(SideArena::len, never_measured)]
#[kani::stub(std::sync::Weak::upgrade, no_pool)]
fn a_side_area_is_written_only_by_the_view_that_claims_it() {
    const SIDED: usize = 2;
    let slot = 1;
    let region = closed_region(0, kani::any());
    let shared = unsafe { region.as_ref() };
    let taken: [bool; SIDED] = kani::any();
    let _ = shared.side.set(SideArena::new(SIDED).unwrap());
    let arena = shared.side.get().unwrap();
    let area = |slot: usize| unsafe { arena.at(slot as u32).cast::<[u8; 2]>().read() };
    let old: [[u8; 2]; SIDED] = kani::any();
    for slot in 0..SIDED {
        arena.claims[slot].store(taken[slot] as u32, Ordering::Relaxed);
        unsafe { arena.at(slot as u32).cast::<[u8; 2]>().write(old[slot]) };
    }
    let mut view = std::mem::ManuallyDrop::new(view_of(region, slot));
    let put: [u8; 2] = kani::any();
    let result = view.set_side(&put);

    let claimed = |slot: usize| arena.claims[slot].load(Ordering::Relaxed) != 0;
    let beside = 1 - slot;
    assert!(area(beside) == old[beside] && claimed(beside) == taken[beside]);
    assert!(claimed(slot));
    if taken[slot] {
        assert!(result == Err(SideError::Taken) && view.side().is_empty());
        assert!(area(slot) == old[slot], "another view's data is not overwritten");
    } else {
        assert!(result == Ok(()) && view.side() == put);
    }
    kani::cover!(taken[slot] && put != old[slot], "another view has it");
    kani::cover!(!taken[slot] && taken[beside], "beside a slot that has some");
}
