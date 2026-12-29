use std::sync::atomic::AtomicU32;
use std::sync::atomic::AtomicU64 as Tally;
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use crate::error::RestOn;
use crate::id::{ElementId, SrcPad};

#[cfg(loom)]
use loom::sync::atomic::{AtomicBool, AtomicU64, Ordering, fence};
#[cfg(loom)]
use loom::sync::{Condvar, Mutex};

#[cfg(not(loom))]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering, fence};
#[cfg(not(loom))]
use std::sync::{Condvar, Mutex};

use crate::pipeline::SchedulerStats;

/// Store to load fence for loom, which treats SeqCst accesses as acquire and release.
#[inline(always)]
fn store_before_load() {
    #[cfg(loom)]
    fence(Ordering::SeqCst);
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Wake {
    Signal,
    Timeout,
}

/// What a parked group rests on, [`REST_NONE`] when a timer, IO or the outside can end it.
pub(crate) const REST_NONE: u64 = 0;
const REST_INPUT: u64 = 1 << 62;
const REST_RING: u64 = 2 << 62;
const REST_POOL: u64 = 3 << 62;
const REST_KIND: u64 = 3 << 62;
const REST_PAD: u64 = (1 << 30) - 1;

/// The rest word of `on`, a pad past 30 bits named by its low bits.
pub(crate) fn rest_word(on: Option<RestOn>) -> u64 {
    match on {
        None => REST_NONE,
        Some(RestOn::Input) => REST_INPUT,
        Some(RestOn::Ring { element, pad }) => {
            REST_RING | (pad.0 as u64 & REST_PAD) << 32 | element.0 as u64
        }
        Some(RestOn::Pool { element }) => REST_POOL | element.0 as u64,
    }
}

pub(crate) fn rest_of(word: u64) -> Option<RestOn> {
    let element = ElementId(word as u32);
    match word & REST_KIND {
        REST_INPUT => Some(RestOn::Input),
        REST_RING => Some(RestOn::Ring { element, pad: SrcPad((word >> 32 & REST_PAD) as u32) }),
        REST_POOL => Some(RestOn::Pool { element }),
        _ => None,
    }
}

/// What a look at one parked group found.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Rested {
    /// The epoch the group sampled before its pass, plus one.
    pub(crate) park: u64,
    pub(crate) rest: u64,
    pub(crate) head: u32,
    /// Its parks that ran out the backstop, each followed by a pass.
    pub(crate) ticks: u64,
}

impl Rested {
    /// The same park on the same rest, its backstop passes aside.
    pub(crate) fn same(&self, other: &Rested) -> bool {
        (self.park, self.rest, self.head) == (other.park, other.rest, other.head)
    }
}

/// One group's wake station, an eventcount with one parker and any number of signalers.
pub(crate) struct Station {
    epoch: AtomicU64,
    /// Zero while awake, the epoch the parker saw plus one while it parks.
    parked: AtomicU64,
    gate: Mutex<()>,
    cond: Condvar,
    pub(crate) bell: OnceLock<Arc<dyn Fn() + Send + Sync>>,
    /// The rest word of the group's last pass, stored before it parks.
    rest: Tally,
    head: AtomicU32,
    parks: Tally,
    tick_expiries: Tally,
    late_wakes: Tally,
    empty_wakes: Tally,
    parked_ns: Tally,
}

