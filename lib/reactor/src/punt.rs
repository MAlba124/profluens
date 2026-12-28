//! Adaptive `io_uring` read punting state machine and per-device cache.

use std::os::fd::BorrowedFd;
use std::time::Duration;

use crate::disk::{self, Storage};

/// Consecutive misses before flipping a sequential file from inline to punted.
pub(crate) const SEQUENTIAL_MISS_THRESHOLD: u8 = 3;
/// Consecutive misses before flipping a random-access file or device from inline to punted.
pub(crate) const RANDOM_MISS_THRESHOLD: u8 = 2;
/// Initial probe cadence while a file is punted, doubling on failed probes up to
/// `MAX_PROBE_INTERVAL`.
pub(crate) const INITIAL_PROBE_INTERVAL: u8 = 4;
/// Maximum probe cadence while a file is punted.
pub(crate) const MAX_PROBE_INTERVAL: u8 = 32;
/// Initial probe cadence for new random-mode opens on a cold device.
const DEVICE_INITIAL_PROBE: u8 = 8;
/// Maximum probe cadence for new random-mode opens on a cold device.
const DEVICE_MAX_PROBE: u8 = 32;
/// Inline device table capacity, zero heap allocation.
const MAX_DEVICES: usize = 16;
/// Largest read length tried inline while other file ops are already in flight.
/// Larger concurrent reads benefit from multi-core `io-wq` `copy_to_user` parallelism.
pub(crate) const CONCURRENT_INLINE_MAX_BYTES: usize = 16 * 1024;
/// Submit duration above which active `RWF_NOWAIT` devices back off to cold.
pub(crate) const SLOW_SUBMIT_BACKOFF: Duration = Duration::from_millis(2);
/// Submit duration above which `RWF_NOWAIT` is latched off (e.g. a USB HDD reporting rotational=0).
pub(crate) const SLOW_SUBMIT_LATCH: Duration = Duration::from_millis(10);

/// How positioned file reads use `io_uring` workers, see [`crate::OsReactor::set_punting`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReadPunting {
    /// Try `RWF_NOWAIT` inline with per-fd and per-device hysteresis, punting misses to `io-wq`.
    #[default]
    Adaptive,
    /// Punt every positioned file read to `io-wq` (`IOSQE_ASYNC`).
    Always,
}

/// Counts of adaptive read punting outcomes on one reactor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PuntStats {
    pub nowait_hits: u64,
    pub nowait_misses: u64,
    pub nowait_partials: u64,
    pub nowait_unsupported: u64,
    pub punted_direct: u64,
}

/// Which queue push mode a file read should use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReadDispatch {
    Nowait,
    Punted,
}

/// Current execution stage of one pending file read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ReadTry {
    #[default]
    Fresh,
    Nowait,
    RetryPunted,
    RetryUnsupported,
    PartialPunted,
    Punted,
}

/// Per-file hysteresis state machine for `RWF_NOWAIT` vs `IOSQE_ASYNC`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReadPunt {
    Inline {
        misses: u8,
        miss_limit: u8,
    },
    /// One probe hit landed while punted. Require a second consecutive hit before full inline
    /// concurrency so a single lucky readahead hit does not trigger a burst of misses.
    Warming {
        probe_sent: bool,
        prev_interval: u8,
        miss_limit: u8,
    },
    Punted {
        until_probe: u8,
        interval: u8,
        miss_limit: u8,
    },
    Always,
}

impl ReadPunt {
    pub(crate) const fn inline(miss_limit: u8) -> Self {
        Self::Inline { misses: 0, miss_limit }
    }

    pub(crate) const fn punted(miss_limit: u8) -> Self {
        Self::Punted {
            until_probe: INITIAL_PROBE_INTERVAL,
            interval: INITIAL_PROBE_INTERVAL,
            miss_limit,
        }
    }

