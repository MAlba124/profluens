//! The memory of a pool's class regions, one reservation they take chunks from and give back to,
//! so what one class stops using serves the next.
#![allow(unsafe_code)]

use std::ffi::CStr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use stein_arena::chunks::{Chunks, Run, discard_run};

use crate::memory::{Allocator, NAMER};

/// Under it a small region wastes less, over it a pool has fewer bits to walk.
const CHUNK: usize = 64 << 10;
/// Address space a pool reserves, twice its byte budget within these. A region past it is the
/// heap's.
const LEAST: u64 = 16 << 20;
const MOST: u64 = if cfg!(target_pointer_width = "64") { 1 << 30 } else { 64 << 20 };
/// Idle chunks past the recent peak left alone.
const SLACK: u32 = 16;
/// Regions mapped per window. The peak is that of this window and the last, so a seek that empties
/// every queue finds its memory again.
const WINDOW: u32 = 128;

struct Free {
    chunks: Chunks,
    /// Most chunks out in this window and in the one before.
    peaks: [u32; 2],
    maps: u32,
    /// Idle chunks taken out to be discarded, which no region holds.
    discarding: u32,
}

impl Free {
    fn held(&self) -> u32 {
        self.chunks.out() - self.discarding
    }
}

pub(crate) struct Home {
    free: Mutex<Free>,
    /// The reservation, `first` to `last` exclusive.
    first: usize,
    last: usize,
}

impl Home {
    // Once per pool, at its first class region.
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn reserve(budget: u64, name: &CStr) -> Option<Arc<Home>> {
        let bytes = budget.saturating_mul(2).clamp(LEAST, MOST) as usize;
        let chunks = Chunks::reserve(bytes, CHUNK).ok()?;
        let first = chunks.ptr(0) as usize;
        let last = first + chunks.total() as usize * chunks.chunk_size();
        if let Some(namer) = NAMER.get() {
            // SAFETY: the reservation, unmapped with its name when the home goes.
            unsafe { namer(chunks.ptr(0), last - first, Some(name)) };
        }
        Some(Arc::new(Home {
            free: Mutex::new(Free { chunks, peaks: [0; 2], maps: 0, discarding: 0 }),
            first,
            last,
        }))
    }

    /// Regions mapped from this keep it alive, so a view may outlive the pool.
    pub(crate) fn allocator(home: &Arc<Home>) -> Allocator {
        // SAFETY: `map` counts the home up for each region and `unmap` down again, so `ctx`
        // outlives them. A chunk belongs to one region until it is given back. Its bytes are
        // initialized, zero or what an earlier region of the pool left.
        unsafe { Allocator::new(Arc::as_ptr(home).cast_mut().cast(), map, unmap, None) }
    }

    fn lock(&self) -> MutexGuard<'_, Free> {
        self.free.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn give(&self, run: Run) {
        let mut free = self.lock();
        let given = free.chunks.give(run);
        debug_assert!(given.is_ok(), "{given:?}");
        let keep = free.peaks[0].max(free.peaks[1]) + SLACK - free.held();
        if free.chunks.idle() <= keep + keep / 4 {
            return;
        }
        let chunk = free.chunks.chunk_size();
        while let Some(run) = free.chunks.take_idle(keep) {
            let (start, count) = (free.chunks.ptr(run.at), run.count);
            free.discarding += count;
            drop(free);
            // SAFETY: the run was just taken, so it is this call's alone.
            unsafe { discard_run(start, chunk, count) };
            free = self.lock();
            free.chunks.give_discarded(run);
            free.discarding -= count;
        }
    }
}

unsafe fn map(ctx: *mut (), len: usize, align: usize, name: &CStr) -> *mut u8 {
    #[cfg(any(test, feature = "test-hooks"))]
    if crate::memory::REFUSE_HEAP.get() {
        return std::ptr::null_mut();
    }
    let ctx = ctx.cast::<Home>().cast_const();
    // SAFETY: the pool mapping the region holds the home.
    let home = unsafe { &*ctx };
    let mut free = home.lock();
    let count = u32::try_from(len.div_ceil(CHUNK)).unwrap_or(u32::MAX);
    let run = if align <= CHUNK { free.chunks.take(count) } else { None };
    free.maps += 1;
    if free.maps == WINDOW {
        free.maps = 0;
        free.peaks = [0, free.peaks[0]];
    }
    free.peaks[0] = free.peaks[0].max(free.held());
    let base = run.map(|run| free.chunks.ptr(run.at));
    drop(free);
    // SAFETY: as [`Allocator::HEAP`] maps.
    let base = base.unwrap_or_else(|| unsafe { Allocator::HEAP.map(len, align, name) });
    if !base.is_null() {
        // SAFETY: the home came from an `Arc`, alive as above.
        unsafe { Arc::increment_strong_count(ctx) };
    }
    base
}

