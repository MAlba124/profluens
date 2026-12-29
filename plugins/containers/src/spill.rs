//! Copies of what a muxer holds while a pad's head is still to come. Nothing goes out before the
//! header, and the upstream slots held for it may be what the late pad waits on.

use std::collections::VecDeque;

use profluens_core::ctx::Ctx;
use profluens_core::log;
use profluens_core::log::Level;
use profluens_core::memory::{Memory, Pool, SIZED_TOP};

/// Moves what `queue` holds from entry `spilled` on out of its upstream's pools into `pool`, made
/// on the first copy. Its classes serve every size below its slot. The caller bounds the bytes.
/// False where a copy was refused. That entry keeps its slot, the next call starts at it.
pub(crate) fn spill<Held>(
    ctx: &Ctx,
    pool: &mut Option<Pool>,
    queue: &mut VecDeque<Held>,
    spilled: &mut usize,
    memory_of: impl Fn(&mut Held) -> Option<&mut Memory>,
) -> bool {
    for held in queue.range_mut(*spilled..) {
        // An exact heap buffer keeps no slot.
        let Some(memory) = memory_of(held).filter(|memory| memory.pool_id().is_some()) else {
            *spilled += 1;
            continue;
        };
        let pool = pool.get_or_insert_with(|| Pool::new(SIZED_TOP << 1));
        match pool.acquire_exact(memory.len()) {
            Some(mut copy) => {
                copy.as_mut_full()[..memory.len()].copy_from_slice(memory.data());
                copy.set_len(memory.len());
                *memory = copy;
            }
            None => {
                log!(ctx, Level::Warn, "spill_refused", bytes = memory.len());
                return false;
            }
        }
        *spilled += 1;
    }
    true
}

#[cfg(test)]
// Test fixtures allocate freely.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use profluens_core::bus::Bus;
    use profluens_core::harness::bare_ctx;
    use profluens_core::memory::with_heap_refused;

    #[test]
    fn each_held_view_is_copied_once_and_gives_its_slot_back() {
        let (messages, _bus) = Bus::channel();
        let mut ctx = bare_ctx(Pool::new(4096), messages, 1, 2);
        let upstream = Pool::bounded(4096, 4);
        let filled = |byte: u8| {
            let mut memory = upstream.try_acquire().unwrap();
            memory.as_mut_full()[..100].fill(byte);
            memory.set_len(100);
            memory
        };
        let heap = ctx.alloc_exact(64 << 10).unwrap().memory;
        assert!(heap.pool_id().is_none());
        let at_heap = heap.data().as_ptr();
        let (mut pool, mut spilled) = (None, 0);
        let mut queue = VecDeque::from([filled(1), filled(2).slice(10, 20).unwrap(), heap]);
        assert_eq!(upstream.free_slots(), 2);
        spill(&ctx, &mut pool, &mut queue, &mut spilled, |memory| Some(memory));
        assert_eq!((upstream.free_slots(), spilled), (4, 3), "every slot back");
        assert_eq!((queue[0].data(), queue[1].data()), (&[1; 100][..], &[2; 20][..]));
        assert_eq!(queue[2].data().as_ptr(), at_heap, "a heap buffer holds no slot");

        let at_first = queue[0].data().as_ptr();
        queue.push_back(filled(3));
        spill(&ctx, &mut pool, &mut queue, &mut spilled, |memory| Some(memory));
        assert_eq!((upstream.free_slots(), spilled), (4, 4));
        assert_eq!(queue[0].data().as_ptr(), at_first, "copied once");
        assert_eq!(queue[3].data(), [3; 100]);
    }

    #[test]
    fn a_refused_copy_is_tried_again() {
        let (messages, _bus) = Bus::channel();
        let ctx = bare_ctx(Pool::new(4096), messages, 1, 2);
        let upstream = Pool::bounded(4096, 4);
        let filled = |byte: u8| {
            let mut memory = upstream.try_acquire().unwrap();
            memory.as_mut_full()[..100].fill(byte);
            memory.set_len(100);
            memory
        };
        let (mut pool, mut spilled) = (None, 0);
        let mut queue = VecDeque::from([filled(1), filled(2)]);
        let mut copy = |queue: &mut VecDeque<Memory>, spilled: &mut usize| {
            spill(&ctx, &mut pool, queue, spilled, |memory| Some(memory))
        };
        assert!(!with_heap_refused(|| copy(&mut queue, &mut spilled)));
        assert_eq!((upstream.free_slots(), spilled), (2, 0), "held as they came");
        assert!(copy(&mut queue, &mut spilled));
        assert_eq!((upstream.free_slots(), spilled), (4, 2));
        assert_eq!((queue[0].data(), queue[1].data()), (&[1; 100][..], &[2; 100][..]));
    }
}
