use super::*;

/// The slots a region keeps at most, so [`PUSHED`] and [`PUSHED_COUNTED`] hold in 15 bits.
const PUSHED_MAX: u64 = (1 << 15) - 1;

unsafe fn map_nowhere(_: *mut (), _: usize, _: usize, _: &CStr) -> *mut u8 {
    std::ptr::null_mut()
}

unsafe fn unmap_nowhere(_: *mut (), _: *mut u8, _: usize, _: usize, _: u64) {}

/// A region over `base` as `Region::map` lays it out, held by the harness, so the checker knows
/// its fields. `Region::map` itself puts it on the heap.
fn region_at(base: *mut u8, slot_size: usize, slots: u32) -> Region {
    let (align, stride, len) = region_layout(slot_size, slots, MIN_ALIGN).unwrap();
    // SAFETY: the harness unmaps nothing.
    let allocator =
        unsafe { Allocator::new(std::ptr::null_mut(), map_nowhere, unmap_nowhere, None) };
    let counts: Box<[AtomicU32]> = match slots {
        1 => Box::new([AtomicU32::new(1)]),
        _ => Box::new([AtomicU32::new(1), AtomicU32::new(1)]),
    };
    Region {
        base: NonNull::new(base).unwrap(),
        len,
        align,
        token: 1,
        stride,
        slot_size,
        allocator,
        kind: Kind::Exact,
        locked: false,
        counts,
        next: Box::new([]),
        sized: Box::new([]),
        pool: Weak::new(),
        head: Line(Word::new(CLOSED as u64)),
        state: Word::new(0),
        side: OnceLock::new(),
    }
}

fn view_of(region: &Region, slot: u32) -> Memory {
    Memory { region: Some(NonNull::from(region)), slot, offset: 0, len: 0, side: 0 }
}

#[kani::proof]
fn a_class_holds_its_request_and_the_class_below_does_not() {
    let request: usize = kani::any();

    match small_class(request) {
        Some((class, size)) => {
            assert!(class < SMALL_CLASSES);
            assert!(request <= size && size <= SIZED_TOP);
            assert!(size == class_size(class));
            assert!(size % MIN_ALIGN == 0, "the stride of a class is its size");
            assert!(class == 0 || class_size(class - 1) < request);
            assert!(request <= 256 || (size - request) * 4 < request);
        }
        None => assert!(request > SIZED_TOP),
    }

    kani::cover!(request == 0, "an empty request");
    kani::cover!(matches!(small_class(request), Some((2, _))), "the last doubling class");
    kani::cover!(matches!(small_class(request), Some((3, _))), "the first quarter class");
    kani::cover!(request == SIZED_TOP, "the top class");
    kani::cover!(request == SIZED_TOP + 1, "one past the top class");
}

#[kani::proof]
fn a_size_is_refused_only_past_what_the_refusal_names() {
    let request: usize = kani::any();
    let budget: u64 = kani::any();

    let outcome = class_within(request, budget);
    match outcome {
        Ok((_, size)) => assert!(request <= size && size as u64 <= budget),
        Err(refused) => {
            assert!(refused.n == request);
            assert!(request > refused.max || (refused.max == 0 && budget < 64));
            assert!(refused.max as u64 <= budget);
        }
    }

    kani::cover!(outcome.is_ok_and(|(_, size)| size as u64 == budget), "the whole budget");
    kani::cover!(outcome.is_err_and(|refused| refused.max == 0), "nothing served");
    kani::cover!(outcome.is_err() && request <= SIZED_TOP, "past the budget alone");
    kani::cover!(outcome.is_err_and(|refused| refused.max == SIZED_TOP), "past the top class");
}

#[kani::proof]
fn the_largest_size_a_refusal_names_is_served() {
    let budget: u64 = kani::any();
    let Err(refused) = class_within(SIZED_TOP + 1, budget) else {
        panic!("past the top class");
    };
    let served = class_within(refused.max, budget);
    if budget >= 64 {
        assert!(served.is_ok_and(|(_, size)| size == refused.max));
    } else {
        assert!(refused.max == 0 && served.is_err());
    }
    let more: usize = kani::any();
    kani::assume(more > refused.max);
    assert!(class_within(more, budget).is_err(), "nothing larger is served");

    kani::cover!(more as u64 <= budget, "a size in the budget whose class is not");
    kani::cover!(budget >= 64 && (refused.max as u64) < budget, "a budget between classes");
    kani::cover!(refused.max as u64 == budget, "a budget of one class");
}