impl Station {
    pub(crate) fn new() -> Station {
        Station {
            epoch: AtomicU64::new(0),
            parked: AtomicU64::new(0),
            gate: Mutex::new(()),
            cond: Condvar::new(),
            bell: OnceLock::new(),
            rest: Tally::new(REST_NONE),
            head: AtomicU32::new(u32::MAX),
            parks: Tally::new(0),
            tick_expiries: Tally::new(0),
            late_wakes: Tally::new(0),
            empty_wakes: Tally::new(0),
            parked_ns: Tally::new(0),
        }
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    /// Wake the parker after the change is published.
    pub(crate) fn signal(&self) {
        // Dekker with `park`, bump then load `parked`, so the parker sees the bump or is notified.
        self.epoch.fetch_add(1, Ordering::SeqCst);
        store_before_load();
        if self.parked.load(Ordering::SeqCst) != 0 {
            if let Some(ring) = self.bell.get() {
                return ring();
            }
            let _g = self.gate.lock().unwrap_or_else(|e| e.into_inner());
            self.cond.notify_one();
        }
    }

    /// Sleep until a signal or `timeout` unless the epoch already moved past `seen`.
    // Times the threaded driver's park for its idle accounting.
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn park(
        &self,
        seen: u64,
        timeout: Option<Duration>,
        sleep: Option<&mut dyn FnMut(Duration) -> bool>,
    ) -> Wake {
        // Dekker with `signal`, raise `parked` then load the epoch.
        self.parked.store(seen.saturating_add(1), Ordering::SeqCst);
        store_before_load();
        let guard =
            self.bell.get().is_none().then(|| self.gate.lock().unwrap_or_else(|e| e.into_inner()));
        let mut wake = Wake::Signal;
        if self.epoch.load(Ordering::SeqCst) == seen {
            let at = Instant::now();
            let timed_out = match (guard, timeout) {
                (None, t) => !sleep.is_some_and(|s| s(t.unwrap_or(Duration::MAX))),
                (Some(g), Some(t)) => {
                    self.cond.wait_timeout(g, t).is_ok_and(|(_, r)| r.timed_out())
                }
                (Some(g), None) => self.cond.wait(g).is_err(),
            };
            wake = if timed_out { Wake::Timeout } else { Wake::Signal };
            self.parks.fetch_add(1, Ordering::Relaxed);
            self.parked_ns.fetch_add(at.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        self.parked.store(0, Ordering::SeqCst);
        wake
    }

    /// Names the group by its head, once as it is built.
    pub(crate) fn set_head(&self, head: ElementId) {
        self.head.store(head.0, Ordering::Relaxed);
    }

    /// What the pass before the next park rested on, the one store a park costs the group.
    pub(crate) fn set_rest(&self, word: u64) {
        self.rest.store(word, Ordering::Relaxed);
    }

    /// A group parked on a rest only another group ends, signaled by nothing since it sampled the
    /// epoch for its pass. None otherwise.
    pub(crate) fn at_rest(&self) -> Option<Rested> {
        let park = self.parked.load(Ordering::SeqCst);
        // After the park word, so the rest and the ticks are those before that park or later.
        let (rest, ticks) =
            (self.rest.load(Ordering::Relaxed), self.tick_expiries.load(Ordering::Relaxed));
        let unsignaled = park != 0 && self.epoch.load(Ordering::SeqCst) == park - 1;
        let head = self.head.load(Ordering::Relaxed);
        (unsignaled && rest != REST_NONE).then_some(Rested { park, rest, head, ticks })
    }

    pub(crate) fn count_tick_expiry(&self) {
        self.tick_expiries.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn count_late_wake(&self) {
        self.late_wakes.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn count_empty_wake(&self) {
        self.empty_wakes.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn stats(&self) -> SchedulerStats {
        SchedulerStats {
            parks: self.parks.load(Ordering::Relaxed),
            tick_expiries: self.tick_expiries.load(Ordering::Relaxed),
            late_wakes: self.late_wakes.load(Ordering::Relaxed),
            empty_wakes: self.empty_wakes.load(Ordering::Relaxed),
            parked_ns: self.parked_ns.load(Ordering::Relaxed),
        }
    }
}

#[derive(Clone)]
pub struct Waker(pub(crate) Arc<Station>);

impl Waker {
    pub fn wake(&self) {
        self.0.signal();
    }

    pub fn set_bell(&self, bell: Arc<dyn Fn() + Send + Sync>) {
        let _ = self.0.bell.set(bell);
    }
}

pub(crate) struct Room {
    flag: AtomicBool,
    /// Runs as a raise starts, so a test lands a take between a producer's look and its raise.
    #[cfg(all(test, not(loom)))]
    pub(crate) before_raise: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

impl Room {
    pub(crate) fn new() -> Room {
        Room {
            flag: AtomicBool::new(false),
            #[cfg(all(test, not(loom)))]
            before_raise: OnceLock::new(),
        }
    }

    pub(crate) fn raise(&self) {
        #[cfg(all(test, not(loom)))]
        if let Some(hook) = self.before_raise.get() {
            hook();
        }
        // Pairs with the fence in `try_pop`, the consumer sees the flag or the retry sees room.
        self.flag.store(true, Ordering::SeqCst);
        fence(Ordering::SeqCst);
    }

    /// Consumer side after a successful `try_pop`, true when the producer must be signaled.
    pub(crate) fn take(&self) -> bool {
        self.flag.load(Ordering::Relaxed) && self.flag.swap(false, Ordering::SeqCst)
    }
}

pub(crate) struct Starved {
    /// Odd while a station is enlisted, one up as the first enlists and as they are signaled.
    turn: AtomicU64,
    /// Weak, a group that ended is dropped as the next one joins.
    list: Mutex<Vec<Weak<Station>>>,
}

impl Starved {
    // One empty list per pool, at pool construction.
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn new() -> Starved {
        Starved { turn: AtomicU64::new(0), list: Mutex::new(Vec::new()) }
    }

    pub(crate) fn reserve(&self, groups: usize) {
        self.list.lock().unwrap_or_else(|e| e.into_inner()).reserve(groups);
    }

    pub(crate) fn enlist(&self, station: &Arc<Station>) {
        let mut list = self.list.lock().unwrap_or_else(|e| e.into_inner());
        list.retain(|listed| listed.strong_count() > 0);
        if !list.iter().any(|listed| std::ptr::eq(listed.as_ptr(), Arc::as_ptr(station))) {
            list.push(Arc::downgrade(station));
        }
        // Written under the list lock alone, and stored each time for the Dekker with `wake`.
        self.turn.store(self.turn.load(Ordering::Relaxed) | 1, Ordering::SeqCst);
    }

    pub(crate) fn wanted(&self) -> bool {
        self.turn.load(Ordering::Relaxed) & 1 != 0
    }

    /// The wait that goes on, another number once its stations were signaled.
    pub(crate) fn wait(&self) -> Option<u64> {
        let turn = self.turn.load(Ordering::SeqCst);
        (turn & 1 != 0).then_some(turn)
    }

    pub(crate) fn wake(&self) {
        if self.turn.load(Ordering::SeqCst) & 1 == 0 {
            return;
        }
        let mut list = self.list.lock().unwrap_or_else(|e| e.into_inner());
        let turn = self.turn.load(Ordering::Relaxed);
        self.turn.store(turn + (turn & 1), Ordering::SeqCst);
        for station in list.drain(..).filter_map(|listed| listed.upgrade()) {
            station.signal();
        }
    }
}

#[cfg(all(test, not(loom)))]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    #[test]
    fn a_park_returns_at_once_when_the_epoch_moved() {
        let st = Station::new();
        let seen = st.epoch();
        st.signal();
        let at = Instant::now();
        assert_eq!(st.park(seen, Some(Duration::from_secs(30)), None), Wake::Signal);
        assert!(at.elapsed() < Duration::from_secs(5));
        assert_eq!(st.stats().parks, 0, "it never slept");
    }

    #[test]
    fn a_park_times_out_and_is_counted() {
        let st = Station::new();
        assert_eq!(st.park(st.epoch(), Some(Duration::from_millis(20)), None), Wake::Timeout);
        let s = st.stats();
        assert_eq!((s.parks, s.tick_expiries), (1, 0), "the driver decides what a tick is");
        assert!(s.parked_ns >= 15_000_000);
    }

    #[test]
    fn a_signal_from_another_thread_ends_the_sleep() {
        let st = Arc::new(Station::new());
        let seen = st.epoch();
        let signaler = {
            let st = Arc::clone(&st);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(20));
                st.signal();
            })
        };
        assert_eq!(st.park(seen, Some(Duration::from_secs(30)), None), Wake::Signal);
        signaler.join().unwrap();
    }

    #[test]
    fn room_is_taken_once_per_raise() {
        let room = Room::new();
        assert!(!room.take());
        room.raise();
        assert!(room.take());
        assert!(!room.take());
    }

    #[test]
    fn starved_signals_each_enlisted_station_once() {
        let starved = Starved::new();
        let (a, b) = (Arc::new(Station::new()), Arc::new(Station::new()));
        starved.wake();
        assert_eq!(a.epoch(), 0, "nobody enlisted, nobody signaled");
        starved.enlist(&a);
        starved.enlist(&a);
        starved.enlist(&b);
        starved.wake();
        starved.wake();
        assert_eq!((a.epoch(), b.epoch()), (1, 1));
    }

    /// A pool that never runs short wakes no holder, those of groups that ended must not pile up.
    #[test]
    fn a_station_that_is_gone_is_neither_kept_nor_listed() {
        let (starved, stays) = (Starved::new(), Arc::new(Station::new()));
        starved.enlist(&stays);
        for _ in 0..8 {
            let gone = Arc::new(Station::new());
            starved.enlist(&gone);
            assert_eq!(Arc::strong_count(&gone), 1);
            drop(gone);
            assert_eq!(starved.list.lock().unwrap().len(), 2);
        }
        starved.wake();
        assert_eq!((stays.epoch(), starved.list.lock().unwrap().len()), (1, 0));
    }

    #[test]
    fn a_wait_keeps_its_number_until_it_is_signaled() {
        let starved = Starved::new();
        let (a, b) = (Arc::new(Station::new()), Arc::new(Station::new()));
        assert_eq!(starved.wait(), None);
        starved.enlist(&a);
        let first = starved.wait();
        assert!(first.is_some() && starved.wanted());
        starved.enlist(&a);
        starved.enlist(&b);
        assert_eq!(starved.wait(), first, "refused again with nothing back is the same wait");
        starved.wake();
        starved.wake();
        assert!(starved.wait().is_none() && !starved.wanted());
        starved.enlist(&a);
        assert!(starved.wait().is_some() && starved.wait() != first);
    }
}

// Parks below pass no timeout, so a lost wake is a deadlock loom reports.
#[cfg(loom)]
mod loom_tests {
    use super::*;
    use crate::ring::spsc;
    use loom::sync::atomic::AtomicUsize;

    fn park_until(st: &Station, mut work: impl FnMut() -> bool) {
        loop {
            let seen = st.epoch();
            if work() {
                return;
            }
            st.park(seen, None, None);
        }
    }

    #[test]
    fn loom_station_one_signaler() {
        loom::model(|| {
            let st = Arc::new(Station::new());
            let work = Arc::new(AtomicUsize::new(0));
            let signaler = {
                let (st, work) = (Arc::clone(&st), Arc::clone(&work));
                loom::thread::spawn(move || {
                    work.store(1, Ordering::Release);
                    st.signal();
                })
            };
            park_until(&st, || work.load(Ordering::Acquire) == 1);
            signaler.join().unwrap();
        });
    }

    struct ModelBell {
        count: Mutex<u64>,
        cond: Condvar,
    }

    impl ModelBell {
        fn new() -> Arc<ModelBell> {
            Arc::new(ModelBell { count: Mutex::new(0), cond: Condvar::new() })
        }

        fn ring(&self) {
            *self.count.lock().unwrap() += 1;
            self.cond.notify_one();
        }

        fn sleep(&self) -> bool {
            let mut n = self.count.lock().unwrap();
            while *n == 0 {
                n = self.cond.wait(n).unwrap();
            }
            *n = 0;
            true
        }
    }

    fn park_in_until(st: &Station, bell: &ModelBell, mut work: impl FnMut() -> bool) {
        loop {
            let seen = st.epoch();
            if work() {
                return;
            }
            st.park(seen, None, Some(&mut |_| bell.sleep()));
        }
    }

    #[test]
    fn loom_station_parked_in_the_reactor_one_signaler() {
        loom::model(|| {
            let st = Arc::new(Station::new());
            let bell = ModelBell::new();
            let ring = Arc::clone(&bell);
            Waker(Arc::clone(&st)).set_bell(Arc::new(move || ring.ring()));
            let work = Arc::new(AtomicUsize::new(0));
            let signaler = {
                let (st, work) = (Arc::clone(&st), Arc::clone(&work));
                loom::thread::spawn(move || {
                    work.store(1, Ordering::Release);
                    st.signal();
                })
            };
            park_in_until(&st, &bell, || work.load(Ordering::Acquire) == 1);
            signaler.join().unwrap();
        });
    }

    #[test]
    fn loom_station_parked_in_the_reactor_two_signalers() {
        let mut model = loom::model::Builder::new();
        model.preemption_bound = Some(3);
        model.check(|| {
            let st = Arc::new(Station::new());
            let bell = ModelBell::new();
            let ring = Arc::clone(&bell);
            Waker(Arc::clone(&st)).set_bell(Arc::new(move || ring.ring()));
            let work = Arc::new((AtomicUsize::new(0), AtomicUsize::new(0)));
            let spawn = |first: bool| {
                let (st, work) = (Arc::clone(&st), Arc::clone(&work));
                loom::thread::spawn(move || {
                    let cell = if first { &work.0 } else { &work.1 };
                    cell.store(1, Ordering::Release);
                    st.signal();
                })
            };
            let (a, b) = (spawn(true), spawn(false));
            park_in_until(&st, &bell, || {
                work.0.load(Ordering::Acquire) == 1 && work.1.load(Ordering::Acquire) == 1
            });
            a.join().unwrap();
            b.join().unwrap();
        });
    }

    // Raise with a swap, loom lets the parker's swap miss a later plain store.
    #[test]
    fn loom_reactor_flag_taken_by_a_swap_loses_no_wake() {
        let mut model = loom::model::Builder::new();
        model.preemption_bound = Some(3);
        model.check(|| {
            let st = Arc::new(Station::new());
            let shared = Arc::new((AtomicBool::new(false), AtomicUsize::new(0)));
            let spawn = || {
                let (waker, shared) = (Waker(Arc::clone(&st)), Arc::clone(&shared));
                loom::thread::spawn(move || {
                    shared.1.fetch_add(1, Ordering::AcqRel);
                    shared.0.swap(true, Ordering::AcqRel);
                    waker.wake();
                })
            };
            let helpers = [spawn(), spawn()];
            let mut taken = 0;
            loop {
                let seen = st.epoch();
                if shared.0.swap(false, Ordering::AcqRel) {
                    taken += shared.1.swap(0, Ordering::AcqRel);
                }
                if taken == 2 {
                    break;
                }
                st.park(seen, None, None);
            }
            helpers.into_iter().for_each(|h| h.join().unwrap());
        });
    }

    #[test]
    fn loom_station_two_signalers() {
        let mut model = loom::model::Builder::new();
        model.preemption_bound = Some(3);
        model.check(|| {
            let st = Arc::new(Station::new());
            let work = Arc::new((AtomicUsize::new(0), AtomicUsize::new(0)));
            let spawn = |first: bool| {
                let (st, work) = (Arc::clone(&st), Arc::clone(&work));
                loom::thread::spawn(move || {
                    let cell = if first { &work.0 } else { &work.1 };
                    cell.store(1, Ordering::Release);
                    st.signal();
                })
            };
            let (a, b) = (spawn(true), spawn(false));
            park_until(&st, || {
                work.0.load(Ordering::Acquire) == 1 && work.1.load(Ordering::Acquire) == 1
            });
            a.join().unwrap();
            b.join().unwrap();
        });
    }

    #[test]
    fn loom_room_wakes_a_staged_producer() {
        loom::model(|| {
            let (p, c) = spsc::<usize>(1);
            p.try_push(0).expect("an empty ring has room");
            let st = Arc::new(Station::new());
            let room = Arc::new(Room::new());
            let consumer = {
                let (st, room) = (Arc::clone(&st), Arc::clone(&room));
                loom::thread::spawn(move || {
                    assert_eq!(c.try_pop(), Some(0));
                    if room.take() {
                        st.signal();
                    }
                    c
                })
            };
            let mut staged = Some(1);
            park_until(&st, || {
                let Some(v) = staged.take() else { return true };
                let Err(v) = p.try_push(v) else { return true };
                room.raise();
                match p.try_push(v) {
                    Ok(()) => true,
                    Err(v) => {
                        staged = Some(v);
                        false
                    }
                }
            });
            let c = consumer.join().unwrap();
            assert_eq!(c.try_pop(), Some(1), "the staged value went in");
        });
    }

    #[test]
    fn loom_clock_jump_wakes_a_group_idle_on_a_deadline() {
        use crate::clock::{Clock, GroupWake, MockClock, Nap};
        use crate::command::Control;
        use crate::time::Timestamp;
        loom::model(|| {
            let st = Arc::new(Station::new());
            let shared = Control::new(Arc::new(std::sync::atomic::AtomicI64::new(0)));
            shared.install_stations(vec![Arc::clone(&st)]);
            let clock = MockClock::new();
            clock.attach(GroupWake::new(&shared));
            let deadline = Timestamp::from_millis(10);
            let jumper = {
                let clock = clock.clone();
                loom::thread::spawn(move || clock.advance(deadline))
            };
            park_until(&st, || match clock.nap(deadline) {
                Nap::Due => true,
                Nap::Signal => false,
                Nap::Sleep(_) => unreachable!("a virtual clock is never slept on"),
            });
            jumper.join().unwrap();
        });
    }

    #[test]
    fn loom_starved_wakes_on_a_returned_slot() {
        loom::model(|| {
            let st = Arc::new(Station::new());
            let starved = Arc::new(Starved::new());
            let free = Arc::new(Mutex::new(0u32));
            let freer = {
                let (starved, free) = (Arc::clone(&starved), Arc::clone(&free));
                loom::thread::spawn(move || {
                    *free.lock().unwrap() += 1;
                    starved.wake();
                    let stolen = {
                        let mut slots = free.lock().unwrap();
                        let there = *slots > 0;
                        if there {
                            *slots -= 1;
                        }
                        there
                    };
                    if stolen {
                        *free.lock().unwrap() += 1;
                        starved.wake();
                    }
                })
            };
            let acquire = || {
                let mut slots = free.lock().unwrap();
                let got = *slots > 0;
                if got {
                    *slots -= 1;
                }
                got
            };
            park_until(&st, || {
                if acquire() {
                    return true;
                }
                starved.enlist(&st);
                acquire()
            });
            freer.join().unwrap();
        });
    }
}
