//! `playbackbuffer`, bidirectional coded-packet ring buffer with slab arena storage.
//! Retains configurable backward history (aligned to keyframes) and forward read-ahead
//! so short backward/forward seeks execute from RAM without touching the source or demuxer.
//!
//! Note on backward/forward split. History is split at `read_idx` (emission cursor), so packets
//! already emitted into downstream rings/decoders count toward `back_bytes` and `kept_*` keys.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use profluens_core::batch::Inputs;
use profluens_core::buffer::{Buffer, BufferFlags};
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::format::OfferDesc;
use profluens_core::id::{FormatId, SinkPad, SrcPad};
use profluens_core::time::Timestamp;

pub(crate) const DEFAULT_BACK_NS: u64 = 15 * 1_000_000_000;
pub(crate) const DEFAULT_BACK_BYTES: usize = 32 << 20;
pub(crate) const DEFAULT_AHEAD_NS: u64 = 15 * 1_000_000_000;
pub(crate) const DEFAULT_AHEAD_BYTES: usize = 32 << 20;
const SLAB_BYTES: usize = 1 << 20;
const MAX_FREE_SLABS: usize = 16;
const MAX_FREE_OVERSIZED: usize = 4;
const EMIT_BATCH_LIMIT: usize = 32;

static OFFERS: [OfferDesc; 1] = [OfferDesc::wildcard()];
static SINKS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &OFFERS }];
static SRCS: [PadDesc; 1] = [PadDesc { name: "src", offers: &OFFERS }];

