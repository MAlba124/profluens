use super::*;
use std::sync::atomic::AtomicU8;

/// The values a ring holds, oldest first, what its slots must read as.
struct Model<const CAP: usize> {
    held: [u8; CAP],
    len: usize,
}

/// A ring in any state its two ends can leave behind: the head at any index, so both counters
/// also wrap, any fill, and each cached index as stale as its owner may hold it.
///
/// `make` turns a value into what the ring carries.
fn any_ring<T, const CAP: usize>(
    leaky: Leaky,
    make: impl Fn(u8) -> T,
) -> (Producer<T>, Consumer<T>, Model<CAP>) {
    // Asked for 3 slots a ring of 4 has to round up, or two indexes share a slot.
    let (producer, consumer) = spsc_leaky::<T>(CAP - CAP / 4, leaky);
    assert!(producer.capacity() == CAP && producer.inner.mask == CAP - 1);
    let head: usize = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= CAP);
    let tail = head.wrapping_add(len);
    // The producer last saw a head at most its room behind, the consumer a tail still ahead.
    let (head_lag, seen): (usize, usize) = (kani::any(), kani::any());
    kani::assume(head_lag <= CAP - len && seen <= len);

    producer.inner.head.0.store(head, Ordering::Relaxed);
    producer.inner.tail.0.store(tail, Ordering::Relaxed);
    producer.cached_head.set(head.wrapping_sub(head_lag));
    consumer.cached_tail.set(head.wrapping_add(seen));

    let held: [u8; CAP] = kani::any();
    for (at, value) in held.iter().enumerate() {
        if at < len {
            let slot = &producer.inner.buf[head.wrapping_add(at) & (CAP - 1)];
            // SAFETY: a fresh ring no other thread knows, each slot written once.
            unsafe { slot_write(slot, make(*value)) };
        }
    }
    (producer, consumer, Model { held, len })
}

/// What `any_ring` starts from holds again, so the step proven once holds for every sequence.
fn assert_ring_state<T, const CAP: usize>(producer: &Producer<T>, consumer: &Consumer<T>) {
    let head = producer.inner.head.0.load(Ordering::Relaxed);
    let tail = producer.inner.tail.0.load(Ordering::Relaxed);
    let len = tail.wrapping_sub(head);
    assert!(len <= CAP);
    assert!(head.wrapping_sub(producer.cached_head.get()) <= CAP - len);
    assert!(consumer.cached_tail.get().wrapping_sub(head) <= len);
}

fn one_step_matches_a_queue<const CAP: usize>() {
    let (producer, consumer, before) = any_ring::<u8, CAP>(Leaky::Block, |value| value);
    let head = producer.inner.head.0.load(Ordering::Relaxed);
    assert!(producer.len() == before.len && consumer.len() == before.len);
    assert!(producer.inner.is_full() == (before.len == CAP));
    assert!(producer.inner.is_empty() == (before.len == 0));

    let pushes: bool = kani::any();
    let value: u8 = kani::any();
    let (mut first, mut last, mut left) = (0, None, before.len);
    if pushes {
        let pushed = producer.try_push(value);
        if before.len == CAP {
            assert!(pushed == Err(value));
        } else {
            assert!(pushed == Ok(()));
            last = Some(value);
            left += 1;
        }
    } else {
        let popped = consumer.try_pop();
        if before.len == 0 {
            assert!(popped.is_none());
        } else {
            assert!(popped == Some(before.held[0]));
            first = 1;
            left -= 1;
        }
    }
    assert_ring_state::<u8, CAP>(&producer, &consumer);
    assert!(producer.len() == left && consumer.len() == left);

    // Drained, it reads the model's values in order and no more.
    for at in first..before.len {
        assert!(consumer.try_pop() == Some(before.held[at]));
    }
    if last.is_some() {
        assert!(consumer.try_pop() == last);
    }
    assert!(consumer.try_pop().is_none());

    kani::cover!(pushes && before.len == CAP, "push refused on a full ring");
    kani::cover!(pushes && last.is_some() && head == usize::MAX, "push onto a wrapping index");
    kani::cover!(!pushes && before.len == 0, "pop of an empty ring");
    kani::cover!(!pushes && first == 1 && head == usize::MAX, "pop off a wrapping index");
    kani::cover!(before.len == CAP && head > usize::MAX - CAP, "full across the wrap");
}

#[kani::proof]
#[kani::unwind(6)]
fn ring_step_matches_a_queue_at_any_index() {
    one_step_matches_a_queue::<4>();
}

#[kani::proof]
#[kani::unwind(3)]
fn one_slot_ring_step_matches_a_queue_at_any_index() {
    one_step_matches_a_queue::<1>();
}

