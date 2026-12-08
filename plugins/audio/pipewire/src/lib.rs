pub mod out;
#[cfg(all(target_os = "linux", feature = "pipewire"))]
pub mod pw;
pub mod ring;
pub mod sink;

pub use out::{
    AudioClock, AudioOut, CHANNELS, DEFAULT_RATE, MAX_RATE, OutConfig, OutError, OutShared,
    Renderer, StreamState,
};
#[cfg(all(target_os = "linux", feature = "pipewire"))]
pub use pw::{PwBackend, PwStage};
pub use ring::{Consumer, Producer, Ring};
pub use sink::{DESC, DESC_FIXED_RATE, PipeWireSink};

use profluens_registry::{Elements, Registry};

pub static ELEMENTS: Elements = &[&sink::DESC];

pub fn register(registry: &mut Registry) {
    registry.register_all(ELEMENTS);
}

#[cfg(test)]
#[allow(unsafe_code, clippy::panic, clippy::unwrap_used)]
pub(crate) mod rt_guard {
    use std::alloc::{GlobalAlloc, Layout, System};
    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    use crate::out::OutShared;

    unsafe extern "C" {
        fn pthread_self() -> usize;
    }

    const MAX_GUARD_SLOTS: usize = 16;

    #[cfg_attr(not(all(target_os = "linux", feature = "pipewire")), allow(dead_code))]
    struct GuardSlot {
        claimed: AtomicBool,
        is_live: AtomicBool,
        target_shared: AtomicUsize,
        guarded_tid: AtomicUsize,
        alloc_hits: AtomicUsize,
        lock_hits: AtomicUsize,
        callbacks: AtomicUsize,
        silence_calls: AtomicUsize,
        signal_calls: AtomicUsize,
    }

    impl GuardSlot {
        const fn new() -> Self {
            Self {
                claimed: AtomicBool::new(false),
                is_live: AtomicBool::new(false),
                target_shared: AtomicUsize::new(0),
                guarded_tid: AtomicUsize::new(0),
                alloc_hits: AtomicUsize::new(0),
                lock_hits: AtomicUsize::new(0),
                callbacks: AtomicUsize::new(0),
                silence_calls: AtomicUsize::new(0),
                signal_calls: AtomicUsize::new(0),
            }
        }
    }

    static GUARD_SLOTS: [GuardSlot; MAX_GUARD_SLOTS] =
        [const { GuardSlot::new() }; MAX_GUARD_SLOTS];
    static ACTIVE_GUARDS: AtomicUsize = AtomicUsize::new(0);

    #[inline]
    fn current_pthread() -> usize {
        // SAFETY: pthread_self has no preconditions and never allocates or locks.
        unsafe { pthread_self() }
    }