#[kani::proof]
fn a_stride_is_aligned_and_holds_its_slot_or_there_is_no_region() {
    let (slot_size, align): (usize, usize) = (kani::any(), kani::any());
    // Past it no power of two is left, and an alignment comes from the embedder, not a file.
    kani::assume(align <= 1 << 63);

    match region_layout(slot_size, 1, align) {
        Some((align_used, stride, len)) => {
            assert!(align_used.is_power_of_two());
            assert!(align_used >= align && align_used >= MIN_ALIGN);
            assert!(stride & (align_used - 1) == 0);
            assert!(stride >= slot_size && stride >= 1);
            assert!(stride - slot_size.max(1) < align_used, "no line is wasted");
            assert!(len == stride);
            kani::cover!(!align.is_power_of_two(), "an alignment rounded up");
            kani::cover!(stride > slot_size, "a padded slot");
        }
        None => {
            assert!(slot_size > usize::MAX - align.max(MIN_ALIGN).next_power_of_two());
            kani::cover!(align <= MIN_ALIGN, "a size past the address space");
        }
    }
}

/// Neighbours only, the rest follows by induction on the slot.
fn slots_are_apart(slot_size: usize, slots: u32, align: usize) -> bool {
    let (_, stride, len) = region_layout(slot_size, slots, align).unwrap();
    let slot: u32 = kani::any();
    kani::assume(slot < slots);
    let (at, next) = (slot as usize * stride, (slot as usize + 1) * stride);
    assert!(at + slot_size <= next, "a slot ends before the next starts");
    assert!(next <= len, "and inside the mapping");
    slot + 1 == slots
}

#[kani::proof]
#[kani::solver(kissat)]
fn slots_of_a_main_region_lie_in_it_and_apart() {
    let slot_size: usize = kani::any();
    let slots: u32 = kani::any();
    let align_log: u32 = kani::any();
    // Past it a region has one slot,
    // `a_stride_is_aligned_and_holds_its_slot_or_there_is_no_region`.
    kani::assume(slot_size >= 1 && slot_size <= REGION_BYTES);
    kani::assume(slots >= 1 && slots <= SMALL_REGION_SLOTS);
    kani::assume(align_log <= 21);

    let last = slots_are_apart(slot_size, slots, 1 << align_log);
    kani::cover!(last && slots == SMALL_REGION_SLOTS, "the last of the most slots");
    kani::cover!(last && slot_size == REGION_BYTES, "the largest slot");
    kani::cover!(align_log == 21 && slot_size == 1, "a huge page a slot");
}

#[kani::proof]
#[kani::solver(kissat)]
fn slots_of_a_class_region_lie_in_it_and_apart() {
    let class: usize = kani::any();
    kani::assume(class < SMALL_CLASSES);
    let size = class_size(class);
    // A reserve maps the count it is asked for, any other region what the pool picks.
    let reserved: Option<u32> = kani::any();
    kani::assume(reserved.is_none_or(|count| count >= 1));
    let slots = reserved.unwrap_or_else(|| class_region_slots(kani::any(), size));

    let last = slots_are_apart(size, slots, MIN_ALIGN);
    kani::cover!(last && slots == 4096, "the last of the most slots");
    kani::cover!(class == SMALL_CLASSES - 1, "the top class");
    kani::cover!(last && reserved == Some(u32::MAX), "the last of the largest reserve");
}

#[kani::proof]
fn a_heap_base_is_aligned_with_a_word_before_it_and_the_length_after() {
    let raw: usize = kani::any();
    let align_log: u32 = kani::any();
    let len: usize = kani::any();
    kani::assume(align_log >= MIN_ALIGN.trailing_zeros() && align_log < usize::BITS);
    let align = 1usize << align_log;
    // `calloc` returned a block of `total` bytes that ends in the address space.
    let total = len.checked_add(align).and_then(|sum| sum.checked_add(8));
    kani::assume(raw != 0 && raw % CALLOC_ALIGN == 0);
    kani::assume(total.is_some_and(|total| raw.checked_add(total).is_some()));

    let skip = heap_skip(raw, align);
    assert!((raw + skip) & (align - 1) == 0);
    assert!(skip >= 8, "the word before the base is in the block");
    assert!(skip <= align && skip + len <= total.unwrap());
    assert!(raw & 1 == 0, "the named bit is free");

    kani::cover!(skip == 16, "the least skip");
    kani::cover!(skip == align, "a block that was aligned");
    kani::cover!(len > 0 && skip > 16 && skip < align, "a block between two multiples");
}