    pub(crate) const fn decide(self) -> ReadDispatch {
        match self {
            Self::Always => ReadDispatch::Punted,
            Self::Inline { .. } => ReadDispatch::Nowait,
            Self::Warming { probe_sent: false, .. } => ReadDispatch::Nowait,
            Self::Warming { probe_sent: true, .. } => ReadDispatch::Punted,
            Self::Punted { until_probe: 0, .. } => ReadDispatch::Nowait,
            Self::Punted { .. } => ReadDispatch::Punted,
        }
    }

    pub(crate) fn commit_dispatch(&mut self, dispatch: ReadDispatch) {
        match self {
            Self::Warming { probe_sent, .. } if dispatch == ReadDispatch::Nowait => {
                *probe_sent = true;
            }
            Self::Punted { until_probe, interval, .. } => match dispatch {
                ReadDispatch::Nowait => *until_probe = *interval,
                ReadDispatch::Punted => *until_probe = until_probe.saturating_sub(1),
            },
            _ => {}
        }
    }

    pub(crate) fn on_seek(&mut self) {
        if let Self::Punted { until_probe, interval, miss_limit } = self
            && *miss_limit == SEQUENTIAL_MISS_THRESHOLD
        {
            *until_probe = 0;
            *interval = INITIAL_PROBE_INTERVAL;
        }
    }

    pub(crate) fn on_hit(&mut self) {
        match *self {
            Self::Inline { miss_limit, .. } => {
                *self = Self::Inline { misses: 0, miss_limit };
            }
            Self::Warming { miss_limit, .. } => {
                *self = Self::Inline { misses: 0, miss_limit };
            }
            Self::Punted { interval, miss_limit, .. } => {
                *self = Self::Warming { probe_sent: false, prev_interval: interval, miss_limit };
            }
            Self::Always => {}
        }
    }

    pub(crate) fn on_miss(&mut self) {
        match *self {
            Self::Inline { misses, miss_limit } => {
                let next_misses = misses.saturating_add(1);
                if next_misses >= miss_limit {
                    *self = Self::Punted {
                        until_probe: INITIAL_PROBE_INTERVAL,
                        interval: INITIAL_PROBE_INTERVAL,
                        miss_limit,
                    };
                } else {
                    *self = Self::Inline { misses: next_misses, miss_limit };
                }
            }
            Self::Warming { prev_interval, miss_limit, .. } => {
                let next_interval = prev_interval.saturating_mul(2).min(MAX_PROBE_INTERVAL);
                *self = Self::Punted {
                    until_probe: next_interval,
                    interval: next_interval,
                    miss_limit,
                };
            }
            Self::Punted { interval, miss_limit, .. } => {
                let next_interval = interval.saturating_mul(2).min(MAX_PROBE_INTERVAL);
                *self = Self::Punted {
                    until_probe: next_interval,
                    interval: next_interval,
                    miss_limit,
                };
            }
            Self::Always => {}
        }
    }

    pub(crate) fn on_slow_submit(&mut self, latch: bool) {
        if latch {
            *self = Self::Always;
            return;
        }
        match *self {
            Self::Inline { miss_limit, .. } | Self::Warming { miss_limit, .. } => {
                *self = Self::Punted {
                    until_probe: MAX_PROBE_INTERVAL,
                    interval: MAX_PROBE_INTERVAL,
                    miss_limit,
                };
            }
            Self::Punted { miss_limit, .. } => {
                *self = Self::Punted {
                    until_probe: MAX_PROBE_INTERVAL,
                    interval: MAX_PROBE_INTERVAL,
                    miss_limit,
                };
            }
            Self::Always => {}
        }
    }

    pub(crate) fn on_probe_aborted(&mut self) {
        if let Self::Warming { probe_sent, .. } = self {
            *probe_sent = false;
        }
    }

    pub(crate) fn latch_always(&mut self) {
        *self = Self::Always;
    }
}

/// Cache-temperature state for `OpenMode::Random` opens on one `st_dev`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeviceTemp {
    /// First random open probes inline while concurrent opens in the same burst punt.
    Unknown { until_probe: u8, probe: Probe },
    /// Device proved resident in page cache, random opens start inline.
    Warm { cold_streak: u8 },
    /// Device is cold, random opens punt directly with periodic backoff probes.
    Cold { until_probe: u8, interval: u8, probe: Probe },
}