// Cold registry descriptor.
#[allow(clippy::disallowed_methods)]
pub static DESC: ElementDesc = ElementDesc {
    name: "playbackbuffer",
    sinks: &SINKS,
    srcs: &SRCS,
    props: &[],
    sched: SchedHint::Active,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: Some(|| Box::new(PlaybackBuffer::new(PlaybackBufferConfig::default()).0)),
    io: false,
    couplings: &[],
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaybackBufferConfig {
    /// Pts span kept behind the read cursor, trimmed at keyframes. 0 sets no time limit.
    pub max_back_ns: u64,
    /// Bytes kept behind the read cursor, payload plus per packet and header bookkeeping.
    /// 0 keeps nothing behind the cursor, so no local rewind is possible.
    pub max_back_bytes: usize,
    /// Pts span read ahead of the cursor. 0 sets no time limit.
    pub max_ahead_ns: u64,
    /// Bytes held ahead of the read cursor, counted as for `max_back_bytes`. Input is always
    /// admitted while nothing is ahead, so 0 passes one packet at a time.
    pub max_ahead_bytes: usize,
    /// Set true for audio/subtitle streams where every packet is independently decodable.
    pub all_keyframes: bool,
    /// Extra preroll subtracted from `cut_pts` on local seeks (for Opus/AAC/MP3 overlap).
    pub preroll_ns: u64,
}

impl Default for PlaybackBufferConfig {
    fn default() -> Self {
        Self {
            max_back_ns: DEFAULT_BACK_NS,
            max_back_bytes: DEFAULT_BACK_BYTES,
            max_ahead_ns: DEFAULT_AHEAD_NS,
            max_ahead_bytes: DEFAULT_AHEAD_BYTES,
            all_keyframes: false,
            preroll_ns: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BufferSnapshot {
    pub kept_first_pts: Timestamp,
    pub read_pts: Timestamp,
    pub buffered_end_pts: Timestamp,
    pub back_bytes: usize,
    pub ahead_bytes: usize,
    pub back_ns: u64,
    pub ahead_ns: u64,
    pub key_spacing_ns: u64,
    pub eos: bool,
    /// True once EOS has passed every retained packet and the element group can end.
    pub ended: bool,
    /// True when forward read-ahead reached its byte or time limit.
    pub ahead_full: bool,
}

impl Default for BufferSnapshot {
    fn default() -> Self {
        Self::EMPTY
    }
}

impl BufferSnapshot {
    pub const EMPTY: Self = Self {
        kept_first_pts: Timestamp::NONE,
        read_pts: Timestamp::NONE,
        buffered_end_pts: Timestamp::NONE,
        back_bytes: 0,
        ahead_bytes: 0,
        back_ns: 0,
        ahead_ns: 0,
        key_spacing_ns: 0,
        eos: false,
        ended: false,
        ahead_full: false,
    };
}

/// Keyframe neighborhood around a seek target inside `PlaybackBuffer`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BufferKeys {
    pub snapshot: BufferSnapshot,
    /// Latest retained backward keyframe at or before target.
    pub kept_by_pts: Timestamp,
    /// Earliest retained backward keyframe strictly after target.
    pub kept_past_pts: Timestamp,
    /// Latest forward keyframe at or before target.
    pub ahead_by_pts: Timestamp,
    /// Earliest forward keyframe strictly after target.
    pub ahead_past_pts: Timestamp,
    /// Whether buffered forward packets reach or pass target.
    pub ahead_reached: bool,
}

impl Default for BufferKeys {
    fn default() -> Self {
        Self {
            snapshot: BufferSnapshot::EMPTY,
            kept_by_pts: Timestamp::NONE,
            kept_past_pts: Timestamp::NONE,
            ahead_by_pts: Timestamp::NONE,
            ahead_past_pts: Timestamp::NONE,
            ahead_reached: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct KeyEntry {
    pkt_seq: u64,
    pts: Timestamp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LocalSeekReq {
    cut_pts: Timestamp,
    land_pts: Timestamp,
    expected_to_time: Timestamp,
    seq: u64,
}

struct SharedIndex {
    snapshot: BufferSnapshot,
    keys: VecDeque<KeyEntry>,
    read_pkt_seq: u64,
    pending_seek: Option<LocalSeekReq>,
    next_seek_seq: u64,
}

struct BufferShared {
    index: Mutex<SharedIndex>,
    has_pending_seek: AtomicBool,
    applied_seek_packed: AtomicU64,
    #[cfg(test)]
    header_count: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    packet_count: std::sync::atomic::AtomicUsize,
}

fn pack_applied(seq: u64, applied: bool) -> u64 {
    (seq << 1) | u64::from(applied)
}

fn unpack_applied(packed: u64) -> (u64, bool) {
    (packed >> 1, (packed & 1) != 0)
}

/// Thread-safe handle to query retained history/keyframes and trigger zero-IO local seeks.
#[derive(Clone)]
pub struct PlaybackBufferHandle {
    shared: Arc<BufferShared>,
}

impl PlaybackBufferHandle {
    // Cold constructor.
    #[allow(clippy::disallowed_methods)]
    fn new() -> Self {
        Self {
            shared: Arc::new(BufferShared {
                index: Mutex::new(SharedIndex {
                    snapshot: BufferSnapshot::EMPTY,
                    keys: VecDeque::new(),
                    read_pkt_seq: 0,
                    pending_seek: None,
                    next_seek_seq: 1,
                }),
                has_pending_seek: AtomicBool::new(false),
                applied_seek_packed: AtomicU64::new(0),
                #[cfg(test)]
                header_count: std::sync::atomic::AtomicUsize::new(0),
                #[cfg(test)]
                packet_count: std::sync::atomic::AtomicUsize::new(0),
            }),
        }
    }

    pub fn snapshot(&self) -> BufferSnapshot {
        self.shared.index.lock().unwrap_or_else(|err| err.into_inner()).snapshot
    }

    pub fn query_keys(&self, target: Timestamp) -> BufferKeys {
        let guard = self.shared.index.lock().unwrap_or_else(|err| err.into_inner());
        let snapshot = guard.snapshot;
        let mut out = BufferKeys { snapshot, ..BufferKeys::default() };
        if target.is_none() {
            return out;
        }
        out.ahead_reached =
            snapshot.buffered_end_pts.is_some() && snapshot.buffered_end_pts >= target;
        let split_seq = guard.read_pkt_seq;
        for entry in &guard.keys {
            if entry.pts.is_none() {
                continue;
            }
            if entry.pkt_seq < split_seq {
                if entry.pts <= target {
                    if out.kept_by_pts.is_none() || entry.pts > out.kept_by_pts {
                        out.kept_by_pts = entry.pts;
                    }
                } else if out.kept_past_pts.is_none() || entry.pts < out.kept_past_pts {
                    out.kept_past_pts = entry.pts;
                }
            } else if entry.pts <= target {
                if out.ahead_by_pts.is_none() || entry.pts > out.ahead_by_pts {
                    out.ahead_by_pts = entry.pts;
                }
            } else if out.ahead_past_pts.is_none() || entry.pts < out.ahead_past_pts {
                out.ahead_past_pts = entry.pts;
            }
        }
        out
    }

    /// Requests an in-buffer rewind or jump to `cut_pts` (presenting from `land_pts`).
    /// Applied atomically when `Event::SkippedTo { to_time: land_pts }` arrives.
    #[cfg(test)]
    pub(crate) fn request_local_seek(&self, cut_pts: Timestamp, land_pts: Timestamp) -> u64 {
        self.request_local_seek_for(cut_pts, land_pts, land_pts)
    }

    /// Arms an in-buffer rewind or jump to `cut_pts`, presenting from `land_pts`, and returns its
    /// sequence number. It applies only when `Event::SkippedTo` arrives with `expected_to_time`.
    /// Arm it, then call `Control::branch_flush_scope` with the same `to_time`, and call
    /// `cancel_pending_seek` when that call fails.
    pub fn request_local_seek_for(
        &self,
        cut_pts: Timestamp,
        land_pts: Timestamp,
        expected_to_time: Timestamp,
    ) -> u64 {
        let mut guard = self.shared.index.lock().unwrap_or_else(|err| err.into_inner());
        let seq = guard.next_seek_seq;
        guard.next_seek_seq = seq.saturating_add(1);
        guard.pending_seek = Some(LocalSeekReq { cut_pts, land_pts, expected_to_time, seq });
        self.shared.has_pending_seek.store(true, Ordering::Release);
        seq
    }

    /// Disarms any pending local seek (used when `branch_flush` fails before dispatch).
    pub fn cancel_pending_seek(&self) {
        if !self.shared.has_pending_seek.load(Ordering::Acquire) {
            return;
        }
        let mut guard = self.shared.index.lock().unwrap_or_else(|err| err.into_inner());
        guard.pending_seek = None;
        self.shared.has_pending_seek.store(false, Ordering::Release);
    }

    pub fn has_pending_seek(&self) -> bool {
        self.shared.has_pending_seek.load(Ordering::Acquire)
    }

    pub fn applied_local_seek(&self) -> u64 {
        unpack_applied(self.shared.applied_seek_packed.load(Ordering::Acquire)).0
    }

    #[cfg(test)]
    pub(crate) fn applied_local_seek_status(&self) -> (u64, bool) {
        unpack_applied(self.shared.applied_seek_packed.load(Ordering::Acquire))
    }

    fn record_applied(&self, seq: u64, applied: bool) {
        self.shared.applied_seek_packed.store(pack_applied(seq, applied), Ordering::Release);
    }

    fn take_pending_seek(&self) -> Option<LocalSeekReq> {
        if !self.shared.has_pending_seek.load(Ordering::Acquire) {
            return None;
        }
        let mut guard = self.shared.index.lock().unwrap_or_else(|err| err.into_inner());
        self.shared.has_pending_seek.store(false, Ordering::Release);
        guard.pending_seek.take()
    }

    fn take_pending_seek_matching(&self, to_time: Timestamp) -> Option<LocalSeekReq> {
        if !self.shared.has_pending_seek.load(Ordering::Acquire) {
            return None;
        }
        let mut guard = self.shared.index.lock().unwrap_or_else(|err| err.into_inner());
        let matches = guard.pending_seek.is_some_and(|req| req.expected_to_time == to_time);
        if !matches {
            return None;
        }
        self.shared.has_pending_seek.store(false, Ordering::Release);
        guard.pending_seek.take()
    }

    fn publish_delta(
        &self,
        snapshot: BufferSnapshot,
        read_pkt_seq: u64,
        cleared: bool,
        evicted_before_seq: u64,
        added_keys: &mut Vec<KeyEntry>,
    ) {
        let mut guard = self.shared.index.lock().unwrap_or_else(|err| err.into_inner());
        guard.snapshot = snapshot;
        guard.read_pkt_seq = read_pkt_seq;
        if cleared {
            guard.keys.clear();
        } else {
            while guard.keys.front().is_some_and(|entry| entry.pkt_seq < evicted_before_seq) {
                guard.keys.pop_front();
            }
        }
        for entry in added_keys.drain(..) {
            guard.keys.push_back(entry);
        }
    }
}

struct Slab {
    id: u64,
    bytes: Vec<u8>,
    used: usize,
    live_packets: usize,
    oversized: bool,
}

/// Slab-backed byte arena for compressed packet payloads.
/// Reuses fixed-size slabs and oversized buffers in steady state with O(1) slab lookup.
struct SlabArena {
    slabs: VecDeque<Slab>,
    free_slabs: Vec<Vec<u8>>,
    free_oversized: Vec<Vec<u8>>,
    next_id: u64,
}

impl SlabArena {
    // Cold setup.
    #[allow(clippy::disallowed_methods)]
    fn new() -> Self {
        Self {
            slabs: VecDeque::new(),
            free_slabs: Vec::new(),
            free_oversized: Vec::new(),
            next_id: 1,
        }
    }

    fn take_oversized(&mut self, min_len: usize) -> Vec<u8> {
        if let Some(pos) = self
            .free_oversized
            .iter()
            .position(|buf| buf.len() >= min_len && buf.len() <= min_len.saturating_mul(2))
        {
            return self.free_oversized.swap_remove(pos);
        }
        #[allow(clippy::disallowed_methods)]
        {
            vec![0u8; min_len]
        }
    }

    fn recycle(&mut self, slab: Slab) {
        if slab.oversized {
            if self.free_oversized.len() < MAX_FREE_OVERSIZED {
                self.free_oversized.push(slab.bytes);
            }
        } else if self.free_slabs.len() < MAX_FREE_SLABS {
            self.free_slabs.push(slab.bytes);
        }
    }

    // Grows bounded up to configured back+ahead memory cap, then recycles free slabs.
    #[allow(clippy::disallowed_methods)]
    fn store(&mut self, data: &[u8]) -> (u64, usize, usize) {
        let len = data.len();
        if len == 0 {
            return (0, 0, 0);
        }
        let fits_back = self
            .slabs
            .back()
            .is_some_and(|slab| !slab.oversized && slab.used + len <= slab.bytes.len());
        if !fits_back {
            let oversized = len > SLAB_BYTES;
            let bytes = if oversized {
                self.take_oversized(len)
            } else {
                self.free_slabs.pop().unwrap_or_else(|| vec![0u8; SLAB_BYTES])
            };
            let id = self.next_id;
            self.next_id = self.next_id.wrapping_add(1);
            if self.next_id == 0 {
                self.next_id = 1;
            }
            self.slabs.push_back(Slab { id, bytes, used: 0, live_packets: 0, oversized });
        }
        let Some(slab) = self.slabs.back_mut() else {
            return (0, 0, 0);
        };
        let offset = slab.used;
        slab.bytes[offset..offset + len].copy_from_slice(data);
        slab.used += len;
        slab.live_packets += 1;
        (slab.id, offset, len)
    }

    fn find_index(&self, slab_id: u64) -> Option<usize> {
        let front = self.slabs.front()?;
        let delta = slab_id.wrapping_sub(front.id) as usize;
        if let Some(candidate) = self.slabs.get(delta)
            && candidate.id == slab_id
        {
            return Some(delta);
        }
        self.slabs.iter().position(|entry| entry.id == slab_id)
    }

    fn slice(&self, slab_id: u64, offset: usize, len: usize) -> Option<&[u8]> {
        if len == 0 {
            return Some(&[]);
        }
        if slab_id == 0 {
            return None;
        }
        let idx = self.find_index(slab_id)?;
        self.slabs.get(idx)?.bytes.get(offset..offset + len)
    }

    fn release_packet(&mut self, slab_id: u64) {
        if slab_id == 0 {
            return;
        }
        if let Some(pos) = self.find_index(slab_id) {
            self.slabs[pos].live_packets = self.slabs[pos].live_packets.saturating_sub(1);
            while self.slabs.front().is_some_and(|front| front.live_packets == 0) {
                if let Some(removed) = self.slabs.pop_front() {
                    self.recycle(removed);
                }
            }
            // Handle non-front removal if ever released out of FIFO order.
            if pos > 0
                && pos < self.slabs.len()
                && self.slabs[pos].live_packets == 0
                && let Some(removed) = self.slabs.remove(pos)
            {
                self.recycle(removed);
            }
        }
    }

    fn clear(&mut self) {
        while let Some(removed) = self.slabs.pop_front() {
            self.recycle(removed);
        }
    }
}

#[derive(Clone, Copy)]
struct PacketMeta {
    seq: u64,
    slab_id: u64,
    offset: usize,
    len: usize,
    pts: Timestamp,
    dts: Timestamp,
    duration: Timestamp,
    flags: BufferFlags,
    format: FormatId,
    is_key: bool,
}

struct PinnedHeader {
    at_seq: u64,
    bytes: Vec<u8>,
    format: FormatId,
}

fn packet_cost(pkt: &PacketMeta) -> usize {
    let key_cost = if pkt.is_key && pkt.pts.is_some() { size_of::<KeyEntry>() } else { 0 };
    pkt.len + size_of::<PacketMeta>() + key_cost
}

fn header_cost(header: &PinnedHeader) -> usize {
    header.bytes.len() + size_of::<PinnedHeader>()
}

/// Coded packet ring with backward history and read-ahead.
///
/// Events are not stored. `FormatChange`, `Gap`, `Segment`, `Tags` and `Patch` are forwarded when
/// they arrive, ahead of packets the buffer still holds. After a local rewind the replayed packets
/// go out under the last announced format.
pub struct PlaybackBuffer {
    config: PlaybackBufferConfig,
    handle: PlaybackBufferHandle,
    arena: SlabArena,
    packets: VecDeque<PacketMeta>,
    next_pkt_seq: u64,
    pending_keys: Vec<KeyEntry>,
    index_cleared: bool,
    read_idx: usize,
    back_bytes: usize,
    ahead_bytes: usize,
    headers: Vec<PinnedHeader>,
    next_header_idx: usize,
    reemit_header_idx: Option<usize>,
    last_key_pts: Timestamp,
    key_spacing_ns: u64,
    local_land_pts: Timestamp,
    need_discont: bool,
    eos_seen: bool,
    ended: bool,
}

impl PlaybackBuffer {
    pub const IN: SinkPad = SinkPad(0);
    pub const OUT: SrcPad = SrcPad(0);

    // Cold constructor.
    #[allow(clippy::disallowed_methods)]
    pub fn new(config: PlaybackBufferConfig) -> (Self, PlaybackBufferHandle) {
        let handle = PlaybackBufferHandle::new();
        let elem = Self {
            config,
            handle: handle.clone(),
            arena: SlabArena::new(),
            packets: VecDeque::new(),
            next_pkt_seq: 1,
            pending_keys: Vec::with_capacity(64),
            index_cleared: false,
            read_idx: 0,
            back_bytes: 0,
            ahead_bytes: 0,
            headers: Vec::new(),
            next_header_idx: 0,
            reemit_header_idx: None,
            last_key_pts: Timestamp::NONE,
            key_spacing_ns: 0,
            local_land_pts: Timestamp::NONE,
            need_discont: false,
            eos_seen: false,
            ended: false,
        };
        (elem, handle)
    }

    fn ahead_full(&self) -> bool {
        let nothing_ahead =
            self.read_idx >= self.packets.len() && self.next_header_idx >= self.headers.len();
        if nothing_ahead {
            return false;
        }
        if self.ahead_bytes >= self.config.max_ahead_bytes {
            return true;
        }
        let span = self.ahead_span_ns();
        self.config.max_ahead_ns > 0 && span >= self.config.max_ahead_ns
    }

    fn ahead_span_ns(&self) -> u64 {
        let first = self.packets.get(self.read_idx).map_or(Timestamp::NONE, |pkt| pkt.pts);
        let last = self.packets.back().map_or(Timestamp::NONE, |pkt| pkt.pts);
        if first.is_some() && last.is_some() && last >= first {
            last.saturating_sub(first).nanos().unwrap_or(0)
        } else {
            0
        }
    }

    fn back_span_ns(&self) -> u64 {
        if self.read_idx == 0 {
            return 0;
        }
        let first = self.packets.front().map_or(Timestamp::NONE, |pkt| pkt.pts);
        let cursor = self
            .packets
            .get(self.read_idx.saturating_sub(1))
            .map_or(Timestamp::NONE, |pkt| pkt.pts);
        if first.is_some() && cursor.is_some() && cursor >= first {
            cursor.saturating_sub(first).nanos().unwrap_or(0)
        } else {
            0
        }
    }

    fn ingest(&mut self, buf: Buffer) {
        // Codec headers are pinned by stream sequence and never enter the seekable packet ring.
        if buf.flags.contains(BufferFlags::HEADER) {
            #[allow(clippy::disallowed_methods)]
            {
                let header = PinnedHeader {
                    at_seq: self.next_pkt_seq,
                    bytes: buf.memory.data().to_vec(),
                    format: buf.format,
                };
                self.ahead_bytes = self.ahead_bytes.saturating_add(header_cost(&header));
                self.headers.push(header);
            }
            #[cfg(test)]
            self.handle.shared.header_count.store(self.headers.len(), Ordering::Release);
            self.prune_headers();
            return;
        }
        let is_key = self.config.all_keyframes || buf.flags.contains(BufferFlags::KEYFRAME);
        if is_key && buf.pts.is_some() {
            if self.last_key_pts.is_some() && buf.pts > self.last_key_pts {
                let delta = buf.pts.saturating_sub(self.last_key_pts).nanos().unwrap_or(0);
                self.key_spacing_ns = if self.key_spacing_ns > 0 {
                    self.key_spacing_ns - self.key_spacing_ns / 4 + delta / 4
                } else {
                    delta
                };
            }
            self.last_key_pts = buf.pts;
        }

        let seq = self.next_pkt_seq;
        self.next_pkt_seq = seq.saturating_add(1);
        let (slab_id, offset, len) = self.arena.store(buf.memory.data());
        if is_key && buf.pts.is_some() {
            self.pending_keys.push(KeyEntry { pkt_seq: seq, pts: buf.pts });
        }
        let meta = PacketMeta {
            seq,
            slab_id,
            offset,
            len,
            pts: buf.pts,
            dts: buf.dts,
            duration: buf.duration,
            flags: buf.flags,
            format: buf.format,
            is_key,
        };
        self.ahead_bytes = self.ahead_bytes.saturating_add(packet_cost(&meta));
        self.packets.push_back(meta);
    }

    fn evict_backward(&mut self) {
        while self.read_idx > 0 {
            let over_bytes = self.back_bytes > self.config.max_back_bytes;
            let over_time =
                self.config.max_back_ns > 0 && self.back_span_ns() > self.config.max_back_ns;
            if !over_bytes && !over_time {
                break;
            }
            // Prefer keeping the retained backward window starting on a keyframe.
            let next_key = if self.config.all_keyframes {
                Some(1)
            } else {
                (1..self.read_idx).find(|&idx| self.packets[idx].is_key)
            };
            let drop_count = match next_key {
                Some(key_idx) => key_idx,
                None if over_bytes => 1,
                None => break,
            };
            for _ in 0..drop_count {
                if let Some(evicted) = self.packets.pop_front() {
                    self.back_bytes = self.back_bytes.saturating_sub(packet_cost(&evicted));
                    self.read_idx = self.read_idx.saturating_sub(1);
                    self.arena.release_packet(evicted.slab_id);
                }
            }
            self.prune_headers();
        }
        self.prune_headers();
    }

    fn prune_headers(&mut self) {
        let removable = match self.packets.front().map(|pkt| pkt.seq) {
            Some(front_seq) => {
                // Keep the last header at or before front_seq and never drop un-emitted headers
                // (B-N5).
                let at_or_before = self.headers.partition_point(|hdr| hdr.at_seq <= front_seq);
                at_or_before.saturating_sub(1).min(self.next_header_idx)
            }
            None => self.next_header_idx.saturating_sub(1),
        };
        if removable > 0 {
            for header in self.headers.drain(0..removable) {
                self.back_bytes = self.back_bytes.saturating_sub(header_cost(&header));
            }
            self.next_header_idx -= removable;
            self.reemit_header_idx =
                self.reemit_header_idx.map(|idx| idx.saturating_sub(removable));
        }
        #[cfg(test)]
        self.handle.shared.header_count.store(self.headers.len(), Ordering::Release);
    }

    fn apply_local_seek(&mut self, req: LocalSeekReq) {
        let effective_cut = if self.config.preroll_ns > 0 && req.cut_pts.is_some() {
            req.cut_pts.saturating_sub(Timestamp::from_nanos(self.config.preroll_ns))
        } else {
            req.cut_pts
        };
        let mut chosen_idx = None;
        for (pkt_idx, pkt) in self.packets.iter().enumerate() {
            if pkt.is_key && pkt.pts.is_some() && pkt.pts <= effective_cut {
                chosen_idx = Some(pkt_idx);
            }
        }
        let target_idx = chosen_idx.or_else(|| {
            self.packets
                .iter()
                .position(|pkt| pkt.is_key && pkt.pts.is_some() && pkt.pts >= effective_cut)
        });
        let applied = if let Some(idx) = target_idx {
            self.read_idx = idx;
            self.local_land_pts = req.land_pts;
            self.need_discont = true;
            let target_seq = self.packets[idx].seq;
            let after = self.headers.partition_point(|hdr| hdr.at_seq <= target_seq);
            self.reemit_header_idx = after.checked_sub(1);
            self.next_header_idx = after;
            self.recompute_byte_counts();
            self.ended = false;
            true
        } else {
            false
        };
        self.handle.record_applied(req.seq, applied);
    }

    fn recompute_byte_counts(&mut self) {
        let mut back = 0usize;
        let mut ahead = 0usize;
        for (idx, pkt) in self.packets.iter().enumerate() {
            if idx < self.read_idx {
                back = back.saturating_add(packet_cost(pkt));
            } else {
                ahead = ahead.saturating_add(packet_cost(pkt));
            }
        }
        for (idx, header) in self.headers.iter().enumerate() {
            if idx < self.next_header_idx {
                back = back.saturating_add(header_cost(header));
            } else {
                ahead = ahead.saturating_add(header_cost(header));
            }
        }
        self.back_bytes = back;
        self.ahead_bytes = ahead;
    }

    fn alloc_output_buf(ctx: &mut Ctx, len: usize) -> Result<Option<Buffer>, Error> {
        if len == 0 {
            return Ok(ctx.try_alloc());
        }
        match ctx.try_alloc_sized(len) {
            Ok(maybe_buf) => Ok(maybe_buf),
            Err(_) => match ctx.alloc_exact(len) {
                Some(buf) => Ok(Some(buf)),
                None => Err(ctx.exact_refused(len)),
            },
        }
    }

    fn emit_header_at(&mut self, ctx: &mut Ctx, idx: usize) -> Result<bool, Error> {
        let Some(header) = self.headers.get(idx) else {
            return Ok(true);
        };
        let len = header.bytes.len();
        let mut out_buf = match Self::alloc_output_buf(ctx, len) {
            Ok(Some(buf)) => buf,
            Ok(None) => return Ok(false),
            Err(err) => {
                self.need_discont = true;
                return Err(err);
            }
        };
        out_buf.memory.as_mut_full()[..len].copy_from_slice(&header.bytes);
        out_buf.memory.set_len(len);
        out_buf.pts = Timestamp::NONE;
        out_buf.dts = Timestamp::NONE;
        out_buf.duration = Timestamp::NONE;
        out_buf.flags = BufferFlags::HEADER;
        out_buf.format = header.format;
        ctx.out(Self::OUT).push(out_buf);
        Ok(true)
    }

    fn pass_header(&mut self) {
        if let Some(header) = self.headers.get(self.next_header_idx) {
            let cost = header_cost(header);
            self.ahead_bytes = self.ahead_bytes.saturating_sub(cost);
            self.back_bytes = self.back_bytes.saturating_add(cost);
        }
        self.next_header_idx += 1;
    }

    fn emit_downstream(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        if let Some(hdr_idx) = self.reemit_header_idx {
            match self.emit_header_at(ctx, hdr_idx) {
                Ok(true) => self.reemit_header_idx = None,
                Ok(false) => return Ok(()),
                Err(err) => {
                    self.reemit_header_idx = None;
                    return Err(err);
                }
            }
        }

        let mut emitted = 0usize;
        while emitted < EMIT_BATCH_LIMIT && self.read_idx < self.packets.len() {
            let meta = self.packets[self.read_idx];
            while self.next_header_idx < self.headers.len()
                && self.headers[self.next_header_idx].at_seq <= meta.seq
            {
                let idx = self.next_header_idx;
                match self.emit_header_at(ctx, idx) {
                    Ok(true) => self.pass_header(),
                    Ok(false) => return Ok(()),
                    Err(err) => {
                        self.pass_header();
                        return Err(err);
                    }
                }
            }
            let Some(payload) = self.arena.slice(meta.slab_id, meta.offset, meta.len) else {
                debug_assert!(false, "playbackbuffer missing slab for packet");
                self.read_idx += 1;
                self.back_bytes = self.back_bytes.saturating_add(packet_cost(&meta));
                self.ahead_bytes = self.ahead_bytes.saturating_sub(packet_cost(&meta));
                self.need_discont = true;
                continue;
            };
            let payload_len = payload.len();
            let mut out_buf = match Self::alloc_output_buf(ctx, payload_len) {
                Ok(Some(buf)) => buf,
                Ok(None) => break,
                Err(err) => {
                    self.read_idx += 1;
                    self.back_bytes = self.back_bytes.saturating_add(packet_cost(&meta));
                    self.ahead_bytes = self.ahead_bytes.saturating_sub(packet_cost(&meta));
                    self.need_discont = true;
                    return Err(err);
                }
            };

            if payload_len > 0 {
                let copy_src = self.arena.slice(meta.slab_id, meta.offset, meta.len).unwrap_or(&[]);
                out_buf.memory.as_mut_full()[..copy_src.len()].copy_from_slice(copy_src);
                out_buf.memory.set_len(copy_src.len());
            } else {
                out_buf.memory.set_len(0);
            }

            let mut flags = meta.flags;
            if self.need_discont {
                flags.insert(BufferFlags::DISCONT);
                self.need_discont = false;
            }
            // Keep marking decode-only until a keyframe reaches or passes local_land_pts
            // so reordered B-frames with pts < local_land_pts after a P-frame stay marked.
            if self.local_land_pts.is_some() && meta.pts.is_some() {
                if meta.pts < self.local_land_pts {
                    flags.insert(BufferFlags::DECODE_ONLY);
                } else if meta.is_key {
                    self.local_land_pts = Timestamp::NONE;
                }
            }

            out_buf.pts = meta.pts;
            out_buf.dts = meta.dts;
            out_buf.duration = meta.duration;
            out_buf.flags = flags;
            out_buf.format = meta.format;

            ctx.out(Self::OUT).push(out_buf);
            self.read_idx += 1;
            self.back_bytes = self.back_bytes.saturating_add(packet_cost(&meta));
            self.ahead_bytes = self.ahead_bytes.saturating_sub(packet_cost(&meta));
            emitted += 1;
        }
        if self.read_idx >= self.packets.len() {
            while self.next_header_idx < self.headers.len() {
                let idx = self.next_header_idx;
                match self.emit_header_at(ctx, idx) {
                    Ok(true) => self.pass_header(),
                    Ok(false) => return Ok(()),
                    Err(err) => {
                        self.pass_header();
                        return Err(err);
                    }
                }
            }
        }
        Ok(())
    }

    fn publish_state(&mut self) {
        let kept_first_pts = self
            .packets
            .iter()
            .take(self.read_idx)
            .find(|pkt| pkt.is_key && pkt.pts.is_some())
            .map_or(Timestamp::NONE, |pkt| pkt.pts);
        let read_pts = self
            .packets
            .get(self.read_idx)
            .or_else(|| self.read_idx.checked_sub(1).and_then(|idx| self.packets.get(idx)))
            .map_or(Timestamp::NONE, |pkt| pkt.pts);
        let buffered_end_pts = self.packets.back().map_or(Timestamp::NONE, |pkt| pkt.pts);

        let read_pkt_seq = self.packets.get(self.read_idx).map_or(self.next_pkt_seq, |pkt| pkt.seq);
        let evicted_before_seq = self.packets.front().map_or(self.next_pkt_seq, |pkt| pkt.seq);

        let snapshot = BufferSnapshot {
            kept_first_pts,
            read_pts,
            buffered_end_pts,
            back_bytes: self.back_bytes,
            ahead_bytes: self.ahead_bytes,
            back_ns: self.back_span_ns(),
            ahead_ns: self.ahead_span_ns(),
            key_spacing_ns: self.key_spacing_ns,
            eos: self.eos_seen,
            ended: self.ended,
            ahead_full: self.ahead_full(),
        };
        #[cfg(test)]
        self.handle.shared.packet_count.store(self.packets.len(), Ordering::Release);
        let cleared = std::mem::take(&mut self.index_cleared);
        self.handle.publish_delta(
            snapshot,
            read_pkt_seq,
            cleared,
            evicted_before_seq,
            &mut self.pending_keys,
        );
    }

    fn clear_all(&mut self) {
        self.packets.clear();
        self.arena.clear();
        self.pending_keys.clear();
        self.index_cleared = true;
        self.read_idx = 0;
        self.back_bytes = 0;
        self.ahead_bytes = 0;
        self.last_key_pts = Timestamp::NONE;
        self.local_land_pts = Timestamp::NONE;
        self.need_discont = false;
        self.headers.clear();
        self.next_header_idx = 0;
        self.reemit_header_idx = None;
        self.eos_seen = false;
        self.ended = false;
        self.publish_state();
    }
}

impl Element for PlaybackBuffer {
    fn desc(&self) -> &'static ElementDesc {
        &DESC
    }

    fn start(&mut self, _ctx: &mut Ctx) -> Result<(), Error> {
        self.clear_all();
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while !self.ahead_full() {
            let Some(buf) = inputs.pop() else {
                break;
            };
            self.ingest(buf);
        }

        let emit_res = self.emit_downstream(ctx);
        self.evict_backward();

        if self.eos_seen {
            if self.read_idx < self.packets.len() {
                self.ended = false;
                ctx.hold_end();
            } else {
                self.ended = true;
            }
        }
        self.publish_state();
        emit_res?;
        Ok(Flow::Ok)
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        match event {
            Event::FormatChange(fmt) => ctx.forward_format(Self::OUT, fmt.clone()),
            Event::Gap { .. } | Event::Segment { .. } | Event::Tags(_) | Event::Patch { .. } => {
                ctx.push_event(Self::OUT, event.clone());
            }
            Event::FlushStart => {
                // Discard any pending local seek so it is never applied to post-seek data.
                if let Some(stale) = self.handle.take_pending_seek() {
                    self.handle.record_applied(stale.seq, false);
                }
                self.clear_all();
            }
            Event::SkippedTo { to_time } => {
                if let Some(req) = self.handle.take_pending_seek_matching(*to_time) {
                    self.apply_local_seek(req);
                    self.publish_state();
                }
            }
            Event::Eos => {
                self.eos_seen = true;
                if self.read_idx < self.packets.len() {
                    self.ended = false;
                    ctx.hold_end();
                } else {
                    self.ended = true;
                }
                self.publish_state();
            }
            _ => {}
        }
        Ok(())
    }

    fn stop(&mut self, _ctx: &mut Ctx) {
        self.clear_all();
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::unwrap_used)]
mod tests {
    use super::*;
    use profluens_core::harness::Harness;
    use profluens_core::memory::PoolConfig;
    use std::thread;

    fn make_pkt(harness: &mut Harness, pts_ms: u64, keyframe: bool, payload: &[u8]) -> Buffer {
        let mut buf = harness.alloc(payload);
        buf.pts = Timestamp::from_millis(pts_ms);
        buf.duration = Timestamp::from_millis(100);
        if keyframe {
            buf.flags.insert(BufferFlags::KEYFRAME);
        } else {
            buf.flags.insert(BufferFlags::DELTA);
        }
        buf
    }

    #[test]
    fn retains_backward_history_and_rewinds_from_ram() {
        let config = PlaybackBufferConfig {
            max_back_ns: 5_000_000_000,
            max_back_bytes: 1 << 20,
            max_ahead_ns: 5_000_000_000,
            max_ahead_bytes: 1 << 20,
            all_keyframes: false,
            preroll_ns: 0,
        };
        let (buf_elem, handle) = PlaybackBuffer::new(config);
        let mut harness = Harness::new(buf_elem);

        // Push two 1-second GOPs with keys at 0ms and 1000ms, deltas at 500ms and 1500ms.
        for (pts_ms, key, tag) in [
            (0, true, b"KEY0"),
            (500, false, b"DLT1"),
            (1000, true, b"KEY2"),
            (1500, false, b"DLT3"),
        ] {
            let pkt = make_pkt(&mut harness, pts_ms, key, tag);
            harness.push(pkt).unwrap();
            let out = harness.pull(PlaybackBuffer::OUT).unwrap();
            assert_eq!(out.memory.data(), tag);
        }

        let keys = handle.query_keys(Timestamp::from_millis(700));
        assert_eq!(keys.kept_by_pts, Timestamp::from_millis(0));
        assert_eq!(keys.kept_past_pts, Timestamp::from_millis(1000));

        // Request a local rewind to KEY0 targeting 500ms.
        let seq = handle.request_local_seek(Timestamp::from_millis(0), Timestamp::from_millis(500));
        // Process alone must not apply the seek before BranchFlush delivers SkippedTo (NF11).
        harness.crank().unwrap();
        assert_eq!(handle.applied_local_seek(), 0);
        assert!(harness.pull(PlaybackBuffer::OUT).is_none());

        harness.push_event(Event::SkippedTo { to_time: Timestamp::from_millis(500) }).unwrap();
        harness.crank().unwrap();
        assert_eq!(handle.applied_local_seek_status(), (seq, true));

        let out0 = harness.pull(PlaybackBuffer::OUT).unwrap();
        assert_eq!(out0.memory.data(), b"KEY0");
        assert!(out0.flags.contains(BufferFlags::DISCONT));
        assert!(out0.flags.contains(BufferFlags::DECODE_ONLY));

        let out1 = harness.pull(PlaybackBuffer::OUT).unwrap();
        assert_eq!(out1.memory.data(), b"DLT1");
        assert!(!out1.flags.contains(BufferFlags::DECODE_ONLY));
    }

    #[test]
    fn evicts_history_aligned_to_keyframe_boundary() {
        let config = PlaybackBufferConfig {
            max_back_ns: 1_500_000_000,
            max_back_bytes: 1 << 20,
            max_ahead_ns: 5_000_000_000,
            max_ahead_bytes: 1 << 20,
            all_keyframes: false,
            preroll_ns: 0,
        };
        let (buf_elem, handle) = PlaybackBuffer::new(config);
        let mut harness = Harness::new(buf_elem);

        for (pts_ms, key) in [
            (0, true),
            (500, false),
            (1000, true),
            (1500, false),
            (2000, true),
            (2500, false),
            (3000, true),
        ] {
            let pkt = make_pkt(&mut harness, pts_ms, key, b"PKT!");
            harness.push(pkt).unwrap();
            let _ = harness.pull(PlaybackBuffer::OUT);
        }

        let snap = handle.snapshot();
        assert!(snap.kept_first_pts >= Timestamp::from_millis(1000));
        assert!(snap.back_ns <= 2_000_000_000);
    }

    #[test]
    fn packet_larger_than_sized_pool_budget_falls_back_to_exact() {
        let config = PlaybackBufferConfig::default();
        let (buf_elem, _handle) = PlaybackBuffer::new(config);
        // Tiny pool with 4 KiB slots and only 2 slots -> sized budget is small.
        let pool_cfg = PoolConfig::heap(4096, 2);
        let mut harness = Harness::with_pool_config(buf_elem, pool_cfg);

        let large_payload = vec![0xABu8; 32 * 1024];
        let pkt = make_pkt(&mut harness, 0, true, &large_payload);
        harness.push(pkt).unwrap();

        let out = harness.pull(PlaybackBuffer::OUT).unwrap();
        assert_eq!(out.memory.len(), large_payload.len());
        assert_eq!(out.memory.data()[0], 0xAB);
    }

    #[test]
    fn reordered_b_frames_stay_decode_only_until_next_keyframe() {
        let config = PlaybackBufferConfig::default();
        let (buf_elem, handle) = PlaybackBuffer::new(config);
        let mut harness = Harness::new(buf_elem);

        // Decode order I0, P120, B40, B80, I160.
        for (pts_ms, key, tag) in [
            (0, true, b"I000"),
            (120, false, b"P120"),
            (40, false, b"B040"),
            (80, false, b"B080"),
            (160, true, b"I160"),
        ] {
            let pkt = make_pkt(&mut harness, pts_ms, key, tag);
            harness.push(pkt).unwrap();
            let _ = harness.pull(PlaybackBuffer::OUT);
        }

        let seq = handle.request_local_seek(Timestamp::from_millis(0), Timestamp::from_millis(80));
        harness.push_event(Event::SkippedTo { to_time: Timestamp::from_millis(80) }).unwrap();
        harness.crank().unwrap();
        assert_eq!(handle.applied_local_seek_status(), (seq, true));

        let out_i0 = harness.pull(PlaybackBuffer::OUT).unwrap();
        let out_p120 = harness.pull(PlaybackBuffer::OUT).unwrap();
        let out_b40 = harness.pull(PlaybackBuffer::OUT).unwrap();
        let out_b80 = harness.pull(PlaybackBuffer::OUT).unwrap();
        let out_i160 = harness.pull(PlaybackBuffer::OUT).unwrap();

        assert!(out_i0.flags.contains(BufferFlags::DECODE_ONLY));
        assert!(!out_p120.flags.contains(BufferFlags::DECODE_ONLY));
        // B40 arrives after P120 in decode order and must still be marked DECODE_ONLY.
        assert!(out_b40.flags.contains(BufferFlags::DECODE_ONLY));
        assert!(!out_b80.flags.contains(BufferFlags::DECODE_ONLY));
        assert!(!out_i160.flags.contains(BufferFlags::DECODE_ONLY));
    }

    #[test]
    fn header_is_pinned_outside_packet_ring_and_reemitted_before_local_seek() {
        let config =
            PlaybackBufferConfig { all_keyframes: true, ..PlaybackBufferConfig::default() };
        let (buf_elem, handle) = PlaybackBuffer::new(config);
        let mut harness = Harness::new(buf_elem);

        let mut hdr = harness.alloc(b"HDR!");
        hdr.pts = Timestamp::ZERO;
        hdr.flags.insert(BufferFlags::HEADER);
        harness.push(hdr).unwrap();
        let emitted_hdr = harness.pull(PlaybackBuffer::OUT).unwrap();
        assert!(emitted_hdr.flags.contains(BufferFlags::HEADER));

        let pkt1 = make_pkt(&mut harness, 100, true, b"PKT1");
        harness.push(pkt1).unwrap();
        let _ = harness.pull(PlaybackBuffer::OUT);

        // Header must not appear as a seekable key at pts 0.
        let keys = handle.query_keys(Timestamp::from_millis(50));
        assert_eq!(keys.kept_by_pts, Timestamp::NONE);
        assert_eq!(keys.kept_past_pts, Timestamp::from_millis(100));

        // Local seek re-emits header once before PKT1.
        let _ = handle.request_local_seek(Timestamp::from_millis(100), Timestamp::from_millis(100));
        harness.push_event(Event::SkippedTo { to_time: Timestamp::from_millis(100) }).unwrap();
        harness.crank().unwrap();
        let re_hdr = harness.pull(PlaybackBuffer::OUT).unwrap();
        assert!(re_hdr.flags.contains(BufferFlags::HEADER));
        let re_pkt = harness.pull(PlaybackBuffer::OUT).unwrap();
        assert_eq!(re_pkt.memory.data(), b"PKT1");
        assert!(harness.pull(PlaybackBuffer::OUT).is_none());
    }

    #[test]
    fn core_flush_discards_pending_local_seek() {
        let config = PlaybackBufferConfig::default();
        let (buf_elem, handle) = PlaybackBuffer::new(config);
        let mut harness = Harness::new(buf_elem);

        let pkt = make_pkt(&mut harness, 0, true, b"KEY0");
        harness.push(pkt).unwrap();
        let _ = harness.pull(PlaybackBuffer::OUT);

        let stale_seq =
            handle.request_local_seek(Timestamp::from_millis(0), Timestamp::from_millis(0));
        harness.push_event(Event::FlushStart).unwrap();
        assert_eq!(handle.applied_local_seek_status(), (stale_seq, false));

        // Post-seek packet must arrive cleanly without stale DECODE_ONLY or DISCONT.
        let post = make_pkt(&mut harness, 5000, true, b"POST");
        harness.push(post).unwrap();
        let out = harness.pull(PlaybackBuffer::OUT).unwrap();
        assert_eq!(out.memory.data(), b"POST");
        assert!(!out.flags.contains(BufferFlags::DISCONT));
    }

    #[test]
    fn eos_sets_ended_only_after_drain_and_preroll_rewinds_earlier() {
        let config = PlaybackBufferConfig {
            all_keyframes: true,
            preroll_ns: 80_000_000,
            ..PlaybackBufferConfig::default()
        };
        let (buf_elem, handle) = PlaybackBuffer::new(config);
        let mut harness = Harness::new(buf_elem);

        for (pts_ms, tag) in [(0, b"A000"), (50, b"A050"), (100, b"A100"), (150, b"A150")] {
            let pkt = make_pkt(&mut harness, pts_ms, true, tag);
            harness.push(pkt).unwrap();
            let _ = harness.pull(PlaybackBuffer::OUT);
        }

        // Local seek to 150ms with 80ms preroll should start at 50ms (<= 70ms).
        let seq =
            handle.request_local_seek(Timestamp::from_millis(150), Timestamp::from_millis(150));
        harness.push_event(Event::SkippedTo { to_time: Timestamp::from_millis(150) }).unwrap();
        harness.crank().unwrap();
        assert_eq!(handle.applied_local_seek_status(), (seq, true));
        let first = harness.pull(PlaybackBuffer::OUT).unwrap();
        assert_eq!(first.memory.data(), b"A050");
        while harness.pull(PlaybackBuffer::OUT).is_some() {}

        harness.push_event(Event::Eos).unwrap();
        assert!(handle.snapshot().eos);
        assert!(handle.snapshot().ended);
    }

    #[test]
    fn ahead_full_backpressure_stops_popping_until_drained() {
        let config = PlaybackBufferConfig {
            max_back_ns: 5_000_000_000,
            max_back_bytes: 1 << 20,
            max_ahead_ns: 200_000_000,
            max_ahead_bytes: 16,
            all_keyframes: true,
            preroll_ns: 0,
        };
        let (buf_elem, _handle) = PlaybackBuffer::new(config);
        // Only 1 output slot so emit stalls after 1 packet, letting ahead accumulate.
        let mut harness = Harness::with_pool(buf_elem, 4096, 1);

        let pkt1 = make_pkt(&mut harness, 0, true, b"1234567890123456");
        harness.push(pkt1).unwrap();
        // Hold out1 without dropping so pool stays exhausted.
        let _held = harness.pull(PlaybackBuffer::OUT).unwrap();

        let pkt2 = make_pkt(&mut harness, 100, true, b"1234567890123456");
        harness.push(pkt2).unwrap();
        // ahead_bytes is now 16 == max_ahead_bytes, so pkt3 stays in input queue.
        let pkt3 = make_pkt(&mut harness, 200, true, b"1234567890123456");
        harness.push(pkt3).unwrap();
        assert_eq!(harness.input_len(), 1);

        drop(_held);
        harness.crank().unwrap();
        assert!(harness.pull(PlaybackBuffer::OUT).is_some());
    }

    #[test]
    fn ewma_key_spacing_tracks_irregular_gops_and_concurrent_requests_stay_ordered() {
        let config = PlaybackBufferConfig::default();
        let (buf_elem, handle) = PlaybackBuffer::new(config);
        let mut harness = Harness::new(buf_elem);

        for pts_ms in [0u64, 1000, 3000, 4000] {
            let pkt = make_pkt(&mut harness, pts_ms, true, b"KEY!");
            harness.push(pkt).unwrap();
            let _ = harness.pull(PlaybackBuffer::OUT);
        }
        let spacing = handle.snapshot().key_spacing_ns;
        assert!(spacing > 1_000_000_000 && spacing < 2_000_000_000);

        let handle_a = handle.clone();
        let handle_b = handle.clone();
        let thread_a = thread::spawn(move || {
            let mut last = 0u64;
            for step in 0..100u64 {
                let seq = handle_a
                    .request_local_seek(Timestamp::from_millis(step), Timestamp::from_millis(step));
                assert!(seq > last);
                last = seq;
            }
            last
        });
        let thread_b = thread::spawn(move || {
            let mut last = 0u64;
            for step in 0..100u64 {
                let seq = handle_b
                    .request_local_seek(Timestamp::from_millis(step), Timestamp::from_millis(step));
                assert!(seq > last);
                last = seq;
            }
            last
        });
        let max_a = thread_a.join().unwrap();
        let max_b = thread_b.join().unwrap();
        assert_eq!(max_a.max(max_b), 200);
        // Mismatched SkippedTo must not consume the pending local seek (B-2).
        harness.push_event(Event::SkippedTo { to_time: Timestamp::from_millis(999) }).unwrap();
        harness.crank().unwrap();
        assert_eq!(handle.applied_local_seek(), 0);

        // Matching SkippedTo (last step was 99ms) consumes and applies it.
        harness.push_event(Event::SkippedTo { to_time: Timestamp::from_millis(99) }).unwrap();
        harness.crank().unwrap();
        assert_eq!(handle.applied_local_seek(), 200);
    }

    #[test]
    fn multiple_headers_stay_ordered_and_rewind_restores_earlier_header() {
        let config =
            PlaybackBufferConfig { all_keyframes: true, ..PlaybackBufferConfig::default() };
        let (buf_elem, handle) = PlaybackBuffer::new(config);
        let mut harness = Harness::new(buf_elem);

        let mut hdr_one = harness.alloc(b"HDR1");
        hdr_one.flags.insert(BufferFlags::HEADER);
        let pkt_one = make_pkt(&mut harness, 100, true, b"PKT1");
        let mut hdr_two = harness.alloc(b"HDR2");
        hdr_two.flags.insert(BufferFlags::HEADER);
        let pkt_two = make_pkt(&mut harness, 200, true, b"PKT2");

        // Push HDR1, PKT1, HDR2, PKT2 together so neither header clobbers the other (B-5, AG-N8).
        harness.push(hdr_one).unwrap();
        harness.push(pkt_one).unwrap();
        harness.push(hdr_two).unwrap();
        harness.push(pkt_two).unwrap();

        let out_a = harness.pull(PlaybackBuffer::OUT).unwrap();
        let out_b = harness.pull(PlaybackBuffer::OUT).unwrap();
        let out_c = harness.pull(PlaybackBuffer::OUT).unwrap();
        let out_d = harness.pull(PlaybackBuffer::OUT).unwrap();
        assert_eq!(out_a.memory.data(), b"HDR1");
        assert_eq!(out_b.memory.data(), b"PKT1");
        assert_eq!(out_c.memory.data(), b"HDR2");
        assert_eq!(out_d.memory.data(), b"PKT2");

        // Rewinding to PKT1 must re-emit HDR1 (not HDR2), then re-emit HDR2 before PKT2 (B-5).
        let _ = handle.request_local_seek(Timestamp::from_millis(100), Timestamp::from_millis(100));
        harness.push_event(Event::SkippedTo { to_time: Timestamp::from_millis(100) }).unwrap();
        harness.crank().unwrap();

        assert_eq!(harness.pull(PlaybackBuffer::OUT).unwrap().memory.data(), b"HDR1");
        assert_eq!(harness.pull(PlaybackBuffer::OUT).unwrap().memory.data(), b"PKT1");
        assert_eq!(harness.pull(PlaybackBuffer::OUT).unwrap().memory.data(), b"HDR2");
        assert_eq!(harness.pull(PlaybackBuffer::OUT).unwrap().memory.data(), b"PKT2");
    }

    #[test]
    fn cancel_pending_seek_prevents_later_skipped_to_from_rewinding() {
        let config = PlaybackBufferConfig::default();
        let (buf_elem, handle) = PlaybackBuffer::new(config);
        let mut harness = Harness::new(buf_elem);

        let pkt = make_pkt(&mut harness, 0, true, b"KEY0");
        harness.push(pkt).unwrap();
        let _ = harness.pull(PlaybackBuffer::OUT);

        let _ = handle.request_local_seek(Timestamp::from_millis(0), Timestamp::from_millis(0));
        handle.cancel_pending_seek();
        harness.push_event(Event::SkippedTo { to_time: Timestamp::from_millis(100) }).unwrap();
        harness.crank().unwrap();
        assert_eq!(handle.applied_local_seek(), 0);
        assert!(harness.pull(PlaybackBuffer::OUT).is_none());
    }

    #[test]
    fn slab_arena_stores_recycles_oversized_and_wraps_ids() {
        let mut arena = SlabArena::new();
        arena.next_id = u64::MAX - 1;
        let (id1, off1, len1) = arena.store(b"hello");
        let (id2, off2, len2) = arena.store(&vec![0xCDu8; SLAB_BYTES + 128]);
        let (id3, off3, len3) = arena.store(b"world");
        assert_eq!(arena.slice(id1, off1, len1), Some(&b"hello"[..]));
        assert_eq!(arena.slice(id2, off2, len2).unwrap().len(), SLAB_BYTES + 128);
        assert_eq!(arena.slice(id3, off3, len3), Some(&b"world"[..]));

        arena.release_packet(id1);
        arena.release_packet(id2);
        arena.release_packet(id3);
        assert!(arena.slabs.is_empty());
        assert_eq!(arena.free_oversized.len(), 1);

        // Reusing oversized buffer does not leak beyond MAX_FREE_OVERSIZED.
        for _ in 0..(MAX_FREE_OVERSIZED + 4) {
            let (oid, _, _) = arena.store(&vec![0xEFu8; SLAB_BYTES + 64]);
            arena.release_packet(oid);
        }
        assert!(arena.free_oversized.len() <= MAX_FREE_OVERSIZED);
    }

    #[test]
    fn in_band_headers_are_pruned_when_older_packets_evict() {
        let packet_and_header =
            32 + size_of::<PacketMeta>() + size_of::<KeyEntry>() + 8 + size_of::<PinnedHeader>();
        let config = PlaybackBufferConfig {
            max_back_bytes: 2 * packet_and_header,
            max_back_ns: 0,
            max_ahead_bytes: 1024,
            max_ahead_ns: 0,
            all_keyframes: true,
            ..PlaybackBufferConfig::default()
        };
        let (buf_elem, handle) = PlaybackBuffer::new(config);
        let mut harness = Harness::new(buf_elem);

        // Push 40 interleaved in-band headers and 32-byte packets so older packets evict (B-N5).
        for step in 0..40u64 {
            let mut hdr = harness.alloc(&[step as u8; 8]);
            hdr.flags.insert(BufferFlags::HEADER);
            harness.push(hdr).unwrap();

            let pkt = make_pkt(&mut harness, step * 10, true, &[step as u8; 32]);
            harness.push(pkt).unwrap();
            while harness.pull(PlaybackBuffer::OUT).is_some() {}
        }

        // Prune must keep header history bounded to the retained window + 1, not all 40 headers
        // (B-N5).
        let retained_headers = handle.shared.header_count.load(Ordering::Acquire);
        assert!(
            (1..=5).contains(&retained_headers),
            "header list must stay bounded between 1 and 5, got {retained_headers}"
        );
        // Rewind to the earliest retained keyframe and verify its exact in-band header re-emits.
        let keys = handle.query_keys(Timestamp::from_millis(380));
        assert!(keys.kept_by_pts.is_some());
        let cut = keys.kept_by_pts;
        let _ = handle.request_local_seek_for(cut, cut, cut);
        harness.push_event(Event::SkippedTo { to_time: cut }).unwrap();
        harness.crank().unwrap();
        let reemitted = harness.pull(PlaybackBuffer::OUT).expect("reemitted header");
        assert!(reemitted.flags.contains(BufferFlags::HEADER));
        let expected_step = (cut.nanos().unwrap() / 10_000_000) as u8;
        assert_eq!(reemitted.memory.data(), &[expected_step; 8]);
    }

    #[test]
    fn header_alloc_refusal_returns_error_cleanly_without_panicking() {
        use profluens_core::memory::with_heap_refused;

        let (buf_elem, handle) = PlaybackBuffer::new(PlaybackBufferConfig::default());
        let pool_cfg = PoolConfig::heap(4096, 2);
        let mut harness = Harness::with_pool_config(buf_elem, pool_cfg);

        // Oversized header (> 4 KiB x 2 sized budget) forces alloc_exact -> heap_map refusal on
        // re-emit (AG-N7).
        let huge = vec![0xABu8; 32 * 1024];
        let mut hdr = harness.alloc(&huge);
        hdr.flags.insert(BufferFlags::HEADER);
        let pkt = make_pkt(&mut harness, 0, true, b"DATA");

        harness.push(hdr).unwrap();
        harness.push(pkt).unwrap();
        while harness.pull(PlaybackBuffer::OUT).is_some() {}

        let _ = handle.request_local_seek(Timestamp::ZERO, Timestamp::ZERO);
        harness.push_event(Event::SkippedTo { to_time: Timestamp::ZERO }).unwrap();
        let refused = with_heap_refused(|| harness.crank());
        assert!(
            refused.is_err(),
            "expected explicit allocation refusal error on oversized header re-emit"
        );
        // Subsequent crank must clear reemit_header_idx, produce no second Err, and emit DATA
        // (AG-N7).
        harness
            .crank()
            .expect("AG-N7 regression: second crank errored after refused header re-emit");
        let emitted = harness
            .pull(PlaybackBuffer::OUT)
            .expect("AG-N7 regression: DATA packet missing after refused header re-emit");
        assert!(!emitted.flags.contains(BufferFlags::HEADER));
        assert_eq!(emitted.memory.data(), b"DATA");
    }

    #[test]
    fn tiny_and_empty_packets_with_one_pts_stay_within_the_byte_limits() {
        let config = PlaybackBufferConfig {
            max_back_bytes: 4096,
            max_ahead_bytes: 4096,
            ..PlaybackBufferConfig::default()
        };
        let packet_bound =
            (config.max_back_bytes + config.max_ahead_bytes) / size_of::<PacketMeta>() + 2;
        let (buf_elem, handle) = PlaybackBuffer::new(config);
        let mut harness = Harness::with_pool(buf_elem, 64, 8192);
        let packet_count =
            |handle: &PlaybackBufferHandle| handle.shared.packet_count.load(Ordering::Acquire);

        let mut batch = profluens_core::batch::Batch::new(FormatId(0));
        batch.push(make_pkt(&mut harness, 0, true, b"K"));
        for step in 0..6000usize {
            let payload: &[u8] = if step % 2 == 0 { b"x" } else { b"" };
            batch.push(make_pkt(&mut harness, 0, false, payload));
        }
        harness.push_batch(batch).unwrap();
        let first_pass = packet_count(&handle);
        assert!(first_pass <= packet_bound, "one pass admitted {first_pass} packets");

        while harness.input_len() > 0 {
            while harness.pull(PlaybackBuffer::OUT).is_some() {}
            harness.crank().unwrap();
            let count = packet_count(&handle);
            assert!(count <= packet_bound, "ring holds {count} packets, bound {packet_bound}");
        }
        while harness.pull(PlaybackBuffer::OUT).is_some() {}
        harness.crank().unwrap();
        let snapshot = handle.snapshot();
        assert!(snapshot.back_bytes <= 4096 && snapshot.ahead_bytes <= 4096, "{snapshot:?}");
    }

    #[test]
    fn zero_ahead_bytes_still_passes_packets_one_at_a_time() {
        let config = PlaybackBufferConfig { max_ahead_bytes: 0, ..PlaybackBufferConfig::default() };
        let (buf_elem, handle) = PlaybackBuffer::new(config);
        let mut harness = Harness::new(buf_elem);

        let mut batch = profluens_core::batch::Batch::new(FormatId(0));
        for (pts_ms, tag) in [(0, b"PKT0"), (100, b"PKT1"), (200, b"PKT2")] {
            batch.push(make_pkt(&mut harness, pts_ms, true, tag));
        }
        harness.push_batch(batch).unwrap();
        for tag in [b"PKT0", b"PKT1", b"PKT2"] {
            let out = harness.pull(PlaybackBuffer::OUT).expect("packet passes with no read-ahead");
            assert_eq!(out.memory.data(), tag);
            assert!(harness.pull(PlaybackBuffer::OUT).is_none(), "one packet per pass");
            harness.crank().unwrap();
        }
        assert_eq!(harness.input_len(), 0);
        assert_eq!(handle.snapshot().ahead_bytes, 0);
    }
}