/// Every slot of a region may come back between two takes, so its word counts up to them all.
#[kani::proof]
fn a_region_never_has_more_slots_than_its_return_word_counts() {
    let stride: usize = kani::any();
    let slots = region_slots(stride);
    assert!(slots >= 1 && slots as u64 <= PUSHED_MAX);
    assert!(slots <= SMALL_REGION_SLOTS);
    assert!(slots == 1 || stride <= REGION_BYTES / slots as usize);

    let held: usize = kani::any();
    let class: usize = kani::any();
    kani::assume(class < SMALL_CLASSES);
    let size = class_size(class);
    let class_slots = class_region_slots(held, size);
    assert!(class_slots >= 1 && class_slots as u64 <= PUSHED_MAX);
    assert!(class_slots == 1 || size <= CLASS_REGION_BYTES / class_slots as usize);

    kani::cover!(slots == SMALL_REGION_SLOTS, "a full region of small slots");
    kani::cover!(slots == 1 && stride > REGION_BYTES, "a slot past the region bytes");
    kani::cover!(class_slots == 4096, "the most slots of a class");
    kani::cover!(class_slots == 1, "a slot a region");
}

/// As `take_main` maps it, whatever the embedder aligns slots to.
#[kani::proof]
fn a_main_region_of_more_than_a_slot_stays_within_its_bytes() {
    let (slot_size, align_log): (usize, u32) = (kani::any(), kani::any());
    kani::assume(align_log < usize::BITS);
    let align = 1usize << align_log;

    let slots = main_region_slots(slot_size, align);
    if let Some((_, _, len)) = region_layout(slot_size, slots, align) {
        assert!(slots == 1 || len <= REGION_BYTES);
        kani::cover!(slots > 1 && align > slot_size && align > MIN_ALIGN, "padded slots");
        kani::cover!(slots == 1 && len > REGION_BYTES, "one slot past the region bytes");
    }
}

/// One release onto any word a region can hold. By induction any run of them up to the slots.
#[kani::proof]
#[kani::unwind(2)]
fn a_release_adds_one_to_the_return_word_and_spills_into_no_other_field() {
    let word: u64 = kani::any();
    let slot: u32 = kani::any();
    let counted: bool = kani::any();
    let (pushed, pushed_counted) = ((word >> 33) & PUSHED_MAX, word >> 48);
    kani::assume(word as u32 != CLOSED);
    kani::assume(slot < CLOSED);
    // A slot is pushed once until it is taken, and a region has fewer than the field counts.
    kani::assume(pushed < PUSHED_MAX && pushed_counted <= pushed);

    let (head, next) = (Word::new(word), Next::new(kani::any()));
    let mut pins = 0;
    let give = give_back(&head, &next, slot, counted, || pins += 1);
    let after = head.load(Ordering::Relaxed);

    assert!(after as u32 == slot);
    assert!((after >> 33) & PUSHED_MAX == pushed + 1);
    assert!(after >> 48 == pushed_counted + counted as u64);
    assert!(after & WANT == 0);
    assert!(next.load(Ordering::Relaxed) == word as u32, "the old top is linked");
    assert!(matches!(give, Give::Wanted) == (word & WANT != 0));
    assert!((pins == 1) == (word & WANT != 0));

    kani::cover!(pushed == 0 && word as u32 == END, "the first since a take");
    kani::cover!(pushed == PUSHED_MAX - 1 && pushed_counted == pushed && counted, "both full");
    kani::cover!(word & WANT != 0, "an acquirer waits");
}