/// The device-level probe one open handle holds. Until its read is submitted a later open can take
/// it over, so a handle that never reads does not keep the device from being probed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Probe {
    /// Zero when no handle holds it.
    token: u64,
    /// `RWF_NOWAIT` reads of the holder in flight.
    reads: u32,
}

impl Probe {
    const NONE: Self = Self { token: 0, reads: 0 };
}

impl DeviceTemp {
    const UNKNOWN: Self = Self::Unknown { until_probe: 0, probe: Probe::NONE };

    const fn cold(interval: u8) -> Self {
        Self::Cold { until_probe: interval, interval, probe: Probe::NONE }
    }

    fn probe_mut(&mut self) -> Option<&mut Probe> {
        match self {
            Self::Unknown { probe, .. } | Self::Cold { probe, .. } => Some(probe),
            Self::Warm { .. } => None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct DeviceEntry {
    dev: u64,
    slow: bool,
    nowait: bool,
    blocks_cold: bool,
    temp: DeviceTemp,
}

impl DeviceEntry {
    const EMPTY: Self =
        Self { dev: 0, slow: false, nowait: false, blocks_cold: false, temp: DeviceTemp::UNKNOWN };
}

/// Exact `st_dev` IDs that have unsubmitted `RWF_NOWAIT` reads queued in the current ring batch.
/// Uses inline storage for up to 16 distinct devices and spills to a cold `Vec` only beyond that,
/// so unrelated devices are never falsely penalized.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PendingNowaitDevs {
    devs: [u64; MAX_DEVICES],
    len: u8,
    has_zero: bool,
    extra: Vec<u64>,
}

impl PendingNowaitDevs {
    pub(crate) fn record(&mut self, dev: u64) {
        if dev == 0 {
            self.has_zero = true;
            return;
        }
        let used = self.len as usize;
        if self.devs[..used].contains(&dev) {
            return;
        }
        if used < MAX_DEVICES {
            self.devs[used] = dev;
            self.len += 1;
        } else {
            self.record_extra(dev);
        }
    }

    #[cold]
    #[allow(clippy::disallowed_methods)]
    fn record_extra(&mut self, dev: u64) {
        if !self.extra.contains(&dev) {
            self.extra.push(dev);
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0 && !self.has_zero && self.extra.is_empty()
    }

    pub(crate) fn contains(&self, dev: u64) -> bool {
        if dev == 0 {
            return self.has_zero;
        }
        self.devs[..self.len as usize].contains(&dev) || self.extra.contains(&dev)
    }

    pub(crate) fn clear(&mut self) {
        self.len = 0;
        self.has_zero = false;
        self.extra.clear();
    }
}

/// Fixed-capacity cache of storage properties and cold-cache state keyed by `st_dev`.
pub(crate) struct DeviceCache {
    entries: [DeviceEntry; MAX_DEVICES],
    len: usize,
    evict_cursor: usize,
    next_probe_token: u64,
}

impl DeviceCache {
    pub(crate) const fn new() -> Self {
        Self {
            entries: [DeviceEntry::EMPTY; MAX_DEVICES],
            len: 0,
            evict_cursor: 0,
            next_probe_token: 1,
        }
    }

    pub(crate) fn classify(&mut self, fd: BorrowedFd<'_>, dev: u64) -> Storage {
        if dev != 0
            && let Some(entry) = self.find(dev)
        {
            return Storage {
                slow: entry.slow,
                nowait: entry.nowait,
                blocks_cold: entry.blocks_cold,
            };
        }
        let storage = disk::probe_storage(fd, dev);
        if dev != 0 {
            self.insert(dev, storage);
        }
        storage
    }

    /// Returns `(initial_punt, probe_token)` for a newly opened file (zero when no probe is owned).
    pub(crate) fn initial_punt(
        &mut self,
        dev: u64,
        nowait: bool,
        random: bool,
        policy: ReadPunting,
    ) -> (ReadPunt, u64) {
        if policy == ReadPunting::Always || !nowait {
            return (ReadPunt::Always, 0);
        }
        if !random {
            return (ReadPunt::inline(SEQUENTIAL_MISS_THRESHOLD), 0);
        }
        if dev == 0 {
            return (ReadPunt::inline(RANDOM_MISS_THRESHOLD), 0);
        }
        let used = &mut self.entries[..self.len];
        let Some(entry) = used.iter_mut().find(|entry| entry.dev == dev) else {
            return (ReadPunt::inline(RANDOM_MISS_THRESHOLD), 0);
        };
        let (until_probe, interval, probe) = match &mut entry.temp {
            DeviceTemp::Warm { .. } => return (ReadPunt::inline(RANDOM_MISS_THRESHOLD), 0),
            DeviceTemp::Unknown { until_probe, probe } => {
                (until_probe, DEVICE_INITIAL_PROBE, probe)
            }
            DeviceTemp::Cold { until_probe, interval, probe } => (until_probe, *interval, probe),
        };
        if *until_probe > 0 || probe.reads > 0 {
            *until_probe = until_probe.saturating_sub(1);
            return (ReadPunt::punted(RANDOM_MISS_THRESHOLD), 0);
        }
        let token = self.next_probe_token;
        self.next_probe_token = token.wrapping_add(1).max(1);
        *until_probe = interval;
        *probe = Probe { token, reads: 0 };
        (ReadPunt::inline(RANDOM_MISS_THRESHOLD), token)
    }

    /// Whether the probe behind `token` was taken over, or resolved cold, before its holder read.
    pub(crate) fn probe_lapsed(&self, dev: u64, token: u64) -> bool {
        self.find(dev).is_some_and(|entry| match entry.temp {
            DeviceTemp::Unknown { probe, .. } | DeviceTemp::Cold { probe, .. } => {
                probe.token != token
            }
            DeviceTemp::Warm { .. } => false,
        })
    }

    /// An `RWF_NOWAIT` read of the probe's holder was submitted, no open takes it over meanwhile.
    pub(crate) fn probe_read(&mut self, dev: u64, token: u64) {
        if let Some(probe) = self.held_probe(dev, token) {
            probe.reads = probe.reads.saturating_add(1);
        }
    }

    /// Such a read ended with neither a hit nor a miss.
    pub(crate) fn probe_aborted(&mut self, dev: u64, token: u64) {
        if let Some(probe) = self.held_probe(dev, token) {
            probe.reads = probe.reads.saturating_sub(1);
        }
    }

    /// Probe reads in flight on `dev`.
    #[cfg(test)]
    pub(crate) fn probe_reads(&self, dev: u64) -> u32 {
        self.find(dev).map_or(0, |entry| match entry.temp {
            DeviceTemp::Unknown { probe, .. } | DeviceTemp::Cold { probe, .. } => probe.reads,
            DeviceTemp::Warm { .. } => 0,
        })
    }

    fn held_probe(&mut self, dev: u64, token: u64) -> Option<&mut Probe> {
        if dev == 0 || token == 0 {
            return None;
        }
        self.find_mut(dev)?.temp.probe_mut().filter(|probe| probe.token == token)
    }

    /// Releases an unused device-level probe reservation when its owning handle closes without
    /// reading.
    pub(crate) fn release_probe(&mut self, dev: u64, token: u64) {
        if dev == 0 || token == 0 {
            return;
        }
        let Some(entry) = self.find_mut(dev) else {
            return;
        };
        match &mut entry.temp {
            DeviceTemp::Unknown { until_probe, probe }
            | DeviceTemp::Cold { until_probe, probe, .. }
                if probe.token == token =>
            {
                (*until_probe, *probe) = (0, Probe::NONE);
            }
            _ => {}
        }
    }

    pub(crate) fn on_hit(&mut self, dev: u64) {
        if dev == 0 {
            return;
        }
        if let Some(entry) = self.find_mut(dev) {
            entry.temp = DeviceTemp::Warm { cold_streak: 0 };
        }
    }

    /// A handle holding `token` missed, 0 for none. Only the holder's miss ends a probe, or a
    /// second one could start beside it.
    pub(crate) fn on_miss(&mut self, dev: u64, token: u64) {
        if dev == 0 {
            return;
        }
        let Some(entry) = self.find_mut(dev) else {
            return;
        };
        match entry.temp {
            DeviceTemp::Unknown { probe, .. } | DeviceTemp::Cold { probe, .. }
                if probe.token != 0 && probe.token != token => {}
            DeviceTemp::Unknown { .. } => {
                entry.temp = DeviceTemp::cold(DEVICE_INITIAL_PROBE);
            }
            DeviceTemp::Warm { cold_streak } => {
                let next_streak = cold_streak.saturating_add(1);
                if next_streak >= RANDOM_MISS_THRESHOLD {
                    entry.temp = DeviceTemp::cold(DEVICE_INITIAL_PROBE);
                } else {
                    entry.temp = DeviceTemp::Warm { cold_streak: next_streak };
                }
            }
            DeviceTemp::Cold { interval, probe, .. } if probe.token != 0 => {
                entry.temp = DeviceTemp::cold(interval.saturating_mul(2).min(DEVICE_MAX_PROBE));
            }
            DeviceTemp::Cold { .. } => {}
        }
    }

    pub(crate) fn on_slow_submit(&mut self, pending: &PendingNowaitDevs, latch: bool) {
        for entry in &mut self.entries[..self.len] {
            if !entry.nowait || !pending.contains(entry.dev) {
                continue;
            }
            if latch {
                entry.nowait = false;
            } else {
                entry.temp = DeviceTemp::cold(DEVICE_MAX_PROBE);
            }
        }
    }

    pub(crate) fn mark_no_nowait(&mut self, dev: u64) {
        if dev == 0 {
            return;
        }
        if let Some(entry) = self.find_mut(dev) {
            entry.nowait = false;
        }
    }

    fn find(&self, dev: u64) -> Option<&DeviceEntry> {
        self.entries[..self.len].iter().find(|entry| entry.dev == dev)
    }

    fn find_mut(&mut self, dev: u64) -> Option<&mut DeviceEntry> {
        self.entries[..self.len].iter_mut().find(|entry| entry.dev == dev)
    }

    fn insert(&mut self, dev: u64, storage: Storage) {
        let slot_index = if self.len < MAX_DEVICES {
            let index = self.len;
            self.len += 1;
            index
        } else {
            let index = self.evict_cursor;
            self.evict_cursor = (self.evict_cursor + 1) % MAX_DEVICES;
            index
        };
        self.entries[slot_index] = DeviceEntry {
            dev,
            slow: storage.slow,
            nowait: storage.nowait,
            blocks_cold: storage.blocks_cold,
            temp: DeviceTemp::UNKNOWN,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequential_punt_flips_warms_and_backs_off() {
        let mut state = ReadPunt::inline(SEQUENTIAL_MISS_THRESHOLD);
        assert_eq!(state.decide(), ReadDispatch::Nowait);
        state.on_miss();
        state.on_miss();
        assert_eq!(state.decide(), ReadDispatch::Nowait);
        state.on_miss();
        assert_eq!(
            state,
            ReadPunt::Punted {
                until_probe: INITIAL_PROBE_INTERVAL,
                interval: INITIAL_PROBE_INTERVAL,
                miss_limit: SEQUENTIAL_MISS_THRESHOLD,
            }
        );
        for _ in 0..INITIAL_PROBE_INTERVAL {
            let dispatch = state.decide();
            assert_eq!(dispatch, ReadDispatch::Punted);
            state.commit_dispatch(dispatch);
        }
        let probe = state.decide();
        assert_eq!(probe, ReadDispatch::Nowait);
        state.commit_dispatch(probe);
        // Failed probe doubles the interval.
        state.on_miss();
        assert_eq!(
            state,
            ReadPunt::Punted {
                until_probe: INITIAL_PROBE_INTERVAL * 2,
                interval: INITIAL_PROBE_INTERVAL * 2,
                miss_limit: SEQUENTIAL_MISS_THRESHOLD,
            }
        );
        // First hit enters Warming so only one verification probe goes inline.
        state.on_hit();
        assert_eq!(state.decide(), ReadDispatch::Nowait);
        state.commit_dispatch(ReadDispatch::Nowait);
        assert_eq!(state.decide(), ReadDispatch::Punted);
        // Second consecutive hit restores full inline mode.
        state.on_hit();
        assert_eq!(state, ReadPunt::Inline { misses: 0, miss_limit: SEQUENTIAL_MISS_THRESHOLD });
    }

    #[test]
    fn warming_miss_returns_to_punted_with_doubled_backoff() {
        let mut state = ReadPunt::Warming {
            probe_sent: true,
            prev_interval: 8,
            miss_limit: SEQUENTIAL_MISS_THRESHOLD,
        };
        state.on_miss();
        assert_eq!(
            state,
            ReadPunt::Punted {
                until_probe: 16,
                interval: 16,
                miss_limit: SEQUENTIAL_MISS_THRESHOLD,
            }
        );
    }

    #[test]
    fn seek_resets_probe_for_sequential_files_only() {
        let mut seq = ReadPunt::Punted {
            until_probe: 20,
            interval: 32,
            miss_limit: SEQUENTIAL_MISS_THRESHOLD,
        };
        seq.on_seek();
        assert_eq!(seq.decide(), ReadDispatch::Nowait);
        let mut rand =
            ReadPunt::Punted { until_probe: 20, interval: 32, miss_limit: RANDOM_MISS_THRESHOLD };
        rand.on_seek();
        assert_eq!(rand.decide(), ReadDispatch::Punted);
    }

    #[test]
    fn device_cache_gates_wave_one_and_recovers_on_hit() {
        let mut cache = DeviceCache::new();
        cache.insert(42, Storage { slow: false, nowait: true, blocks_cold: false });
        // First random open probes inline, wave-1 siblings punt until probe lands.
        let (punt, token) = cache.initial_punt(42, true, true, ReadPunting::Adaptive);
        assert!(matches!(punt, ReadPunt::Inline { .. }) && token != 0);
        assert!(matches!(
            cache.initial_punt(42, true, true, ReadPunting::Adaptive),
            (ReadPunt::Punted { .. }, 0)
        ));
        // Miss puts device into Cold for DEVICE_INITIAL_PROBE opens.
        cache.on_miss(42, token);
        for _ in 0..DEVICE_INITIAL_PROBE {
            assert!(matches!(
                cache.initial_punt(42, true, true, ReadPunting::Adaptive),
                (ReadPunt::Punted { .. }, 0)
            ));
        }
        // Next open probes inline.
        let (punt, cold_token) = cache.initial_punt(42, true, true, ReadPunting::Adaptive);
        assert!(matches!(punt, ReadPunt::Inline { .. }) && cold_token != 0 && cold_token != token);
        // Probe hit immediately flips device to Warm so all later opens start inline.
        cache.on_hit(42);
        assert!(matches!(
            cache.initial_punt(42, true, true, ReadPunting::Adaptive),
            (ReadPunt::Inline { .. }, 0)
        ));
        assert!(matches!(
            cache.initial_punt(42, true, true, ReadPunting::Adaptive),
            (ReadPunt::Inline { .. }, 0)
        ));
    }

    #[test]
    fn aborted_probes_and_unused_opens_do_not_strand_state() {
        let mut warming = ReadPunt::Warming {
            probe_sent: true,
            prev_interval: 8,
            miss_limit: SEQUENTIAL_MISS_THRESHOLD,
        };
        assert_eq!(warming.decide(), ReadDispatch::Punted);
        warming.on_probe_aborted();
        assert_eq!(warming.decide(), ReadDispatch::Nowait);

        let mut cache = DeviceCache::new();
        cache.insert(99, Storage { slow: false, nowait: true, blocks_cold: false });
        let (punt, first_token) = cache.initial_punt(99, true, true, ReadPunting::Adaptive);
        assert!(matches!(punt, ReadPunt::Inline { .. }) && first_token != 0);
        assert!(matches!(
            cache.initial_punt(99, true, true, ReadPunting::Adaptive),
            (ReadPunt::Punted { .. }, 0)
        ));
        // Unused probe handle closes without reading: next open immediately reclaims the probe.
        cache.release_probe(99, first_token);
        let (punt, second_token) = cache.initial_punt(99, true, true, ReadPunting::Adaptive);
        assert!(matches!(punt, ReadPunt::Inline { .. }) && second_token != 0);
        // Closing with an old stale token never cancels the newer probe.
        cache.release_probe(99, first_token);
        assert!(matches!(
            cache.initial_punt(99, true, true, ReadPunting::Adaptive),
            (ReadPunt::Punted { .. }, 0)
        ));
    }

    #[test]
    fn slow_submit_guard_penalizes_only_recorded_devices_even_after_eviction() {
        let mut cache = DeviceCache::new();
        cache.insert(7, Storage { slow: false, nowait: true, blocks_cold: false });
        cache.insert(8, Storage { slow: false, nowait: true, blocks_cold: false });
        let mut pending = PendingNowaitDevs::default();
        pending.record(7);
        // Evict device 7 by filling and wrapping the 16-slot cache with new device IDs.
        for dev in 100..116u64 {
            cache.insert(dev, Storage { slow: false, nowait: true, blocks_cold: false });
        }
        assert!(cache.find(7).is_none());
        // Device 114 now occupies slot 0 where device 7 lived; it must not be blamed.
        cache.on_slow_submit(&pending, true);
        for dev in 100..116u64 {
            assert!(cache.find(dev).is_some_and(|entry| entry.nowait), "dev {dev} wrongly blamed");
        }
        // An open handle on evicted device 7 is still matched, while device 0 and 8 are not.
        assert!(pending.contains(7));
        assert!(!pending.contains(0));
        assert!(!pending.contains(8));

        // Recording more than MAX_DEVICES distinct devices stays exact and never blames others.
        pending.clear();
        for dev in 1..=24u64 {
            pending.record(dev);
        }
        for dev in 1..=24u64 {
            assert!(pending.contains(dev), "recorded dev {dev} missing");
        }
        assert!(!pending.contains(0));
        assert!(!pending.contains(25));
        assert!(!pending.contains(999));
    }

    #[test]
    fn cold_device_never_grants_second_probe_while_probe_in_flight() {
        let mut cache = DeviceCache::new();
        cache.insert(55, Storage { slow: false, nowait: true, blocks_cold: false });
        let (punt, init_token) = cache.initial_punt(55, true, true, ReadPunting::Adaptive);
        assert!(matches!(punt, ReadPunt::Inline { .. }) && init_token != 0);
        cache.on_miss(55, init_token);
        for _ in 0..DEVICE_INITIAL_PROBE {
            assert!(matches!(
                cache.initial_punt(55, true, true, ReadPunting::Adaptive),
                (ReadPunt::Punted { .. }, 0)
            ));
        }
        // First cold probe is granted.
        let (punt, cold_token) = cache.initial_punt(55, true, true, ReadPunting::Adaptive);
        assert!(matches!(punt, ReadPunt::Inline { .. }) && cold_token != 0);
        cache.probe_read(55, cold_token);
        // Even after another full interval of opens while that probe is still in flight,
        // no second handle receives a concurrent device probe.
        for _ in 0..(DEVICE_INITIAL_PROBE + 2) {
            assert!(matches!(
                cache.initial_punt(55, true, true, ReadPunting::Adaptive),
                (ReadPunt::Punted { .. }, 0)
            ));
        }
        // A stale earlier token cannot release the active cold probe.
        cache.release_probe(55, init_token);
        assert!(matches!(
            cache.initial_punt(55, true, true, ReadPunting::Adaptive),
            (ReadPunt::Punted { .. }, 0)
        ));
        // Releasing the active cold probe token lets the next open probe immediately.
        cache.release_probe(55, cold_token);
        let (punt, next_token) = cache.initial_punt(55, true, true, ReadPunting::Adaptive);
        assert!(matches!(punt, ReadPunt::Inline { .. }) && next_token != 0);
    }

    #[test]
    fn a_probe_holder_that_never_reads_gives_way_after_an_interval() {
        for cold in [false, true] {
            let mut cache = DeviceCache::new();
            cache.insert(7, Storage { slow: false, nowait: true, blocks_cold: false });
            if cold {
                cache.on_miss(7, 0);
                for _ in 0..DEVICE_INITIAL_PROBE {
                    cache.initial_punt(7, true, true, ReadPunting::Adaptive);
                }
            }
            let mut open = || cache.initial_punt(7, true, true, ReadPunting::Adaptive);
            let (_, idle) = open();
            assert_ne!(idle, 0, "cold {cold}");
            for _ in 0..DEVICE_INITIAL_PROBE {
                assert!(matches!(open(), (ReadPunt::Punted { .. }, 0)), "cold {cold}");
            }
            let (punt, next) = open();
            assert!(matches!(punt, ReadPunt::Inline { .. }) && next != 0 && next != idle);
            assert!(cache.probe_lapsed(7, idle) && !cache.probe_lapsed(7, next));
            // Neither the old holder's read nor its close touches the new probe.
            cache.probe_read(7, idle);
            cache.release_probe(7, idle);
            assert!(!cache.probe_lapsed(7, next), "cold {cold}");
            cache.on_hit(7);
            assert!(!cache.probe_lapsed(7, idle), "a warm device reads inline whoever asks");
        }
    }

    #[test]
    fn only_the_holder_of_a_probe_ends_it_by_a_miss() {
        for cold in [false, true] {
            let mut cache = DeviceCache::new();
            cache.insert(7, Storage { slow: false, nowait: true, blocks_cold: false });
            if cold {
                cache.on_miss(7, 0);
                for _ in 0..DEVICE_INITIAL_PROBE {
                    cache.initial_punt(7, true, true, ReadPunting::Adaptive);
                }
            }
            let (_, holder) = cache.initial_punt(7, true, true, ReadPunting::Adaptive);
            assert_ne!(holder, 0, "cold {cold}");
            cache.probe_read(7, holder);
            for sibling in [0, holder + 1] {
                cache.on_miss(7, sibling);
                assert_eq!(cache.probe_reads(7), 1, "cold {cold}, its read still flies");
                assert!(!cache.probe_lapsed(7, holder), "cold {cold}");
            }
            for _ in 0..2 * DEVICE_INITIAL_PROBE {
                assert_eq!(cache.initial_punt(7, true, true, ReadPunting::Adaptive).1, 0);
            }
            cache.on_miss(7, holder);
            assert!(cache.probe_lapsed(7, holder), "cold {cold}, its own miss ends it");
            // A cold device backs off once, not once per sibling.
            let wait = if cold { 2 * DEVICE_INITIAL_PROBE } else { DEVICE_INITIAL_PROBE };
            for _ in 0..wait {
                assert_eq!(cache.initial_punt(7, true, true, ReadPunting::Adaptive).1, 0);
            }
            assert_ne!(cache.initial_punt(7, true, true, ReadPunting::Adaptive).1, 0);
        }
    }

    #[test]
    fn an_aborted_probe_read_can_be_taken_over_once_no_other_flies() {
        let mut cache = DeviceCache::new();
        cache.insert(7, Storage { slow: false, nowait: true, blocks_cold: false });
        let (_, holder) = cache.initial_punt(7, true, true, ReadPunting::Adaptive);
        cache.probe_read(7, holder);
        cache.probe_read(7, holder);
        cache.probe_aborted(7, holder);
        for _ in 0..2 * DEVICE_INITIAL_PROBE {
            assert_eq!(cache.initial_punt(7, true, true, ReadPunting::Adaptive).1, 0);
        }
        cache.probe_aborted(7, holder);
        assert_ne!(cache.initial_punt(7, true, true, ReadPunting::Adaptive).1, 0);
    }
}