unsafe fn unmap(ctx: *mut (), base: *mut u8, len: usize, align: usize, _: u64) {
    // SAFETY: the count `map` took for this region.
    let home = unsafe { Arc::from_raw(ctx.cast::<Home>().cast_const()) };
    let at = base as usize;
    if at < home.first || at >= home.last {
        // SAFETY: outside the reservation, so the heap mapped it with this layout.
        return unsafe { Allocator::HEAP.unmap(base, len, align) };
    }
    home.give(Run { at: ((at - home.first) / CHUNK) as u32, count: len.div_ceil(CHUNK) as u32 });
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use crate::memory::{Memory, Pool, PoolConfig};

    fn pool(budget: u64) -> Pool {
        Pool::with_config(PoolConfig { bytes: budget, ..PoolConfig::heap(64, 4096) })
    }

    fn filled(pool: &Pool, size: usize, value: u8) -> Memory {
        let mut memory = pool.try_acquire_sized(size).unwrap().expect("within the budget");
        memory.set_len(size);
        memory.as_mut_full().fill(value);
        memory
    }

    #[test]
    fn a_buffer_outlives_its_pool_and_the_reservation_goes_with_the_last() {
        let pool = pool(8 << 20);
        let (small, large) = (filled(&pool, 100, 3), filled(&pool, 1 << 20, 7));
        drop(pool);
        assert!(small.data().iter().all(|byte| *byte == 3));
        drop(small);
        assert!(large.data().iter().all(|byte| *byte == 7), "still mapped for the other");
    }

    #[test]
    fn regions_count_the_home_up_and_down() {
        let home = Home::reserve(8 << 20, c"").expect("a reservation");
        let allocator = Home::allocator(&home);
        // SAFETY: each is unmapped once with its layout.
        unsafe {
            let bases = [CHUNK, 3 * CHUNK + 1].map(|len| (allocator.map(len, 64, c""), len));
            assert_eq!((Arc::strong_count(&home), home.lock().chunks.out()), (3, 5));
            bases.iter().for_each(|(base, len)| allocator.unmap(*base, *len, 64));
        }
        assert_eq!((Arc::strong_count(&home), home.lock().chunks.out()), (1, 0));
    }

    #[test]
    fn past_the_reservation_a_region_is_the_heaps() {
        let home = Home::reserve(0, c"").expect("a reservation");
        let (allocator, whole) = (Home::allocator(&home), LEAST as usize);
        // SAFETY: each is unmapped once with its layout, and written only in between.
        unsafe {
            let inside = allocator.map(whole, 64, c"");
            let outside = allocator.map(CHUNK, 64, c"");
            assert_eq!(inside as usize, home.first);
            assert!(!(home.first..home.last).contains(&(outside as usize)));
            outside.write_bytes(9, CHUNK);
            allocator.unmap(outside, CHUNK, 64);
            allocator.unmap(inside, whole, 64);
        }
        assert_eq!((Arc::strong_count(&home), home.lock().chunks.out()), (1, 0));
    }

    #[test]
    fn a_wide_alignment_is_kept() {
        let home = Home::reserve(8 << 20, c"").expect("a reservation");
        let allocator = Home::allocator(&home);
        for align in [64, 4096, CHUNK, 2 * CHUNK] {
            // SAFETY: unmapped once with its layout.
            unsafe {
                let base = allocator.map(100, align, c"");
                assert!((base as usize).is_multiple_of(align), "{align}");
                allocator.unmap(base, 100, align);
            }
        }
    }

    #[test]
    fn chunks_go_to_the_kernel_once_the_peak_has_passed_and_not_before() {
        let home = Home::reserve(8 << 20, c"").expect("a reservation");
        let allocator = Home::allocator(&home);
        let idle = || home.lock().chunks.idle();
        // SAFETY: each is unmapped once with its layout.
        unsafe {
            let map = || allocator.map(CHUNK, 64, c"");
            let unmap = |base| allocator.unmap(base, CHUNK, 64);
            let wave: Vec<*mut u8> = (0..256).map(|_| map()).collect();
            let (kept, rest) = wave.split_at(232);
            rest.iter().for_each(|base| unmap(*base));
            assert_eq!(idle(), 24, "a dip keeps its memory");
            kept.iter().for_each(|base| unmap(*base));
            assert_eq!(idle(), 256, "and so does a seek that empties it all");
            for _ in 0..3 * WINDOW {
                unmap(map());
            }
            assert!(idle() <= SLACK + SLACK, "{} idle long behind the peak", idle());
        }
    }

    #[test]
    fn buffers_dropped_on_other_threads_after_the_pool_keep_their_bytes() {
        let rounds = if cfg!(miri) { 2 } else { 200 };
        for round in 0..rounds {
            let pool = pool(8 << 20);
            let (sender, receiver) = std::sync::mpsc::channel::<Memory>();
            let receiver = Mutex::new(receiver);
            std::thread::scope(|scope| {
                for _ in 0..3 {
                    scope.spawn(|| {
                        loop {
                            let next = receiver.lock().unwrap().recv();
                            let Ok(memory) = next else { break };
                            let first = memory.data()[0];
                            assert!(memory.data().iter().all(|byte| *byte == first));
                        }
                    });
                }
                for at in 0..24usize {
                    let size = 1 + (at * 7919 + round) % (if cfg!(miri) { 300 } else { 90_000 });
                    sender.send(filled(&pool, size, at as u8)).unwrap();
                }
                drop(pool);
                drop(sender);
            });
        }
    }

    #[test]
    fn what_one_class_let_go_of_serves_the_next() {
        let pool = pool(256 << 20);
        // One size after the other, 8 MiB out each.
        for size in [40, 60, 90, 120, 180, 250, 350].map(|kib| kib << 10) {
            let live: Vec<Memory> = (0..(8 << 20) / size).map(|_| filled(&pool, size, 1)).collect();
            assert!(live.iter().all(|memory| memory.data().iter().all(|byte| *byte == 1)));
        }
        let stats = pool.stats();
        assert!(stats.bytes_mapped < stats.bytes_high * 2, "{stats:?}");
    }
}