/// Any view whose window lies in its slot, one operation, and the window still does. By
/// induction any run of them. Slots up to 4 GiB, past which `offset` could not name a byte.
#[kani::proof]
#[kani::unwind(4)]
fn no_view_operation_moves_a_window_out_of_its_slot() {
    let slot_size: usize = kani::any();
    kani::assume(slot_size >= 1 && slot_size <= u32::MAX as usize);
    // The bytes are never read or written here.
    let region = region_at(std::ptr::without_provenance_mut(1 << 20), slot_size, 2);
    let mut view = view_of(&region, kani::any::<bool>() as u32);
    (view.offset, view.len) = (kani::any(), kani::any());
    kani::assume(view.offset as usize + view.len as usize <= slot_size);
    let (offset, len) = (view.offset as usize, view.len as usize);

    let inside = |view: &Memory| {
        assert!(view.offset as usize + view.len() <= slot_size);
        assert!(view.capacity() == slot_size - view.offset as usize);
        let (_, _, at) = view.device().unwrap();
        let start = view.slot as usize * region.stride;
        assert!(at >= start && at + view.capacity() <= start + slot_size);
        assert!(at + view.capacity() <= region.len);
    };
    inside(&view);

    match kani::any::<u8>() % 4 {
        0 => {
            let asked: usize = kani::any();
            view.set_len(asked);
            inside(&view);
            assert!(view.len() == asked.min(slot_size - offset));
            kani::cover!(asked > slot_size, "a length clamped to the slot");
        }
        1 => {
            let (from, count): (usize, usize) = (kani::any(), kani::any());
            let part = view.slice(from, count);
            let fits = from as u128 + count as u128 <= len as u128;
            assert!(part.is_some() == fits, "refused only out of the used bytes");
            if let Some(part) = part {
                inside(&part);
                assert!(part.offset as usize == offset + from && part.len() == count);
                assert!(part.offset as usize + part.len() <= offset + len);
                kani::cover!(from > 0 && offset > 0 && count > 0, "a slice of a slice");
                kani::cover!(count == 0 && from == len, "the empty slice at the end");
                std::mem::forget(part);
            }
            kani::cover!(from.checked_add(count).is_none(), "a range past the address space");
        }
        2 => {
            view.widen();
            inside(&view);
            assert!(view.capacity() == slot_size && view.is_empty());
        }
        _ => {
            let moved = view.take();
            inside(&moved);
            assert!(moved.offset as usize == offset && moved.len() == len);
            assert!(view.capacity() == 0 && view.is_empty() && view.data().is_empty());
            std::mem::forget(moved);
        }
    }
    std::mem::forget(view);
}

const SLOT: usize = 80;

#[repr(align(64))]
struct Bytes<const LEN: usize>([u8; LEN]);

#[kani::proof]
#[kani::unwind(4)]
fn a_write_in_one_slot_changes_no_byte_of_the_other() {
    let slot_size: usize = kani::any();
    kani::assume(slot_size >= 1 && slot_size <= SLOT);
    // The most two slots take, so a byte past the region is a byte past the block.
    let mut block = Bytes([0u8; 256]);
    let region = region_at(block.0.as_mut_ptr(), slot_size, 2);
    assert!(region.len <= 256);
    let (mut first, mut second) = (view_of(&region, 0), view_of(&region, 1));
    let (at_first, at_second, other): (usize, usize, usize) =
        (kani::any(), kani::any(), kani::any());
    kani::assume(at_first < slot_size && at_second < slot_size && other < slot_size);

    assert!(first.as_mut_full().len() == slot_size);
    first.as_mut_full()[at_first] = 1;
    second.as_mut_full()[at_second] = 2;
    first.set_len(slot_size);
    second.set_len(slot_size);
    assert!(first.data()[other] == (other == at_first) as u8);
    assert!(second.data()[other] == 2 * (other == at_second) as u8);

    let base = region.base.as_ptr() as usize;
    for view in [&first, &second] {
        let at = view.data().as_ptr() as usize;
        assert!(view.device().unwrap().2 == at - base, "the exported offset names the bytes");
        assert!(at % MIN_ALIGN == 0, "every slot is aligned");
    }
    assert!(first.as_mut_full_words().unwrap().len() == slot_size / 2, "no word past the slot");

    kani::cover!(slot_size == SLOT && at_first == SLOT - 1 && at_second == 0, "the seam");
    kani::cover!(slot_size == MIN_ALIGN && at_first == MIN_ALIGN - 1, "slots with no gap");
    std::mem::forget((first, second));
}

/// The block is made, written to its ends and freed by the layout of the word before the base.
#[kani::proof]
#[kani::unwind(2)]
fn a_heap_block_holds_its_length_and_is_freed_as_it_was_made() {
    let len: usize = kani::any();
    let align = if kani::any() { MIN_ALIGN } else { 4096 };
    kani::assume(len >= 1 && len <= 4096);
    let unnamed = CStr::from_bytes_until_nul(&[0]).unwrap();
    // SAFETY: `len` is nonzero and `align` a power of two, freed once below.
    unsafe {
        let base = heap_map(std::ptr::null_mut(), len, align, unnamed);
        kani::assume(!base.is_null());
        assert!(*base == 0 && *base.add(len - 1) == 0);
        *base = 1;
        *base.add(len - 1) = 2;
        kani::cover!(len == 4096 && align == 4096, "a page");
        kani::cover!(len == 1, "a byte");
        heap_unmap(std::ptr::null_mut(), base, len, align, 0);
    }
}

