#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;

use profluens_core::memory::{Memory, Pool, PoolConfig};

const THREADS: usize = 6;
const ROUNDS: usize = 20_000;

static NEXT_STAMP: AtomicU64 = AtomicU64::new(1);

fn stamp_fill(memory: &mut Memory, len: usize) -> u64 {
    let stamp = NEXT_STAMP.fetch_add(1, Ordering::Relaxed);
    let bytes = memory.as_mut_full();
    let len = len.min(bytes.len());
    for (index, byte) in bytes[..len].iter_mut().enumerate() {
        *byte = (stamp as u8).wrapping_add(index as u8);
    }
    memory.set_len(len);
    stamp
}

fn stamp_check(memory: &Memory, stamp: u64) {
    bytes_check(memory, stamp);
    if let Some(&first) = memory.side().first() {
        assert_eq!(first, stamp as u8, "side bytes overwritten");
    }
}

fn bytes_check(memory: &Memory, stamp: u64) {
    for (index, byte) in memory.data().iter().enumerate() {
        assert_eq!(
            *byte,
            (stamp as u8).wrapping_add(index as u8),
            "slot handed out twice, stamp {stamp}"
        );
    }
}

fn size_for(seed: u64) -> usize {
    let sizes = [100usize, 300, 700, 1500, 3000, 9000, 40_000, 70_000];
    sizes[(seed % sizes.len() as u64) as usize]
}

fn xorshift(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

#[test]
fn sized_and_main_slots_across_threads_are_never_shared_by_two_owners() {
    let mut config = PoolConfig::heap(16 << 10, 96);
    config.bytes = 1 << 20;
    let pool = Pool::named(config, "stress");
    pool.reserve_sized(70_000, 2).unwrap();
    let (sender, receiver) = mpsc::channel::<(Memory, u64)>();
    let checker = thread::spawn(move || {
        let mut held: Vec<(Memory, u64)> = Vec::new();
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        while let Ok(item) = receiver.recv() {
            stamp_check(&item.0, item.1);
            held.push(item);
            if held.len() > 64 || xorshift(&mut state).is_multiple_of(3) {
                let at = (xorshift(&mut state) as usize) % held.len();
                let (memory, stamp) = held.swap_remove(at);
                stamp_check(&memory, stamp);
                drop(memory);
            }
        }
        for (memory, stamp) in held {
            stamp_check(&memory, stamp);
        }
    });
    thread::scope(|scope| {
        for worker in 0..THREADS {
            let pool = pool.clone();
            let sender = sender.clone();
            scope.spawn(move || {
                let mut state = 0x1234_5678u64 + worker as u64 * 7919;
                let mut local: Vec<(Memory, u64)> = Vec::new();
                for round in 0..ROUNDS {
                    let pick = xorshift(&mut state);
                    let taken = if pick.is_multiple_of(4) {
                        pool.try_acquire().map(|memory| (memory, 16 << 10))
                    } else {
                        let size = size_for(pick >> 8);
                        pool.try_acquire_sized(size).unwrap().map(|memory| (memory, size))
                    };
                    if let Some((mut memory, len)) = taken {
                        let stamp = stamp_fill(&mut memory, len);
                        if pick.is_multiple_of(5) {
                            let _ = memory.set_side(&[stamp as u8; 16]);
                        }
                        match pick % 7 {
                            0 | 1 => {
                                let copy = memory.clone();
                                sender.send((copy, stamp)).unwrap();
                                local.push((memory, stamp));
                            }
                            2 => {
                                if let Some(view) = memory.slice(1, len.min(memory.len()) - 1) {
                                    sender.send((memory, stamp)).unwrap();
                                    drop(view);
                                } else {
                                    sender.send((memory, stamp)).unwrap();
                                }
                            }
                            _ => local.push((memory, stamp)),
                        }
                    }
                    if local.len() > 24 || (round % 3 == 0 && !local.is_empty()) {
                        let at = (xorshift(&mut state) as usize) % local.len();
                        let (mut memory, stamp) = local.swap_remove(at);
                        stamp_check(&memory, stamp);
                        if pick.is_multiple_of(11) {
                            let refill = memory.len();
                            let fresh = stamp_fill(&mut memory, refill);
                            bytes_check(&memory, fresh);
                        }
                    }
                }
                for (memory, stamp) in local {
                    stamp_check(&memory, stamp);
                }
            });
        }
    });
    drop(sender);
    drop(pool);
    checker.join().unwrap();
}

#[test]
fn views_outliving_their_pool_release_on_other_threads() {
    for _ in 0..200 {
        let mut config = PoolConfig::heap(4096, 16);
        config.bytes = 64 << 10;
        let pool = Pool::named(config, "outlive");
        let mut views = Vec::new();
        for size in [64usize, 200, 900, 4000, 5000] {
            if let Some(mut memory) = pool.try_acquire_sized(size).unwrap() {
                let stamp = stamp_fill(&mut memory, size);
                views.push((memory.clone(), stamp));
                views.push((memory, stamp));
            }
        }
        if let Some(mut memory) = pool.try_acquire() {
            let stamp = stamp_fill(&mut memory, 4096);
            views.push((memory, stamp));
        }
        let (left, right): (Vec<_>, Vec<_>) =
            views.into_iter().enumerate().partition(|(i, _)| i % 2 == 0);
        let first = thread::spawn(move || {
            for (_, (memory, stamp)) in left {
                stamp_check(&memory, stamp);
            }
        });
        let second = thread::spawn(move || {
            for (_, (memory, stamp)) in right {
                stamp_check(&memory, stamp);
            }
        });
        drop(pool);
        first.join().unwrap();
        second.join().unwrap();
    }
}
