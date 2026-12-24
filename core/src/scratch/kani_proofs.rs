use super::*;

/// The page and the whole mapping, small so any byte of it can be followed.
const PAGE: usize = 64;

fn small_page() -> usize {
    PAGE
}

/// Stands in for the kernel's mapping, a block of its own with any bytes in it. Real pages read
/// zero, so a proof of zeroes here does not lean on that.
fn heap_map(bytes: usize) -> Result<*mut u8, ArenaError> {
    let layout = Layout::from_size_align(bytes, PAGE).unwrap();
    // SAFETY: a reservation is never empty.
    let base = unsafe { std::alloc::alloc(layout) };
    kani::assume(!base.is_null());
    Ok(base)
}

unsafe fn heap_unmap(base: *mut u8, bytes: usize) {
    // SAFETY: from `heap_map` with the same bytes.
    unsafe { std::alloc::dealloc(base, Layout::from_size_align(bytes, PAGE).unwrap()) }
}

fn any_layout() -> Layout {
    let layout = Layout::from_size_align(kani::any(), kani::any());
    kani::assume(layout.is_ok());
    layout.unwrap()
}

/// A live block, with one byte of it written that stands for all of them.
#[derive(Clone, Copy)]
struct Block {
    ptr: NonNull<u8>,
    layout: Layout,
    at: usize,
    byte: u8,
}

impl Block {
    fn any(arena: &Arena) -> Block {
        let layout = any_layout();
        kani::assume(layout.size() > 0);
        let block = arena.allocate(layout);
        kani::assume(block.is_ok());
        let (ptr, at, byte) = (block.unwrap().cast::<u8>(), kani::any(), kani::any());
        kani::assume(at < layout.size());
        // SAFETY: inside the block.
        unsafe { ptr.add(at).write(byte) };
        Block { ptr, layout, at, byte }
    }

    fn holds_its_byte(&self) -> bool {
        // SAFETY: inside a live block.
        unsafe { self.ptr.add(self.at).read() == self.byte }
    }

    fn apart_from(&self, other: &Block) -> bool {
        let (mine, theirs) = (self.ptr.addr().get(), other.ptr.addr().get());
        mine + self.layout.size() <= theirs || theirs + other.layout.size() <= mine
    }
}

fn base_of(arena: &Arena) -> usize {
    arena.alloc_bytes(0).unwrap().as_ptr().addr() - arena.used()
}

#[kani::proof]
#[kani::stub(stein_arena::page, small_page)]
#[kani::stub(stein_arena::map, heap_map)]
#[kani::stub(stein_arena::unmap, heap_unmap)]
fn a_block_is_aligned_inside_the_mapping_and_past_every_live_one() {
    let arena = Arena::with_cap(PAGE);
    let handed_out: usize = kani::any();
    kani::assume(handed_out <= PAGE);
    arena.alloc_bytes(handed_out).unwrap();
    let base = base_of(&arena);
    let layout = any_layout();
    let (size, mask) = (layout.size(), layout.align() - 1);

    match (&arena).allocate(layout) {
        Ok(block) => {
            let start = block.cast::<u8>().addr().get();
            assert!(block.len() == size && start & mask == 0);
            if size > 0 {
                assert!(start >= base + handed_out && start + size <= base + PAGE);
                assert!(arena.used() == start + size - base);
            } else {
                assert!(arena.used() == handed_out);
            }
        }
        Err(_) => {
            assert!(arena.used() == handed_out, "a refusal takes nothing");
            if layout.align() <= BASE_ALIGN && size <= PAGE {
                let start = ((base + handed_out + mask) & !mask) - base;
                assert!(start + size > PAGE, "it had room");
            }
        }
    }

    kani::cover!(arena.used() == PAGE && size > 0, "the last byte is given");
    kani::cover!(size > 0 && arena.used() > handed_out + size, "padded to its alignment");
    kani::cover!(size > PAGE && arena.used() == handed_out, "refused");
}

#[kani::proof]
#[kani::stub(stein_arena::page, small_page)]
#[kani::stub(stein_arena::map, heap_map)]
#[kani::stub(stein_arena::unmap, heap_unmap)]
fn a_freed_block_never_gives_away_bytes_of_a_live_one() {
    let arena = Arena::with_cap(PAGE);
    let (first, second) = (Block::any(&arena), Block::any(&arena));
    let full = arena.used();
    let (freed, live) = if kani::any() { (first, second) } else { (second, first) };
    // SAFETY: a block of this arena, not used again.
    unsafe { (&arena).deallocate(freed.ptr, freed.layout) };
    let rewound = arena.used() < full;
    let next = Block::any(&arena);

    assert!(next.apart_from(&live) && live.holds_its_byte());
    assert!(rewound == (freed.ptr == second.ptr), "the newest block alone goes back");

    kani::cover!(rewound && next.ptr == freed.ptr, "the bytes of the newest are used again");
    kani::cover!(!rewound, "an older block waits for the reset");
}