    #[inline]
    fn record_alloc_if_guarded() {
        if ACTIVE_GUARDS.load(Ordering::Relaxed) == 0 {
            return;
        }
        let tid = current_pthread();
        for slot in &GUARD_SLOTS {
            if slot.guarded_tid.load(Ordering::Relaxed) == tid {
                slot.alloc_hits.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    fn claim_guard_slot() -> usize {
        loop {
            for (slot_idx, slot) in GUARD_SLOTS.iter().enumerate() {
                if slot
                    .claimed
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
                {
                    slot.is_live.store(false, Ordering::SeqCst);
                    slot.target_shared.store(0, Ordering::SeqCst);
                    slot.guarded_tid.store(0, Ordering::SeqCst);
                    slot.alloc_hits.store(0, Ordering::SeqCst);
                    slot.lock_hits.store(0, Ordering::SeqCst);
                    slot.callbacks.store(0, Ordering::SeqCst);
                    slot.silence_calls.store(0, Ordering::SeqCst);
                    slot.signal_calls.store(0, Ordering::SeqCst);
                    return slot_idx;
                }
            }
            std::thread::yield_now();
        }
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    fn release_guard_slot(slot_idx: usize) {
        let slot = &GUARD_SLOTS[slot_idx];
        slot.is_live.store(false, Ordering::SeqCst);
        slot.target_shared.store(0, Ordering::SeqCst);
        slot.guarded_tid.store(0, Ordering::SeqCst);
        ACTIVE_GUARDS.fetch_sub(1, Ordering::SeqCst);
        slot.claimed.store(false, Ordering::Release);
    }

    struct RtCountingAlloc;

    // SAFETY: delegates every allocation call directly to System without re-entering or allocating.
    unsafe impl GlobalAlloc for RtCountingAlloc {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            record_alloc_if_guarded();
            unsafe { System.alloc(layout) }
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            record_alloc_if_guarded();
            unsafe { System.alloc_zeroed(layout) }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            record_alloc_if_guarded();
            unsafe { System.realloc(ptr, layout, new_size) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            record_alloc_if_guarded();
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    #[global_allocator]
    static GLOBAL_ALLOC: RtCountingAlloc = RtCountingAlloc;

    /// Records or asserts that the current thread is not inside a guarded RT callback when taking
    /// a mutex (D5-N4, D8-N3). Never panics across extern "C" live callbacks.
    #[inline]
    pub(crate) fn assert_not_in_rt_callback(label: &'static str) {
        if ACTIVE_GUARDS.load(Ordering::Relaxed) == 0 {
            return;
        }
        let tid = current_pthread();
        for slot in &GUARD_SLOTS {
            if slot.guarded_tid.load(Ordering::Relaxed) == tid {
                slot.lock_hits.fetch_add(1, Ordering::SeqCst);
                if !slot.is_live.load(Ordering::Relaxed) {
                    panic!("RT callback acquired mutex ({label})");
                }
            }
        }
    }

    /// Temporarily pauses RT counting on the current thread while a test-only hook simulates
    /// concurrent off-thread producer actions during a mocked RT render.
    pub(crate) fn without_rt_guard<T>(body: impl FnOnce() -> T) -> T {
        if ACTIVE_GUARDS.load(Ordering::Relaxed) == 0 {
            return body();
        }
        let tid = current_pthread();
        let mut paused_slot = None;
        for (slot_idx, slot) in GUARD_SLOTS.iter().enumerate() {
            if slot
                .guarded_tid
                .compare_exchange(tid, 0, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
            {
                paused_slot = Some(slot_idx);
                break;
            }
        }
        struct RestoreGuard {
            slot_idx: Option<usize>,
            tid: usize,
        }
        impl Drop for RestoreGuard {
            fn drop(&mut self) {
                if let Some(slot_idx) = self.slot_idx {
                    GUARD_SLOTS[slot_idx].guarded_tid.store(self.tid, Ordering::SeqCst);
                }
            }
        }
        let _restore = RestoreGuard { slot_idx: paused_slot, tid };
        body()
    }

    /// Runs `body` under the RT allocation and lock guard, returning the number of heap
    /// allocations and deallocations made on this thread (D5-N4, D7-N2).
    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    pub(crate) fn count_rt_allocs<T>(body: impl FnOnce() -> T) -> (T, usize) {
        let slot_idx = claim_guard_slot();
        let slot = &GUARD_SLOTS[slot_idx];
        ACTIVE_GUARDS.fetch_add(1, Ordering::SeqCst);
        slot.guarded_tid.store(current_pthread(), Ordering::SeqCst);
        struct ClearGuard(usize);
        impl Drop for ClearGuard {
            fn drop(&mut self) {
                release_guard_slot(self.0);
            }
        }
        let _clear = ClearGuard(slot_idx);
        let out = body();
        let hits = slot.alloc_hits.load(Ordering::SeqCst);
        (out, hits)
    }

    /// Test-only mutex wrapper that checks every lock acquisition against active RT callbacks
    /// (D9-N2).
    pub(crate) struct CheckedMutex<T> {
        inner: std::sync::Mutex<T>,
        label: &'static str,
    }

    impl<T> CheckedMutex<T> {
        pub(crate) const fn new(value: T, label: &'static str) -> Self {
            Self { inner: std::sync::Mutex::new(value), label }
        }

        pub(crate) fn lock(&self) -> std::sync::LockResult<std::sync::MutexGuard<'_, T>> {
            assert_not_in_rt_callback(self.label);
            self.inner.lock()
        }
    }

    /// Records a live RT silence fill on the guarded slot for the current thread (D9-N3).
    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    #[inline]
    pub(crate) fn record_live_silence_call() {
        if ACTIVE_GUARDS.load(Ordering::Relaxed) == 0 {
            return;
        }
        let tid = current_pthread();
        for slot in &GUARD_SLOTS {
            if slot.is_live.load(Ordering::Relaxed)
                && slot.guarded_tid.load(Ordering::Relaxed) == tid
            {
                slot.silence_calls.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Records a live RT EventSignal wake on the guarded slot for the current thread (D9-N3).
    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    #[inline]
    pub(crate) fn record_live_signal_call() {
        if ACTIVE_GUARDS.load(Ordering::Relaxed) == 0 {
            return;
        }
        let tid = current_pthread();
        for slot in &GUARD_SLOTS {
            if slot.is_live.load(Ordering::Relaxed)
                && slot.guarded_tid.load(Ordering::Relaxed) == tid
            {
                slot.signal_calls.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Guard installed inside the live PipeWire `.process` callback to track heap allocs/deallocs
    /// and mutex locks per stream on the real RT data thread (D5-N4, D7-N2, D8-N2, D8-N3, D9-N4).
    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    pub(crate) struct LiveRtCallbackGuard {
        slot_entry: Option<(usize, usize)>,
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    impl Drop for LiveRtCallbackGuard {
        fn drop(&mut self) {
            if let Some((slot_idx, tid)) = self.slot_entry {
                let slot = &GUARD_SLOTS[slot_idx];
                if slot
                    .guarded_tid
                    .compare_exchange(tid, 0, Ordering::SeqCst, Ordering::Relaxed)
                    .is_ok()
                {
                    slot.callbacks.fetch_add(1, Ordering::Release);
                }
            }
        }
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    #[inline]
    pub(crate) fn enter_live_rt_callback(shared: &Arc<OutShared>) -> LiveRtCallbackGuard {
        if ACTIVE_GUARDS.load(Ordering::Relaxed) == 0 {
            return LiveRtCallbackGuard { slot_entry: None };
        }
        let shared_key = Arc::as_ptr(shared) as usize;
        let tid = current_pthread();
        for (slot_idx, slot) in GUARD_SLOTS.iter().enumerate() {
            if slot.is_live.load(Ordering::Acquire)
                && slot.target_shared.load(Ordering::Acquire) == shared_key
                && slot
                    .guarded_tid
                    .compare_exchange(0, tid, Ordering::SeqCst, Ordering::Acquire)
                    .is_ok()
            {
                if slot.is_live.load(Ordering::Acquire)
                    && slot.target_shared.load(Ordering::Acquire) == shared_key
                {
                    return LiveRtCallbackGuard { slot_entry: Some((slot_idx, tid)) };
                }
                let _ =
                    slot.guarded_tid.compare_exchange(tid, 0, Ordering::SeqCst, Ordering::Relaxed);
            }
        }
        LiveRtCallbackGuard { slot_entry: None }
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    pub(crate) struct LiveRtGuardSession {
        slot_idx: usize,
        _shared: Arc<OutShared>,
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    impl LiveRtGuardSession {
        pub(crate) fn start(shared: &Arc<OutShared>) -> Self {
            let slot_idx = claim_guard_slot();
            let slot = &GUARD_SLOTS[slot_idx];
            let shared_hold = Arc::clone(shared);
            slot.target_shared.store(Arc::as_ptr(&shared_hold) as usize, Ordering::SeqCst);
            slot.is_live.store(true, Ordering::SeqCst);
            ACTIVE_GUARDS.fetch_add(1, Ordering::SeqCst);
            Self { slot_idx, _shared: shared_hold }
        }

        pub(crate) fn callbacks(&self) -> usize {
            GUARD_SLOTS[self.slot_idx].callbacks.load(Ordering::Acquire)
        }

        pub(crate) fn alloc_hits(&self) -> usize {
            GUARD_SLOTS[self.slot_idx].alloc_hits.load(Ordering::Acquire)
        }

        pub(crate) fn lock_hits(&self) -> usize {
            GUARD_SLOTS[self.slot_idx].lock_hits.load(Ordering::Acquire)
        }

        pub(crate) fn silence_calls(&self) -> usize {
            GUARD_SLOTS[self.slot_idx].silence_calls.load(Ordering::Acquire)
        }

        pub(crate) fn signal_calls(&self) -> usize {
            GUARD_SLOTS[self.slot_idx].signal_calls.load(Ordering::Acquire)
        }
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    impl Drop for LiveRtGuardSession {
        fn drop(&mut self) {
            release_guard_slot(self.slot_idx);
        }
    }
}