#[kani::proof]
#[kani::unwind(6)]
fn ring_push_on_a_full_or_closed_ring_loses_nothing_uncounted() {
    const CAP: usize = 2;
    let leaky = if kani::any() { Leaky::Block } else { Leaky::DropNewest };
    let (producer, consumer, before) = any_ring::<u8, CAP>(leaky, |value| value);
    let closed: bool = kani::any();
    let already: usize = kani::any();
    let value: u8 = kani::any();
    let full = before.len == CAP;
    // A blocking push on a full open ring parks, and only another thread ends that.
    kani::assume(!(full && !closed && leaky == Leaky::Block));
    producer.inner.closed.store(closed, Ordering::Relaxed);
    producer.inner.dropped.store(already, Ordering::Relaxed);

    let pushed = producer.push(value);

    let leaked = full && !closed;
    assert!(pushed == if full && closed { Err(value) } else { Ok(()) });
    assert!(producer.dropped() == already.wrapping_add(usize::from(leaked)));
    assert_ring_state::<u8, CAP>(&producer, &consumer);
    // The oldest stay, in order, and the new one is behind them only where there was room.
    for at in 0..before.len {
        assert!(consumer.try_pop() == Some(before.held[at]));
    }
    assert!(consumer.try_pop() == if full { None } else { Some(value) });

    kani::cover!(leaked, "a leaky ring drops the newest and counts it");
    kani::cover!(full && closed && leaky == Leaky::DropNewest, "closed beats leaky");
    kani::cover!(full && closed && leaky == Leaky::Block, "a closed ring hands the value back");
    kani::cover!(!full && leaky == Leaky::Block, "room takes the value");
}

#[kani::proof]
#[kani::unwind(3)]
fn ring_pop_of_a_ring_its_producer_left_drains_it_and_never_parks() {
    const CAP: usize = 2;
    let (producer, consumer, before) = any_ring::<u8, CAP>(Leaky::Block, |value| value);
    drop(producer);
    assert!(consumer.is_closed());

    // A park would reach a futex call, which fails the proof.
    let popped = consumer.pop();
    assert!(popped == if before.len == 0 { None } else { Some(before.held[0]) });
    assert!(consumer.len() == before.len - usize::from(popped.is_some()));
    if before.len == CAP {
        assert!(consumer.try_pop() == Some(before.held[1]));
    }

    kani::cover!(before.len == 0, "closed while empty");
    kani::cover!(before.len == CAP, "closed while full");
}

static DROPS: [AtomicU8; 4] = [const { AtomicU8::new(0) }; 4];

/// A value that counts its own drop.
struct Counted(u8);

impl Drop for Counted {
    fn drop(&mut self) {
        DROPS[usize::from(self.0)].fetch_add(1, Ordering::Relaxed);
    }
}

fn drops(at: usize) -> u8 {
    DROPS[at].load(Ordering::Relaxed)
}

#[kani::proof]
#[kani::unwind(6)]
fn ring_drops_every_value_exactly_once_at_any_index() {
    const CAP: usize = 2;
    const NEW: u8 = 3;
    let (producer, consumer) = spsc_leaky::<Counted>(CAP, Leaky::DropNewest);
    let base: usize = kani::any();
    producer.inner.head.0.store(base, Ordering::Relaxed);
    producer.inner.tail.0.store(base, Ordering::Relaxed);
    producer.cached_head.set(base);
    consumer.cached_tail.set(base);

    let len: usize = kani::any();
    kani::assume(len <= CAP);
    for at in 0..len {
        assert!(producer.try_push(Counted(at as u8)).is_ok());
    }
    let pops: bool = kani::any();
    if pops && let Some(first) = consumer.try_pop() {
        assert!(first.0 == 0 && drops(0) == 0);
    }
    let room = producer.len() < CAP;
    assert!(producer.push(Counted(NEW)).is_ok());
    assert!(drops(NEW.into()) == u8::from(!room));

    let producer_first: bool = kani::any();
    if producer_first {
        drop(producer);
        assert!(drops(1) == 0);
        drop(consumer);
    } else {
        drop(consumer);
        assert!(drops(1) == 0);
        drop(producer);
    }
    for at in 0..CAP {
        assert!(drops(at) == u8::from(at < len));
    }
    assert!(drops(NEW.into()) == 1);

    kani::cover!(!room, "the refused value drops at once");
    kani::cover!(room && len == CAP && base == usize::MAX - 1, "queued across the wrap");
    kani::cover!(len == 0 && !producer_first, "the consumer leaves first");
}