/// One of two live blocks resized. It keeps its bytes and stays off the other, and a refusal
/// leaves both as they were.
fn check_resize(grows: bool) -> (bool, bool, bool) {
    let arena = Arena::with_cap(PAGE);
    let (first, second) = (Block::any(&arena), Block::any(&arena));
    let newest: bool = kani::any();
    let (old, other) = if newest { (second, first) } else { (first, second) };
    let layout = any_layout();
    let (was, size) = (old.layout.size(), layout.size());
    kani::assume(if grows { size >= was } else { size <= was });
    // SAFETY: a live block of this arena at its layout, the new size on its side of the old one.
    let resized = unsafe {
        match grows {
            true => (&arena).grow(old.ptr, old.layout, layout),
            false => (&arena).shrink(old.ptr, old.layout, layout),
        }
    };
    assert!(other.holds_its_byte());
    let Ok(block) = resized else {
        assert!(old.holds_its_byte(), "a refusal lost the block");
        return (newest, false, false);
    };
    let new = Block { ptr: block.cast(), layout, ..old };
    assert!(block.len() == layout.size());
    assert!(new.ptr.addr().get() & (layout.align() - 1) == 0);
    if layout.size() > 0 {
        assert!(new.apart_from(&other));
        let base = base_of(&arena);
        let start = new.ptr.addr().get();
        assert!(start >= base && start + layout.size() <= base + PAGE);
        // Bytes past the cursor go to the next block, bytes before it are lost until the reset.
        let end = start + layout.size() - base;
        assert!(end <= arena.used() && (new.ptr != old.ptr || end == arena.used()));
    }
    if old.at < layout.size() {
        assert!(new.holds_its_byte());
    }
    (newest, true, new.ptr == old.ptr)
}

#[kani::proof]
#[kani::stub(stein_arena::page, small_page)]
#[kani::stub(stein_arena::map, heap_map)]
#[kani::stub(stein_arena::unmap, heap_unmap)]
fn a_grown_block_keeps_its_bytes_and_stays_off_the_other() {
    let (newest, grown, in_place) = check_resize(true);
    assert!(!in_place || newest);
    kani::cover!(in_place, "grown in place");
    kani::cover!(newest && grown && !in_place, "the newest moved for its alignment");
    kani::cover!(!newest && grown, "an older block moved");
    kani::cover!(!grown, "no room");
}

#[kani::proof]
#[kani::stub(stein_arena::page, small_page)]
#[kani::stub(stein_arena::map, heap_map)]
#[kani::stub(stein_arena::unmap, heap_unmap)]
fn a_shrunk_block_keeps_its_bytes_and_stays_off_the_other() {
    let (newest, shrunk, _) = check_resize(false);
    kani::cover!(newest && shrunk, "the newest shrunk");
    kani::cover!(!newest && shrunk, "an older block shrunk");
    kani::cover!(!shrunk, "no room for the copy");
}

#[kani::proof]
#[kani::stub(stein_arena::page, small_page)]
#[kani::stub(stein_arena::map, heap_map)]
#[kani::stub(stein_arena::unmap, heap_unmap)]
fn a_zeroed_block_holds_no_byte_of_the_call_before() {
    let mut arena = Arena::with_cap(PAGE);
    let written = Block::any(&arena);
    arena.reset();
    let (lead, size, align): (usize, usize, usize) = (kani::any(), kani::any(), kani::any());
    kani::assume(lead <= PAGE && align.is_power_of_two());
    arena.alloc_bytes(lead).unwrap();
    let Ok(block) = arena.alloc(size, align) else { return };
    let at: usize = kani::any();
    kani::assume(at < block.len());
    assert!(block.len() == size && block[at] == 0);
    let start = block.as_ptr().addr();
    assert!(start & (align - 1) == 0 && start >= base_of(&arena) + lead);
    kani::cover!(
        block.as_ptr().addr() + at == written.ptr.addr().get() + written.at && written.byte != 0,
        "over a byte written before the reset"
    );
}