const SMALL: usize = 8;

#[kani::proof]
#[kani::unwind(10)]
fn a_copy_before_a_write_keeps_the_window_and_its_bytes() {
    let source: [u8; SMALL] = kani::any();
    // The second slot of one region into the first of another, so a mixed up slot shows.
    let mut bytes = Bytes([0u8; MIN_ALIGN + SMALL]);
    bytes.0[MIN_ALIGN..].copy_from_slice(&source);
    let (from_size, to_size): (usize, usize) = (kani::any(), kani::any());
    kani::assume(from_size >= 1 && from_size <= SMALL);
    kani::assume(to_size >= 1 && to_size <= SMALL);
    let shared = region_at(bytes.0.as_mut_ptr(), from_size, 2);
    let mut room = Bytes([0u8; SMALL]);
    let other = region_at(room.0.as_mut_ptr(), to_size, 1);
    let (mut view, mut fresh) = (view_of(&shared, 1), view_of(&other, 0));
    (view.offset, view.len) = (kani::any(), kani::any());
    let (offset, len) = (view.offset as usize, view.len as usize);
    kani::assume(offset <= from_size && len <= from_size - offset);

    view.copy_into(&shared, &mut fresh);

    let at: usize = kani::any();
    assert!(fresh.offset as usize + fresh.len() <= to_size, "inside even a smaller slot");
    if at < fresh.len() {
        assert!(fresh.data()[at] == source[offset + at]);
    }
    if to_size >= from_size {
        assert!(fresh.offset as usize == offset && fresh.len() == len);
        let room = fresh.as_mut_full();
        assert!(room.len() == to_size - offset, "room to the end of the slot and no further");
        if at < from_size - offset {
            assert!(room[at] == source[offset + at], "what follows the window comes along");
        }
    }
    assert!(view.offset as usize == offset && view.len() == len);

    kani::cover!(offset > 0 && len > 0 && to_size > from_size, "a window into a larger slot");
    kani::cover!(offset > to_size, "a window past a slot that shrank");
    std::mem::forget((view, fresh));
}

/// The whole area of any slot may be written, and no other slot reads it.
#[kani::proof]
#[kani::unwind(5)]
fn a_side_area_is_inside_the_arena_and_apart_from_the_others() {
    const SLOTS: u32 = 4;
    let arena = SideArena::new(SLOTS as usize).unwrap();
    let (slot, other): (u32, u32) = (kani::any(), kani::any());
    let (at, other_at): (usize, usize) = (kani::any(), kani::any());
    kani::assume(slot < SLOTS && other < SLOTS);
    kani::assume(at < SIDE_CAP && other_at < SIDE_CAP);

    // SAFETY: the one user of the arena, and the checker proves the bytes are in it.
    unsafe {
        arena.at(slot).add(at).write(1);
        let same = slot == other && at == other_at;
        assert!(arena.at(other).add(other_at).read() == same as u8);
    }
    assert!(arena.claims.len() == SLOTS as usize);

    kani::cover!(slot + 1 == other && at == SIDE_CAP - 1 && other_at == 0, "the seam");
    kani::cover!(slot == SLOTS - 1 && at == SIDE_CAP - 1, "the last byte of the arena");
}

/// A slice reads the bytes it names, as bytes and as the words a decoder or a mixer takes.
#[kani::proof]
#[kani::unwind(10)]
fn a_slice_reads_the_bytes_it_names_as_bytes_and_as_words() {
    let mut block = Bytes::<SMALL>(kani::any());
    let bytes = block.0;
    let region = region_at(block.0.as_mut_ptr(), SMALL, 1);
    let mut whole = view_of(&region, 0);
    whole.set_len(SMALL);
    let (from, count, at): (usize, usize, usize) = (kani::any(), kani::any(), kani::any());
    kani::assume(from <= SMALL && count <= SMALL - from);
    let part = whole.slice(from, count).unwrap();

    assert!(part.data().len() == count);
    assert!(at >= count || part.data()[at] == bytes[from + at]);
    match part.words() {
        Ok(words) => {
            assert!(words.len() == count / 2);
            if at < words.len() {
                let first = from + 2 * at;
                assert!(words[at] == u16::from_ne_bytes([bytes[first], bytes[first + 1]]));
            }
        }
        Err(_) => assert!(from % 2 == 1),
    }

    kani::cover!(count == 5 && part.words().is_ok(), "an odd tail left out");
    kani::cover!(part.words().is_err(), "an odd start");
    std::mem::forget((whole, part));
}
