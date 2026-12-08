//! Lock-free single-producer single-consumer f32 sample ring buffer.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

const FRAME_SAMPLES: usize = 2;
const POS_BITS: u32 = 47;
const EPOCH_SHIFT: u32 = POS_BITS;
const SIGN_SHIFT: u32 = 64 - POS_BITS;
const DECLICK_BIT: u64 = 1u64 << 63;
const POS_MASK: u64 = (1u64 << POS_BITS) - 1;
const EPOCH_MASK: u64 = 0xFFFFu64 << EPOCH_SHIFT;
const CLEAR_DECLICK_MASK: u64 = !DECLICK_BIT;

#[inline]
fn pack_flush_word(pos: u64, epoch: u16, declick: bool) -> u64 {
    (pos & POS_MASK) | (u64::from(epoch) << EPOCH_SHIFT) | if declick { DECLICK_BIT } else { 0 }
}

#[inline]
fn unpack_flush_pos(packed: u64) -> u64 {
    packed & POS_MASK
}

#[inline]
fn unpack_flush_epoch(packed: u64) -> u16 {
    ((packed & EPOCH_MASK) >> EPOCH_SHIFT) as u16
}

#[cfg(test)]
type FlushHook = Box<dyn FnOnce()>;

#[cfg(test)]
static ACTIVE_FLUSH_TO_HOOKS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
std::thread_local! {
    static BEFORE_FLUSH_TO_LOAD_HOOK: std::cell::RefCell<Option<FlushHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_before_flush_to_load_hook(hook: FlushHook) {
    let had_prev = BEFORE_FLUSH_TO_LOAD_HOOK.with(|slot| slot.borrow_mut().replace(hook).is_some());
    if !had_prev {
        ACTIVE_FLUSH_TO_HOOKS.fetch_add(1, Ordering::Release);
    }
}

#[cfg(test)]
fn run_before_flush_to_load_hook() {
    if ACTIVE_FLUSH_TO_HOOKS.load(Ordering::Acquire) == 0 {
        return;
    }
    let maybe_hook = BEFORE_FLUSH_TO_LOAD_HOOK.with(|slot| slot.borrow_mut().take());
    if let Some(hook) = maybe_hook {
        ACTIVE_FLUSH_TO_HOOKS.fetch_sub(1, Ordering::Release);
        hook();
    }
}

#[repr(align(64))]
struct CacheAligned<T>(T);

pub struct Ring {
    cells: Box<[AtomicU32]>,
    mask: u64,
    head: CacheAligned<AtomicU64>,
    tail: CacheAligned<AtomicU64>,
    // Packed word [bit 63 declick | bits 47..62 u16 epoch | bits 0..46 target position].
    flush_to: AtomicU64,
    flush_gen: AtomicU64,
    seen_flush: CacheAligned<AtomicU64>,
    closed: AtomicBool,
}

impl Ring {
    pub fn new(samples: usize) -> Arc<Ring> {
        Ring::starting_at(samples, 0)
    }

    pub fn starting_at(samples: usize, start: u64) -> Arc<Ring> {
        Ring::starting_at_gen(samples, start, 0)
    }

    #[allow(clippy::disallowed_methods)]
    pub(crate) fn starting_at_gen(samples: usize, start: u64, flush_gen: u64) -> Arc<Ring> {
        let cap = Ring::capacity_for(samples);
        let masked_start = start & POS_MASK;
        Arc::new(Ring {
            cells: (0..cap).map(|_| AtomicU32::new(0)).collect(),
            mask: cap as u64 - 1,
            head: CacheAligned(AtomicU64::new(masked_start)),
            tail: CacheAligned(AtomicU64::new(masked_start)),
            flush_to: AtomicU64::new(pack_flush_word(masked_start, flush_gen as u16, false)),
            flush_gen: AtomicU64::new(flush_gen),
            seen_flush: CacheAligned(AtomicU64::new(flush_gen)),
            closed: AtomicBool::new(false),
        })
    }

    pub(crate) fn flush_gen(&self) -> u64 {
        self.flush_gen.load(Ordering::Acquire)
    }

    pub fn capacity(&self) -> usize {
        self.cells.len()
    }

    pub fn capacity_for(samples: usize) -> usize {
        samples.max(FRAME_SAMPLES).next_power_of_two()
    }

    pub fn tail(&self) -> u64 {
        self.tail.0.load(Ordering::Acquire)
    }

    pub fn head(&self) -> u64 {
        self.head.0.load(Ordering::Acquire)
    }

    pub fn len(&self) -> usize {
        let head = self.head();
        let flush_to = self.flush_to.load(Ordering::Acquire) & POS_MASK;
        let effective_head = wrap_max(head, flush_to);
        let tail = self.tail();
        wrap_sub(tail, effective_head).min(self.capacity() as u64) as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
}

pub struct Producer {
    ring: Arc<Ring>,
}

pub struct Consumer {
    ring: Arc<Ring>,
}

pub fn spsc(samples: usize) -> (Producer, Consumer, Arc<Ring>) {
    spsc_at(samples, 0)
}

pub fn spsc_at(samples: usize, start: u64) -> (Producer, Consumer, Arc<Ring>) {
    spsc_at_gen(samples, start, 0)
}

pub(crate) fn spsc_at_gen(
    samples: usize,
    start: u64,
    flush_gen: u64,
) -> (Producer, Consumer, Arc<Ring>) {
    let ring = Ring::starting_at_gen(samples, start, flush_gen);
    (Producer { ring: Arc::clone(&ring) }, Consumer { ring: Arc::clone(&ring) }, ring)
}

fn align_frames(samples: usize) -> usize {
    samples - (samples % FRAME_SAMPLES)
}

fn wrap_add(pos: u64, delta: u64) -> u64 {
    pos.wrapping_add(delta) & POS_MASK
}

fn wrap_sub(lhs: u64, rhs: u64) -> u64 {
    lhs.wrapping_sub(rhs) & POS_MASK
}

fn wrap_max(lhs: u64, rhs: u64) -> u64 {
    if ((lhs.wrapping_sub(rhs) << SIGN_SHIFT) as i64) >= 0 { lhs } else { rhs }
}

impl Producer {
    pub fn ring(&self) -> &Arc<Ring> {
        &self.ring
    }

    pub fn free(&self) -> usize {
        let ring = &self.ring;
        let head = ring.head.0.load(Ordering::Acquire);
        let tail = ring.tail.0.load(Ordering::Relaxed);
        let used = wrap_sub(tail, head).min(ring.capacity() as u64) as usize;
        ring.capacity().saturating_sub(used)
    }

    pub fn push(&self, src: &[f32]) -> usize {
        let ring = &self.ring;
        let tail = ring.tail.0.load(Ordering::Relaxed);
        let count = align_frames(self.free().min(src.len()));
        for (offset, sample) in src[..count].iter().enumerate() {
            let slot = (tail.wrapping_add(offset as u64) & ring.mask) as usize;
            ring.cells[slot].store(sample.to_bits(), Ordering::Relaxed);
        }
        ring.tail.0.store(wrap_add(tail, count as u64), Ordering::Release);
        count
    }

    pub fn push_bytes(&self, src: &[u8]) -> usize {
        let ring = &self.ring;
        let tail = ring.tail.0.load(Ordering::Relaxed);
        let samples = src.as_chunks::<4>().0;
        let count = align_frames(self.free().min(samples.len()));
        for (offset, bytes) in samples[..count].iter().enumerate() {
            let slot = (tail.wrapping_add(offset as u64) & ring.mask) as usize;
            ring.cells[slot].store(u32::from_ne_bytes(*bytes), Ordering::Relaxed);
        }
        ring.tail.0.store(wrap_add(tail, count as u64), Ordering::Release);
        count
    }

    pub fn push_silence(&self, samples: usize) -> usize {
        let ring = &self.ring;
        let tail = ring.tail.0.load(Ordering::Relaxed);
        let count = align_frames(self.free().min(samples));
        let zero_bits = 0.0f32.to_bits();
        for offset in 0..count {
            let slot = (tail.wrapping_add(offset as u64) & ring.mask) as usize;
            ring.cells[slot].store(zero_bits, Ordering::Relaxed);
        }
        ring.tail.0.store(wrap_add(tail, count as u64), Ordering::Release);
        count
    }

    pub(crate) fn next_flush_gen(&self) -> u64 {
        self.ring.flush_gen.load(Ordering::Relaxed).wrapping_add(1)
    }

    fn publish_zero_drop_epoch(&self, next_gen: u64) {
        // Advance packed epoch while preserving target position and any pending DECLICK_BIT.
        let epoch_bits = u64::from(next_gen as u16) << EPOCH_SHIFT;
        let mut current = self.ring.flush_to.load(Ordering::Acquire);
        loop {
            let updated = (current & (DECLICK_BIT | POS_MASK)) | epoch_bits;
            match self.ring.flush_to.compare_exchange_weak(
                current,
                updated,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(observed) => current = observed,
            }
        }
        self.ring.flush_gen.store(next_gen, Ordering::Release);
    }

    pub(crate) fn flush_to_gen(&self, next_gen: u64) -> u64 {
        let tail = self.ring.tail.0.load(Ordering::Relaxed);
        self.ring.flush_to.store(pack_flush_word(tail, next_gen as u16, true), Ordering::Release);
        self.ring.flush_gen.store(next_gen, Ordering::Release);
        tail
    }

    #[cfg(test)]
    pub(crate) fn flush(&self) -> u64 {
        self.flush_to_gen(self.next_flush_gen())
    }

    /// Drops `drop_samples` (rounded down to whole frames) from the front of the ring.
    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn skip_front(&self, drop_samples: usize) -> usize {
        self.skip_front_to_gen(drop_samples, self.next_flush_gen(), false)
    }

    #[cfg(test)]
    pub(crate) fn skip_front_to_gen(
        &self,
        drop_samples: usize,
        next_gen: u64,
        force_gen: bool,
    ) -> usize {
        let count = align_frames(drop_samples);
        let head = self.ring.head.0.load(Ordering::Acquire);
        let prev_flush = unpack_flush_pos(self.ring.flush_to.load(Ordering::Relaxed));
        let effective_head = wrap_max(head, prev_flush);
        let tail = self.ring.tail.0.load(Ordering::Relaxed);
        let available = wrap_sub(tail, effective_head).min(self.ring.capacity() as u64) as usize;
        let actual = align_frames(count.min(available));
        if actual == 0 {
            if force_gen {
                self.publish_zero_drop_epoch(next_gen);
            }
            return 0;
        }
        let target = wrap_add(effective_head, actual as u64);
        self.ring.flush_to.store(pack_flush_word(target, next_gen as u16, true), Ordering::Release);
        self.ring.flush_gen.store(next_gen, Ordering::Release);
        actual
    }

    /// Advances `flush_to` so at most `keep_samples` remain before the producer-owned `tail`
    /// (B4-N4). Computing the target from `tail` prevents an RT consumer advancing `head` from
    /// causing an over-drop.
    #[cfg(test)]
    pub(crate) fn skip_to_keep(&self, keep_samples: usize) -> usize {
        self.skip_to_keep_to_gen(keep_samples, self.next_flush_gen(), false)
    }

    pub(crate) fn skip_to_keep_to_gen(
        &self,
        keep_samples: usize,
        next_gen: u64,
        force_gen: bool,
    ) -> usize {
        let keep = align_frames(keep_samples);
        let tail = self.ring.tail.0.load(Ordering::Relaxed);
        let head = self.ring.head.0.load(Ordering::Acquire);
        let prev_flush = unpack_flush_pos(self.ring.flush_to.load(Ordering::Relaxed));
        let effective_head = wrap_max(head, prev_flush);
        let available = wrap_sub(tail, effective_head).min(self.ring.capacity() as u64) as usize;
        if keep >= available {
            if force_gen {
                self.publish_zero_drop_epoch(next_gen);
            }
            return 0;
        }
        let target = wrap_sub(tail, keep as u64);
        let dropped = wrap_sub(target, effective_head) as usize;
        self.ring.flush_to.store(pack_flush_word(target, next_gen as u16, true), Ordering::Release);
        self.ring.flush_gen.store(next_gen, Ordering::Release);
        dropped
    }
}

impl Drop for Producer {
    fn drop(&mut self) {
        self.ring.close();
    }
}

impl Consumer {
    #[allow(dead_code)]
    pub(crate) fn attach(ring: &Arc<Ring>) -> Consumer {
        Consumer { ring: Arc::clone(ring) }
    }

    pub fn ring(&self) -> &Arc<Ring> {
        &self.ring
    }

    pub fn pull(&self, out: &mut [f32]) -> usize {
        self.pull_with_gen(out).0
    }

    pub(crate) fn pull_with_gen(&self, out: &mut [f32]) -> (usize, bool, u64) {
        let ring = &self.ring;
        let (head, flushed, applied_gen) = self.take_flush_with_gen();
        let tail = ring.tail.0.load(Ordering::Acquire);
        let available = wrap_sub(tail, head).min(ring.capacity() as u64) as usize;
        let count = align_frames(available.min(out.len()));
        for (offset, slot) in out[..count].iter_mut().enumerate() {
            let index = (head.wrapping_add(offset as u64) & ring.mask) as usize;
            *slot = f32::from_bits(ring.cells[index].load(Ordering::Relaxed));
        }
        ring.head.0.store(wrap_add(head, count as u64), Ordering::Release);
        (count, flushed, applied_gen)
    }

    pub fn take_flush(&self) -> (u64, bool) {
        let (head, flushed, _) = self.take_flush_with_gen();
        (head, flushed)
    }

    pub(crate) fn take_flush_with_gen(&self) -> (u64, bool, u64) {
        let ring = &self.ring;
        let generation = ring.flush_gen.load(Ordering::Acquire);
        let head = ring.head.0.load(Ordering::Relaxed);
        let seen = ring.seen_flush.0.load(Ordering::Relaxed);
        if (generation.wrapping_sub(seen) as i64) <= 0 {
            return (head, false, seen);
        }
        #[cfg(test)]
        run_before_flush_to_load_hook();
        // Read target, epoch, and declick atomically and clear only DECLICK_BIT (R7-2, R8-4).
        let packed = ring.flush_to.fetch_and(CLEAR_DECLICK_MASK, Ordering::AcqRel);
        let declick = (packed & DECLICK_BIT) != 0;
        let flush_to = unpack_flush_pos(packed);
        let packed_epoch = unpack_flush_epoch(packed);
        let advance = u64::from(packed_epoch.wrapping_sub(generation as u16));
        let applied_gen = generation.wrapping_add(advance);
        let target = wrap_max(flush_to, head);
        ring.head.0.store(target, Ordering::Release);
        ring.seen_flush.0.store(applied_gen, Ordering::Relaxed);
        (target, declick, applied_gen)
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn wrap_and_flush_preserve_order() {
        let (producer, consumer, ring) = spsc(8);
        assert_eq!(producer.push(&[1.0, 2.0, 3.0, 4.0]), 4);
        let mut out = [0.0f32; 2];
        assert_eq!(consumer.pull(&mut out), 2);
        assert_eq!(out, [1.0, 2.0]);
        assert_eq!(producer.flush(), 4);
        assert_eq!(producer.push(&[9.0, 10.0, 11.0, 12.0]), 4);
        let mut rest = [0.0f32; 4];
        assert_eq!(consumer.pull(&mut rest), 4);
        assert_eq!(rest, [9.0, 10.0, 11.0, 12.0]);
        assert_eq!(ring.head(), 8);
    }

    #[test]
    fn skip_to_keep_computes_target_from_tail_without_overdropping_after_pull() {
        let (producer, consumer, _ring) = spsc(32);
        // Push 8 stereo frames (16 samples) tagged 1.0..8.0.
        let samples: Vec<f32> = (1..=8).flat_map(|idx| [idx as f32, idx as f32]).collect();
        assert_eq!(producer.push(&samples), 16);

        // Consumer pulls 2 frames (4 samples) concurrently before producer skips to keep last 4
        // frames.
        let mut pulled = [0.0f32; 4];
        assert_eq!(consumer.pull(&mut pulled), 4);
        assert_eq!(pulled, [1.0, 1.0, 2.0, 2.0]);

        // Keeping 4 frames (8 samples) from producer tail must leave frames 5..8 intact (B4-N4).
        let dropped = producer.skip_to_keep(8);
        assert_eq!(dropped, 4);
        let mut remaining = [0.0f32; 8];
        assert_eq!(consumer.pull(&mut remaining), 8);
        assert_eq!(remaining, [5.0, 5.0, 6.0, 6.0, 7.0, 7.0, 8.0, 8.0]);
    }

    #[test]
    fn odd_length_push_rounds_down_to_whole_frames() {
        let (producer, consumer, _ring) = spsc(8);
        assert_eq!(producer.push(&[1.0, 2.0, 3.0]), 2);
        let mut out = [0.0f32; 4];
        assert_eq!(consumer.pull(&mut out), 2);
        assert_eq!(&out[..2], &[1.0, 2.0]);
    }

    #[test]
    fn push_into_full_ring_returns_partial_even_count() {
        let (producer, consumer, ring) = spsc(8);
        assert_eq!(ring.capacity(), 8);
        assert_eq!(producer.push(&[1.0; 6]), 6);
        assert_eq!(producer.push(&[2.0; 6]), 2);
        assert_eq!(producer.push(&[3.0; 4]), 0);
        let mut out = [0.0f32; 8];
        assert_eq!(consumer.pull(&mut out), 8);
        assert_eq!(&out[..6], &[1.0; 6]);
        assert_eq!(&out[6..], &[2.0; 2]);
    }

    #[test]
    fn double_flush_before_consumer_advances_to_latest() {
        let (producer, consumer, ring) = spsc(16);
        assert_eq!(producer.push(&[1.0, 2.0, 3.0, 4.0]), 4);
        assert_eq!(producer.flush(), 4);
        assert_eq!(producer.push(&[5.0, 6.0, 7.0, 8.0]), 4);
        assert_eq!(producer.flush(), 8);
        assert_eq!(producer.push(&[9.0, 10.0]), 2);
        let mut out = [0.0f32; 4];
        assert_eq!(consumer.pull(&mut out), 2);
        assert_eq!(&out[..2], &[9.0, 10.0]);
        assert_eq!(ring.head(), 10);
    }

    #[test]
    fn spsc_at_near_u64_max_wraps_cleanly() {
        let start = u64::MAX - 3;
        let (producer, consumer, ring) = spsc_at(8, start);
        assert_eq!(producer.push(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0]), 6);
        assert_eq!(ring.len(), 6);
        let mut out = [0.0f32; 6];
        assert_eq!(consumer.pull(&mut out), 6);
        assert_eq!(out, [1.0, 2.0, 3.0, 4.0, 5.0, 6.0]);
        assert_eq!(ring.len(), 0);
        assert_eq!(producer.push(&[7.0, 8.0]), 2);
        let flushed = producer.flush();
        assert_eq!(flushed, start.wrapping_add(8));
        assert_eq!(producer.push(&[9.0, 10.0]), 2);
        let mut tail_out = [0.0f32; 2];
        assert_eq!(consumer.pull(&mut tail_out), 2);
        assert_eq!(tail_out, [9.0, 10.0]);
    }

    #[test]
    fn threaded_spsc_wraparound_and_len_concurrency() {
        let (producer, consumer, ring) = spsc(256);
        let total_samples = 40_000usize;
        let observer_ring = Arc::clone(&ring);
        let done = Arc::new(AtomicBool::new(false));
        let observer_done = Arc::clone(&done);

        let observer = thread::spawn(move || {
            let cap = observer_ring.capacity();
            while !observer_done.load(Ordering::Relaxed) {
                let filled = observer_ring.len();
                assert!(filled <= cap, "ring len {filled} exceeded capacity {cap}");
                thread::yield_now();
            }
        });

        let writer = thread::spawn(move || {
            let mut next_val = 0usize;
            let mut chunk = Vec::with_capacity(64);
            let mut seed = 0x1234_5678u32;
            while next_val < total_samples {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let want = ((((seed >> 16) as usize) % 30) + 1) * 2;
                let count = want.min(total_samples - next_val);
                chunk.clear();
                for offset in 0..count {
                    chunk.push((next_val + offset) as f32);
                }
                let mut sent = 0usize;
                while sent < count {
                    let pushed = producer.push(&chunk[sent..]);
                    sent += pushed;
                    if pushed == 0 {
                        thread::yield_now();
                    }
                }
                next_val += count;
            }
        });

        let mut received = 0usize;
        let mut buf = [0.0f32; 64];
        let mut seed = 0x9abc_def0u32;
        while received < total_samples {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let want = ((((seed >> 16) as usize) % 30) + 1) * 2;
            let got = consumer.pull(&mut buf[..want]);
            for (offset, sample) in buf[..got].iter().enumerate() {
                assert_eq!(*sample, (received + offset) as f32);
            }
            received += got;
            if got == 0 {
                thread::yield_now();
            }
        }

        writer.join().unwrap();
        done.store(true, Ordering::Relaxed);
        observer.join().unwrap();
        assert_eq!(ring.len(), 0);
    }

    #[test]
    fn concurrent_flush_mid_pull_stays_consistent() {
        let (producer, consumer, ring) = spsc(128);
        let writer = thread::spawn(move || {
            for round in 0..200u32 {
                let sample = round as f32;
                let payload = [sample; 16];
                let _ = producer.push(&payload);
                if round % 7 == 0 {
                    let _ = producer.flush();
                }
                thread::yield_now();
            }
            producer.push(&[999.0, 999.0])
        });

        let mut scratch = [0.0f32; 32];
        while !ring.is_closed() || !ring.is_empty() {
            let got = consumer.pull(&mut scratch);
            assert_eq!(got % 2, 0);
            if got == 0 {
                thread::yield_now();
            }
        }
        writer.join().unwrap();
        assert!(ring.len() <= ring.capacity());
    }

    #[test]
    fn r7_2_fuzz_no_jump_without_declick() {
        let iters = 2_000_000usize;
        let (producer, consumer, ring) = spsc(1 << 16);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_writer = Arc::clone(&stop);
        let writer = thread::spawn(move || {
            let payload = [0.5f32; 64];
            let mut seed = 0x1234_5678u64;
            while !stop_writer.load(Ordering::Relaxed) {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let _ = producer.push(&payload);
                let next_gen = producer.next_flush_gen();
                match seed % 4 {
                    0 => {
                        let _ = producer.skip_to_keep_to_gen(1 << 20, next_gen, true);
                    }
                    1 => {
                        let _ = producer.skip_to_keep_to_gen(32, next_gen, true);
                    }
                    2 => {
                        let _ = producer.skip_to_keep_to_gen(1 << 20, next_gen, true);
                        let second_gen = producer.next_flush_gen();
                        let _ = producer.skip_to_keep_to_gen(16, second_gen, true);
                    }
                    _ => {}
                }
            }
            drop(producer);
        });
        let mut bad_jumps = 0usize;
        let mut scratch = [0.0f32; 8];
        for _ in 0..iters {
            let head_before = ring.head();
            let (target, declick) = consumer.take_flush();
            if target != head_before && !declick {
                bad_jumps += 1;
            }
            let _ = consumer.pull(&mut scratch);
        }
        stop.store(true, Ordering::Release);
        writer.join().unwrap();
        assert_eq!(bad_jumps, 0, "head jumped without reporting declick {bad_jumps} times");
    }

    #[test]
    fn r8_4_fuzz_target_matches_applied_epoch() {
        use std::sync::atomic::AtomicUsize;

        let iters: usize = std::env::var("PF_R8_4_FUZZ_ITERS")
            .ok()
            .and_then(|val| val.parse().ok())
            .unwrap_or(5_000_000);
        let (producer, consumer, ring) = spsc(1 << 16);
        let stop = Arc::new(AtomicBool::new(false));
        let ops = Arc::new(AtomicUsize::new(0));
        let stop_writer = Arc::clone(&stop);
        let ops_writer = Arc::clone(&ops);
        let writer = thread::spawn(move || {
            let payload = [0.5f32; 64];
            let mut seed = 0x9876_5432u64;
            let mut truth: Vec<u64> = vec![0];
            let publish = |keep: usize, truth_table: &mut Vec<u64>| {
                let next_gen = producer.next_flush_gen();
                assert_eq!(next_gen as usize, truth_table.len());
                let tail = producer.ring().tail();
                let prev_target = *truth_table.last().unwrap();
                let dropped = producer.skip_to_keep_to_gen(keep, next_gen, true);
                truth_table.push(if dropped == 0 {
                    prev_target
                } else {
                    wrap_sub(tail, (keep - keep % 2) as u64)
                });
            };
            while !stop_writer.load(Ordering::Relaxed) {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let _ = producer.push(&payload);
                match seed % 5 {
                    0 => publish(1 << 20, &mut truth),
                    1 => publish(32, &mut truth),
                    2 => {
                        publish(1 << 20, &mut truth);
                        publish(16, &mut truth);
                    }
                    3 => {
                        publish(16, &mut truth);
                        publish(1 << 20, &mut truth);
                    }
                    _ => {}
                }
                ops_writer.fetch_add(1, Ordering::Relaxed);
            }
            drop(producer);
            truth
        });

        let mut observed: Vec<(u64, u64, u64)> = Vec::with_capacity(iters / 2);
        let mut last_applied = 0u64;
        let mut scratch = [0.0f32; 8];
        for _ in 0..iters {
            let head_before = ring.head();
            let (target, _declick, applied) = consumer.take_flush_with_gen();
            if applied != last_applied {
                observed.push((applied, target, head_before));
                last_applied = applied;
            }
            let _ = consumer.pull(&mut scratch);
        }
        stop.store(true, Ordering::Release);
        let truth = writer.join().unwrap();

        let mut mismatches = 0usize;
        let mut backwards = 0usize;
        let mut out_of_range = 0usize;
        let mut first_bad_gen: Option<u64> = None;
        let mut prev_applied = 0u64;
        for &(applied, target, head_before) in &observed {
            backwards += usize::from(applied < prev_applied);
            prev_applied = applied;
            match truth.get(applied as usize) {
                Some(&expected_target) => {
                    mismatches += usize::from(target != wrap_max(expected_target, head_before));
                }
                None => {
                    out_of_range += 1;
                    first_bad_gen.get_or_insert(applied);
                }
            }
        }
        assert_eq!(backwards, 0, "applied flush generation went backwards {backwards} times");
        assert_eq!(
            out_of_range,
            0,
            "applied flush generation out of range {out_of_range} times (first applied={first_bad_gen:?}, truth.len()={})",
            truth.len()
        );
        assert_eq!(
            mismatches,
            0,
            "target mismatched applied epoch {mismatches} times across {} gen changes ({} producer ops)",
            observed.len(),
            ops.load(Ordering::Relaxed)
        );
    }
}
