//! Sans-IO `profluens_containers::mpegts` and `tsdemux::seek` fuzz target.
//! 4-byte orthogonal header `[knob_flow, knob_seek, knob_mut, knob_select]` followed by raw bytes.

#![no_main]
// Fuzz target, not an element.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::cell::RefCell;

use libfuzzer_sys::fuzz_target;
use profluens_containers::mpegts::packet::{
    self, PACKET_LEN, PF_PAYLOAD, PF_PCR, PF_UNIT_START, PID_COUNT, PID_NULL, PID_PAT, PacketError,
    SYNC_BYTE,
};
use profluens_containers::mpegts::pes;
use profluens_containers::mpegts::psi::{self, SECTION_MAX, TABLE_ID_PAT, TABLE_ID_PMT};
use profluens_containers::mpegts::sync::{self, framed_len, sync_offset};
use profluens_containers::mpegts::time::{
    self, DEFAULT_MAX_STEP, PCR_HZ, PCR_MODULUS, SPANS_MAX, TS_MODULUS, pcr_to_90k,
};
use profluens_containers::mpegts::{
    self, AnomalyKind, Config, ConfigError, Demux, Event, Heard, Limits, MIN_PES_BYTES, Mark,
    PacketSize, SYNC_CONFIRM_DEFAULT, SYNC_CONFIRM_MAX, Span, Spans, Stats, UF_CORRUPT,
    UF_DATA_ALIGNED, UF_DISCONTINUITY, UF_ENCRYPTED, UF_RANDOM_ACCESS, UF_SCRAMBLED, UF_TRUNCATED,
    Unwrapper, anomaly_count, anomaly_total, congruent, ticks_ns,
};
use profluens_containers::tsdemux::seek::{Base, Bisect, Landing, PROBE_LEN, PROBES_MAX, Step};
use profluens_sim::corrupt::{Tracking, heap_growth, heap_mark};

#[global_allocator]
static HEAP: Tracking = Tracking;

const CHUNK_SIZES: [usize; 8] = [1, 3, 7, 64, 188, 192, 204, usize::MAX];
const ARRIVAL_MODULUS: u32 = 1 << 30;
const FINE_CHUNK_PREFIX: usize = 512;
const SELECT_BATCH_MAX: usize = 32;
const REPAIR_SLOTS: usize = 16;
const PRESET_COUNT: usize = 8;
const SPAN_OPS_MAX: usize = 32;
const SYNTH_MAX_OPS: usize = 192;
const SYNTH_MAX_BYTES: usize = 32 << 10;
const ALL_UNIT_FLAGS: u8 = UF_RANDOM_ACCESS
    | UF_DISCONTINUITY
    | UF_DATA_ALIGNED
    | UF_CORRUPT
    | UF_TRUNCATED
    | UF_SCRAMBLED
    | UF_ENCRYPTED;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FnvHasher {
    state: u64,
}

impl Default for FnvHasher {
    fn default() -> Self {
        Self { state: 0xCBF2_9CE4_8422_2325 }
    }
}

impl FnvHasher {
    #[inline]
    fn write_bytes(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.state = (self.state ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01B3);
        }
    }

    #[inline]
    fn write_u64(&mut self, value: u64) {
        self.state = (self.state ^ value).wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(29);
    }
}

#[inline]
fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hash = 0xCBF2_9CE4_8422_2325u64 ^ bytes.len() as u64;
    let (words, rest) = bytes.as_chunks::<8>();
    for word in words {
        hash =
            (hash ^ u64::from_le_bytes(*word)).wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(29);
    }
    for &byte in rest {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01B3);
    }
    hash
}

#[inline]
fn packet_fingerprint(raw: &[u8; PACKET_LEN], payload_start: u8) -> u32 {
    let word = |at: usize| u32::from_le_bytes([raw[at], raw[at + 1], raw[at + 2], raw[at + 3]]);
    (word(176).wrapping_mul(0x9E37_79B1) ^ word(180)).wrapping_mul(0x85EB_CA6B)
        ^ word(184)
        ^ u32::from(payload_start)
}

#[derive(Clone, Copy)]
struct Knobs {
    flow: u8,
    seek: u8,
    mutate: u8,
    select: u8,
}

impl Knobs {
    fn chunk_size(self) -> usize {
        CHUNK_SIZES[usize::from(self.flow & 0x07)]
    }

    fn preset_index(self) -> usize {
        usize::from((self.flow >> 3) & 0x07)
    }

    fn lifecycle_mode(self) -> u8 {
        (self.flow >> 6) & 0x03
    }

    fn repair_crc(self) -> bool {
        self.mutate & 0x01 != 0
    }

    fn synth_mode(self) -> bool {
        self.mutate & 0x02 != 0
    }

    fn split_numerator(self) -> usize {
        1 + usize::from((self.mutate >> 2) & 0x07)
    }

    fn interrupt_mode(self) -> u8 {
        (self.mutate >> 5) & 0x03
    }

    fn position_shift_enabled(self) -> bool {
        self.mutate & 0x80 != 0
    }

    fn select_policy(self) -> u8 {
        self.select & 0x03
    }

    fn interrupt_after(self) -> usize {
        1 + usize::from((self.select >> 2) & 0x07)
    }

    fn select_salt(self) -> u8 {
        self.select >> 5
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Digest {
    hash: FnvHasher,
    event_count: u64,
    skipped: u64,
    pes_units: u64,
    pes_bytes: u64,
    anomalies: u64,
    largest_unit: usize,
    most_programs: usize,
    most_streams: usize,
    pat_count: u32,
    pmt_count: u32,
    saw_arrival_some: bool,
    saw_arrival_none: bool,
    last_pat_tsid: Option<u16>,
}

#[derive(Clone, Copy, Default)]
struct SeekHint {
    first_pes_pid: Option<u16>,
    first_stamp: Option<u64>,
    last_stamp: Option<u64>,
}

struct SelectBatch {
    entries: [(u16, bool); SELECT_BATCH_MAX],
    len: usize,
}

impl SelectBatch {
    fn new() -> Self {
        Self { entries: [(0, false); SELECT_BATCH_MAX], len: 0 }
    }

    fn push(&mut self, pid: u16, enable: bool) {
        if self.len < SELECT_BATCH_MAX {
            self.entries[self.len] = (pid, enable);
            self.len += 1;
        }
    }
}

/// Zero-allocation per-PID monotonic offset tracker cleared in O(touched PIDs).
struct PidOffsets {
    last: Box<[u64; PID_COUNT]>,
    touched: Vec<u16>,
}

impl PidOffsets {
    fn new() -> Self {
        let boxed: Box<[u64; PID_COUNT]> =
            vec![u64::MAX; PID_COUNT].into_boxed_slice().try_into().expect("fixed PID_COUNT");
        Self { last: boxed, touched: Vec::with_capacity(128) }
    }

    fn clear(&mut self) {
        for &pid in &self.touched {
            self.last[usize::from(pid)] = u64::MAX;
        }
        self.touched.clear();
    }

    fn check_and_record(&mut self, pid: u16, offset: u64) {
        let index = usize::from(pid);
        let prev = self.last[index];
        if prev == u64::MAX {
            if self.touched.len() < self.touched.capacity() {
                self.touched.push(pid);
            } else {
                // Keep steady-state allocation free if somehow >128 distinct PES PIDs appear.
                return;
            }
        } else {
            assert!(offset > prev, "non-monotonic PES offset on PID {pid}: {offset} <= {prev}");
        }
        self.last[index] = offset;
    }
}

struct TimeTracker {
    ts_unwrap: Unwrapper,
    pcr_unwrap: Unwrapper,
    heard: Heard,
    spans: Spans,
    last_mark: Option<Mark>,
    last_dts: (u32, i64),
    stretch: u32,
}

impl TimeTracker {
    fn new() -> Self {
        Self {
            ts_unwrap: Unwrapper::for_timestamps(),
            pcr_unwrap: Unwrapper::new(PCR_MODULUS, 10 * PCR_HZ),
            heard: Heard::default(),
            spans: Spans::default(),
            last_mark: None,
            last_dts: (0, 0),
            stretch: 1,
        }
    }

    fn reset(&mut self) {
        self.ts_unwrap.reset();
        self.pcr_unwrap.reset();
        self.heard = Heard::default();
        self.spans.clear();
        self.last_mark = None;
        self.last_dts = (0, 0);
        self.stretch = 1;
    }

    fn on_pcr(&mut self, pcr: u64, discontinuity: bool) {
        let unwrapped = self.pcr_unwrap.unwrap(pcr);
        assert_eq!(unwrapped.ticks.rem_euclid(PCR_MODULUS as i64) as u64, pcr % PCR_MODULUS);
        let ticks90 = pcr_to_90k(pcr);
        assert!(ticks90 < TS_MODULUS);
        if discontinuity {
            self.stretch = self.stretch.wrapping_add(1).max(1);
        }
    }

    fn on_pes(&mut self, offset: u64, pts: Option<u64>, dts: Option<u64>) {
        let Some(pts_raw) = pts else { return };
        let dts_raw = dts.unwrap_or(pts_raw);
        let unwrapped = self.ts_unwrap.unwrap(dts_raw);
        assert_eq!(unwrapped.ticks.rem_euclid(TS_MODULUS as i64) as u64, dts_raw % TS_MODULUS);
        let floor = unwrapped.ticks.saturating_sub(DEFAULT_MAX_STEP as i64);
        assert!(congruent(floor, dts_raw) >= floor);
        self.heard.on(offset, dts_raw);
        let ns = ticks_ns(unwrapped.ticks);
        let mark = Mark {
            byte: offset,
            ticks: unwrapped.ticks,
            ns: ns.max(0) as u64,
            shift_ns: 0,
            stretch: self.stretch,
        };
        if let Some(prev) = self.last_mark {
            let mut local_last = self.last_dts;
            if let Some((decode, present)) = prev.held(mark, (dts_raw, pts_raw), &mut local_last) {
                assert_eq!(decode.rem_euclid(TS_MODULUS as i64) as u64, dts_raw % TS_MODULUS);
                assert_eq!(present.rem_euclid(TS_MODULUS as i64) as u64, pts_raw % TS_MODULUS);
            }
        }
        if matches!(unwrapped.step, time::Step::First | time::Step::Discontinuity) {
            self.spans.note(Span {
                byte: offset,
                from: self.last_mark.map_or(offset, |prev| prev.byte),
                ticks: unwrapped.ticks,
                shift_ns: 0,
            });
            assert!(self.spans.len() <= SPANS_MAX);
        }
        if let Some(found) = self.spans.at(offset) {
            assert!(found.byte <= offset);
        }
        // On from the unit before only a time base that starts behind it is taken up.
        if let Some(prev) = self.last_mark
            && let Some(next) =
                self.spans.again((offset, dts_raw), Some(prev.byte), u64::MAX, false)
        {
            assert!(prev.byte < next.byte && next.byte <= offset);
            assert!(span_near(&next, dts_raw));
        }
        self.last_dts = (self.stretch, unwrapped.ticks);
        self.last_mark = Some(mark);
    }
}

struct RepairSlot {
    pid: u16,
    used: bool,
    len: usize,
    need: usize,
    skip: usize,
    last_cc: u8,
    last_finger: u32,
    dup_seen: bool,
    bytes: [u8; SECTION_MAX],
    offsets: [usize; SECTION_MAX],
}

impl RepairSlot {
    fn empty() -> Self {
        Self {
            pid: PID_NULL,
            used: false,
            len: 0,
            need: 0,
            skip: 0,
            last_cc: 0xFF,
            last_finger: 0,
            dup_seen: false,
            bytes: [0u8; SECTION_MAX],
            offsets: [0usize; SECTION_MAX],
        }
    }

    fn clear_slot(&mut self) {
        self.used = false;
        self.pid = PID_NULL;
        self.len = 0;
        self.need = 0;
        self.skip = 0;
        self.last_cc = 0xFF;
        self.last_finger = 0;
        self.dup_seen = false;
    }

    fn reset_section(&mut self) {
        self.len = 0;
        self.need = 0;
        self.skip = 0;
    }
}

struct RepairState {
    slots: Box<[RepairSlot; REPAIR_SLOTS]>,
}

impl RepairState {
    fn new() -> Self {
        let mut vec = Vec::with_capacity(REPAIR_SLOTS);
        for _ in 0..REPAIR_SLOTS {
            vec.push(RepairSlot::empty());
        }
        let boxed: Box<[RepairSlot; REPAIR_SLOTS]> =
            vec.into_boxed_slice().try_into().ok().expect("fixed slot count");
        Self { slots: boxed }
    }

    fn reset(&mut self) {
        for slot in self.slots.iter_mut() {
            slot.clear_slot();
        }
        self.slots[0].used = true;
        self.slots[0].pid = PID_PAT;
    }

    fn slot_index(&self, pid: u16) -> Option<usize> {
        self.slots.iter().position(|slot| slot.used && slot.pid == pid)
    }

    fn replace_pmt_slots(&mut self, pids: &[u16]) {
        for slot in self.slots.iter_mut().skip(1) {
            if slot.used && !pids.contains(&slot.pid) {
                slot.clear_slot();
            }
        }
        for &pid in pids {
            if !psi::pid_is_assignable(pid) || self.slot_index(pid).is_some() {
                continue;
            }
            if let Some(free) = self.slots.iter_mut().skip(1).find(|slot| !slot.used) {
                free.clear_slot();
                free.used = true;
                free.pid = pid;
            }
        }
    }

    /// Consumes section bytes into `slot_index`. Returns `(bytes_consumed, section_completed)`.
    fn feed_section_bytes(
        &mut self,
        slot_index: usize,
        out: &mut [u8],
        start_offset: usize,
        byte_len: usize,
    ) -> Option<(usize, bool)> {
        let mut pat_updated = false;
        let mut new_pmts = [PID_NULL; REPAIR_SLOTS];
        let mut new_pmt_count = 0usize;
        let result = {
            let slot = &mut self.slots[slot_index];
            let mut consumed = 0usize;
            if slot.skip > 0 {
                let drop_bytes = slot.skip.min(byte_len);
                slot.skip -= drop_bytes;
                return Some((drop_bytes, slot.skip == 0));
            }
            if slot.len < 3 {
                let take = (3 - slot.len).min(byte_len);
                for delta in 0..take {
                    let pos = start_offset + delta;
                    slot.bytes[slot.len + delta] = out[pos];
                    slot.offsets[slot.len + delta] = pos;
                }
                slot.len += take;
                consumed = take;
                if slot.len < 3 {
                    return Some((consumed, false));
                }
                let need = psi::section_total_len(slot.bytes[1], slot.bytes[2]);
                if need > SECTION_MAX {
                    slot.reset_section();
                    return None;
                }
                if need < 12 {
                    // Advance past a short non-PAT/PMT section even when split across packets.
                    let remain = need - 3;
                    let extra = remain.min(byte_len - consumed);
                    slot.len = 0;
                    slot.need = 0;
                    slot.skip = remain - extra;
                    return Some((consumed + extra, slot.skip == 0));
                }
                slot.need = need;
            }
            let remaining = slot.need.saturating_sub(slot.len);
            let take = remaining.min(byte_len - consumed);
            for delta in 0..take {
                let pos = start_offset + consumed + delta;
                slot.bytes[slot.len + delta] = out[pos];
                slot.offsets[slot.len + delta] = pos;
            }
            slot.len += take;
            consumed += take;
            if slot.len < slot.need {
                return Some((consumed, false));
            }
            let need = slot.need;
            slot.len = 0;
            slot.need = 0;
            let table_id = slot.bytes[0];
            let is_pat = slot.pid == PID_PAT && table_id == TABLE_ID_PAT;
            let is_pmt = slot.pid != PID_PAT && table_id == TABLE_ID_PMT;
            if (is_pat || is_pmt) && (slot.bytes[1] & 0x80 != 0) && need >= 12 {
                let crc = mpegts::crc32(&slot.bytes[..need - 4]).to_be_bytes();
                for crc_index in 0..4 {
                    let byte_pos = slot.offsets[need - 4 + crc_index];
                    out[byte_pos] = crc[crc_index];
                    slot.bytes[need - 4 + crc_index] = crc[crc_index];
                }
                if is_pat && let Ok(rows) = psi::pat_rows(&slot.bytes[..need]) {
                    pat_updated = true;
                    for row in rows {
                        let entry = psi::pat_entry(row);
                        if entry.program_number != 0 && new_pmt_count < new_pmts.len() {
                            new_pmts[new_pmt_count] = entry.pid;
                            new_pmt_count += 1;
                        }
                    }
                }
            }
            (consumed, true)
        };
        if pat_updated {
            self.replace_pmt_slots(&new_pmts[..new_pmt_count]);
        }
        Some(result)
    }

    fn repair(&mut self, data: &[u8], out: &mut Vec<u8>, sync_confirm: usize) {
        out.clear();
        out.extend_from_slice(data);
        if out.len() < PACKET_LEN {
            return;
        }
        self.reset();
        let confirm = sync_confirm.clamp(1, usize::from(SYNC_CONFIRM_MAX));
        let found = sync::scan(out, 0, confirm, sync::ANY_SIZE, out.len().min(4096));
        let mut size = found.size.unwrap_or(PacketSize::Ts188);
        let mut stride = framed_len(size);
        let mut lead = sync_offset(size);
        let mut cursor = found.size.map_or(0, |_| found.at.saturating_sub(lead));

        while cursor + stride <= out.len() {
            let sync_at = cursor + lead;
            let Some(raw_packet) = out.get(sync_at..sync_at + PACKET_LEN) else { break };
            let Ok(raw_array): Result<&[u8; PACKET_LEN], _> = raw_packet.try_into() else { break };
            let parsed = match packet::parse_packet(raw_array) {
                Ok(parsed) => parsed,
                Err(PacketError::Sync) => {
                    let resync_from = cursor + 1;
                    let limit = out.len().saturating_sub(resync_from).min(4096);
                    let resync = sync::scan(out, resync_from, confirm, sync::ANY_SIZE, limit);
                    let Some(new_size) = resync.size else { break };
                    size = new_size;
                    stride = framed_len(size);
                    lead = sync_offset(size);
                    cursor = resync.at.saturating_sub(lead);
                    continue;
                }
                Err(_) => {
                    cursor += stride;
                    continue;
                }
            };
            if parsed.flags & PF_PAYLOAD == 0 || parsed.scrambling != 0 {
                cursor += stride;
                continue;
            }
            let Some(slot_index) = self.slot_index(parsed.pid) else {
                cursor += stride;
                continue;
            };
            // Mirror Demux duplicate and continuity-loss handling so section framing stays aligned.
            let finger = packet_fingerprint(raw_array, parsed.payload_start);
            let slot = &mut self.slots[slot_index];
            if slot.last_cc != 0xFF {
                let expected = (slot.last_cc + 1) & 0x0F;
                if parsed.continuity == expected {
                    slot.dup_seen = false;
                } else if parsed.continuity == slot.last_cc
                    && !slot.dup_seen
                    && finger == slot.last_finger
                {
                    slot.dup_seen = true;
                    cursor += stride;
                    continue;
                } else {
                    slot.dup_seen = false;
                    // Mirror Demux PSI reset on any continuity jump regardless of
                    // discontinuity_indicator.
                    slot.reset_section();
                }
            }
            slot.last_cc = parsed.continuity;
            slot.last_finger = finger;

            let payload_offset = sync_at + usize::from(parsed.payload_start);
            let payload_end = sync_at + PACKET_LEN;
            let mut pos = payload_offset;
            if parsed.flags & PF_UNIT_START == 0 {
                if self.slots[slot_index].len > 0 || self.slots[slot_index].skip > 0 {
                    match self.feed_section_bytes(slot_index, out, pos, payload_end - pos) {
                        Some((used, true)) => pos += used,
                        _ => {
                            cursor += stride;
                            continue;
                        }
                    }
                } else {
                    cursor += stride;
                    continue;
                }
            } else {
                if payload_offset >= payload_end {
                    cursor += stride;
                    continue;
                }
                let pointer = usize::from(out[payload_offset]);
                let after_pointer = payload_offset + 1;
                let Some(section_start) = after_pointer.checked_add(pointer) else {
                    self.slots[slot_index].reset_section();
                    cursor += stride;
                    continue;
                };
                if section_start > payload_end {
                    self.slots[slot_index].reset_section();
                    cursor += stride;
                    continue;
                }
                if pointer > 0
                    && (self.slots[slot_index].len > 0 || self.slots[slot_index].skip > 0)
                {
                    let _ = self.feed_section_bytes(slot_index, out, after_pointer, pointer);
                }
                self.slots[slot_index].reset_section();
                pos = section_start;
            }
            while pos < payload_end && out[pos] != 0xFF {
                match self.feed_section_bytes(slot_index, out, pos, payload_end - pos) {
                    Some((used, _)) if used > 0 => pos += used,
                    _ => break,
                }
            }
            cursor += stride;
        }
    }
}

struct Pool {
    demux_whole: [Demux; PRESET_COUNT],
    demux_chunked: [Demux; PRESET_COUNT],
    demux_extra: [Demux; PRESET_COUNT],
    repair_state: RepairState,
    repair_buf: Vec<u8>,
    synth_buf: Vec<u8>,
    synth_sec: Vec<u8>,
    synth_desc: Vec<u8>,
    synth_pes: Vec<u8>,
    virtual_probe: Vec<u8>,
    time_tracker: TimeTracker,
    time_spans: Spans,
    pid_offsets: PidOffsets,
}

impl Pool {
    fn new() -> Self {
        let make_set = || {
            std::array::from_fn(|index| Demux::new(config_for(index)).expect("valid preset config"))
        };
        Self {
            demux_whole: make_set(),
            demux_chunked: make_set(),
            demux_extra: make_set(),
            repair_state: RepairState::new(),
            repair_buf: Vec::with_capacity(32 << 10),
            synth_buf: Vec::with_capacity(SYNTH_MAX_BYTES),
            synth_sec: Vec::with_capacity(256),
            synth_desc: Vec::with_capacity(64),
            synth_pes: Vec::with_capacity(512),
            virtual_probe: Vec::with_capacity(PROBE_LEN as usize + 4096),
            time_tracker: TimeTracker::new(),
            time_spans: Spans::default(),
            pid_offsets: PidOffsets::new(),
        }
    }
}

thread_local! {
    static POOL: RefCell<Pool> = RefCell::new(Pool::new());
}

fn config_for(preset: usize) -> Config {
    match preset & 0x07 {
        0 => Config {
            limits: Limits { pes_reserve_bytes: 0, ..Limits::default() },
            select_all: true,
        },
        1 => Config {
            limits: Limits {
                max_programs: 1,
                max_streams_per_program: 1,
                max_pes_pids: 1,
                max_pes_bytes: 2048,
                pes_reserve_bytes: 0,
                max_section_bytes: 64,
                sync_confirm: 2,
            },
            select_all: true,
        },
        2 => Config {
            limits: Limits {
                max_programs: 16,
                max_streams_per_program: 16,
                max_pes_pids: 16,
                max_pes_bytes: 65_536,
                pes_reserve_bytes: 0,
                max_section_bytes: 1024,
                sync_confirm: SYNC_CONFIRM_DEFAULT,
            },
            select_all: false,
        },
        3 => Config {
            limits: Limits {
                max_programs: 4,
                max_streams_per_program: 4,
                max_pes_pids: 3,
                max_pes_bytes: 4096,
                pes_reserve_bytes: MIN_PES_BYTES,
                max_section_bytes: 256,
                sync_confirm: 1,
            },
            select_all: true,
        },
        4 => Config {
            limits: Limits {
                max_programs: 2,
                max_streams_per_program: 2,
                max_pes_pids: 2,
                max_pes_bytes: 1024,
                pes_reserve_bytes: MIN_PES_BYTES,
                max_section_bytes: 128,
                sync_confirm: SYNC_CONFIRM_DEFAULT,
            },
            select_all: false,
        },
        5 => Config {
            limits: Limits {
                max_programs: 4,
                max_streams_per_program: 4,
                max_pes_pids: 4,
                max_pes_bytes: MIN_PES_BYTES,
                pes_reserve_bytes: MIN_PES_BYTES,
                max_section_bytes: 512,
                sync_confirm: SYNC_CONFIRM_DEFAULT,
            },
            select_all: true,
        },
        6 => Config {
            limits: Limits {
                max_programs: 8,
                max_streams_per_program: 8,
                max_pes_pids: 8,
                max_pes_bytes: 16_384,
                pes_reserve_bytes: 0,
                max_section_bytes: 4096,
                sync_confirm: SYNC_CONFIRM_MAX,
            },
            select_all: true,
        },
        _ => Config::default(),
    }
}

fn check_config_validation(salt: u8) {
    let base = Limits::default();
    let (bad, expected) = match salt & 0x07 {
        0 => (Limits { max_programs: 0, ..base }, ConfigError::Programs),
        1 => (Limits { max_programs: 1025, ..base }, ConfigError::Programs),
        2 => (Limits { max_streams_per_program: 0, ..base }, ConfigError::StreamsPerProgram),
        3 => (Limits { max_pes_pids: 0, ..base }, ConfigError::PesPids),
        4 => (Limits { max_pes_bytes: MIN_PES_BYTES - 1, ..base }, ConfigError::PesBytes),
        5 => (
            Limits { max_pes_bytes: MIN_PES_BYTES, pes_reserve_bytes: MIN_PES_BYTES + 1, ..base },
            ConfigError::PesReserve,
        ),
        6 => (Limits { max_section_bytes: 63, ..base }, ConfigError::SectionBytes),
        _ => (Limits { sync_confirm: SYNC_CONFIRM_MAX + 1, ..base }, ConfigError::SyncConfirm),
    };
    let result = Demux::new(Config { limits: bad, select_all: true });
    assert_eq!(result.err(), Some(expected));
}

fn check_pes(bytes: &[u8]) {
    let parsed_mpeg2 = pes::parse_pes_header(bytes);
    if bytes.len() >= pes::PES_HEADER_MAX {
        assert_ne!(parsed_mpeg2, Ok(None), "header must resolve with PES_HEADER_MAX bytes");
    }
    if let Ok(Some(header)) = parsed_mpeg2 {
        assert!(usize::from(header.header_len) >= 6);
        assert!(usize::from(header.header_len) <= bytes.len());
        if let Some(pts) = header.pts {
            assert!(pts < TS_MODULUS);
        }
        if let Some(dts) = header.dts {
            assert!(dts < TS_MODULUS);
        }
        // A prefix strictly shorter than header_len must still need more bytes.
        let cut = usize::from(header.header_len).saturating_sub(1);
        if cut < bytes.len() {
            assert_eq!(pes::parse_pes_header(&bytes[..cut]), Ok(None));
        }
    }
    let parsed_mpeg1 = pes::parse_mpeg1_pes_header(bytes);
    if bytes.len() >= 6 {
        let declared_end = 6 + usize::from(u16::from_be_bytes([bytes[4], bytes[5]]));
        if bytes.len() >= declared_end {
            assert_ne!(
                parsed_mpeg1,
                Ok(None),
                "mpeg1 header must resolve once packet length present"
            );
        }
    }
    if let Ok(Some(header)) = parsed_mpeg1 {
        assert!(usize::from(header.header_len) >= 6);
        assert!(usize::from(header.header_len) <= bytes.len());
        if let Some(pts) = header.pts {
            assert!(pts < TS_MODULUS);
        }
        if let Some(dts) = header.dts {
            assert!(dts < TS_MODULUS);
        }
        let cut = usize::from(header.header_len).saturating_sub(1);
        if cut < bytes.len() {
            assert_eq!(pes::parse_mpeg1_pes_header(&bytes[..cut]), Ok(None));
        }
    }
}

fn check_packet(raw_packet: &[u8; PACKET_LEN]) {
    if let Ok(parsed) = packet::parse_packet(raw_packet) {
        assert!(usize::from(parsed.payload_start) >= 4);
        assert!(usize::from(parsed.payload_start) <= PACKET_LEN);
        assert_eq!(parsed.pid, packet::pid_of(raw_packet));
        assert!(parsed.pid < 0x2000 && parsed.scrambling < 4 && parsed.continuity < 16);
        let body = packet::payload(raw_packet, &parsed);
        assert_eq!(body.len(), PACKET_LEN - usize::from(parsed.payload_start));
        if parsed.flags & PF_PAYLOAD == 0 {
            assert!(body.is_empty());
        }
        if parsed.flags & PF_PCR != 0 {
            assert!(parsed.pcr < PCR_MODULUS);
        }
        check_pes(body);
    }
}

fn check_psi_section(section: &[u8]) {
    if psi::check_section(section).is_ok() {
        assert!(section.len() >= 12);
        assert_eq!(psi::section_total_len(section[1], section[2]), section.len());
        assert_eq!(mpegts::crc32(section), 0);
    }
    if section.len() >= 12 && section.len() <= SECTION_MAX && section[1] & 0x80 != 0 {
        let declared = psi::section_total_len(section[1], section[2]);
        if declared == section.len() {
            let mut patched = [0u8; SECTION_MAX];
            let len = section.len();
            patched[..len].copy_from_slice(section);
            let crc = mpegts::crc32(&patched[..len - 4]).to_be_bytes();
            patched[len - 4..len].copy_from_slice(&crc);
            assert!(psi::check_section(&patched[..len]).is_ok());
        }
    }
    if let Ok(rows) = psi::pat_rows(section) {
        assert_eq!(rows.len() * 4 + 12, section.len());
        for row in rows {
            let entry = psi::pat_entry(row);
            assert!(entry.pid < 0x2000);
        }
    }
    if let Ok(head) = psi::pmt_head(section) {
        assert!(head.pcr_pid < 0x2000);
        let _ = psi::registration_of(head.program_info);
        let mut streams = head.streams;
        while let Some(entry) = psi::next_es(&mut streams) {
            assert!(entry.pid < 0x2000);
            let info = psi::stream_info(entry.stream_type, entry.pid, entry.info);
            assert!(usize::from(info.dovi_len) <= psi::DOVI_BODY_MAX);
            assert!(info.hdr_wcg_idc == 0xFF || info.hdr_wcg_idc <= 3);
            let _ = mpegts::language_str(&info);
            let _ = mpegts::media_of(info.codec);
        }
        assert!(streams.is_empty());
    }
}

fn check_parsers(data: &[u8], knobs: Knobs) {
    if let Some(raw_packet) = data.first_chunk::<PACKET_LEN>() {
        check_packet(raw_packet);
    }
    if data.first().is_some_and(|&first| first != SYNC_BYTE)
        && let Some(shifted) = data.get(4..4 + PACKET_LEN)
        && let Some(raw_packet) = shifted.first_chunk::<PACKET_LEN>()
    {
        check_packet(raw_packet);
    }
    check_pes(data);
    check_psi_section(data);
    if data.len() >= 3 {
        let declared_len = psi::section_total_len(data[1], data[2]);
        if declared_len < data.len() {
            check_psi_section(&data[..declared_len]);
        }
        let pid = u16::from_be_bytes([data[1], data[2]]) & 0x1FFF;
        let info = psi::stream_info(data[0], pid, &data[3..]);
        assert!(usize::from(info.dovi_len) <= psi::DOVI_BODY_MAX);
        assert!(info.hdr_wcg_idc == 0xFF || info.hdr_wcg_idc <= 3);
        let _ = mpegts::language_str(&info);
        let _ = mpegts::media_of(info.codec);
    }
    let scan_window = &data[..data.len().min(4096)];
    let confirm = if knobs.flow & 0x10 != 0 { 1 } else { usize::from(SYNC_CONFIRM_DEFAULT) };
    let found = sync::scan(scan_window, 0, confirm, sync::ANY_SIZE, scan_window.len());
    assert!(found.at <= scan_window.len());
    if found.size.is_some() {
        // Once max candidate lookahead is present past found.at, lock must match.
        let need = found.at + sync::lookahead(confirm, PacketSize::Fec204);
        if need <= scan_window.len() {
            let prefix_found = sync::scan(&scan_window[..need], 0, confirm, sync::ANY_SIZE, need);
            assert_eq!(prefix_found, found);
        }
        if let Some(second_slice) = data.get(found.at..found.at + PACKET_LEN)
            && let Some(second_packet) = second_slice.first_chunk::<PACKET_LEN>()
        {
            check_packet(second_packet);
        }
    }
}

/// Whether `dts` lies within a step of the start of `span` on the 33 bit circle.
fn span_near(span: &Span, dts: u64) -> bool {
    let ahead = (i128::from(dts) - i128::from(span.ticks)).rem_euclid(i128::from(TS_MODULUS));
    ahead.min(i128::from(TS_MODULUS) - ahead) <= i128::from(DEFAULT_MAX_STEP)
}

/// [`Spans`] by a scan of a table in no order, to hold its answers against.
struct SpanModel {
    noted: [Span; SPAN_OPS_MAX],
    len: usize,
}

impl SpanModel {
    fn all(&self) -> impl Iterator<Item = Span> + '_ {
        self.noted[..self.len].iter().copied()
    }

    fn first(&self) -> Option<Span> {
        self.all().min_by_key(|span| span.byte)
    }

    fn at(&self, byte: u64) -> Option<Span> {
        self.all().filter(|span| span.byte <= byte).max_by_key(|span| span.byte)
    }

    fn behind(&self, byte: u64) -> Option<Span> {
        self.all().filter(|span| span.byte > byte).min_by_key(|span| span.byte)
    }

    fn note(&mut self, span: Span) {
        match self.noted[..self.len].iter_mut().find(|noted| noted.byte == span.byte) {
            Some(noted) => *noted = span,
            None => {
                self.noted[self.len] = span;
                self.len += 1;
            }
        }
    }

    fn prune_after(&mut self, byte: u64) -> Option<u64> {
        let first = self.first()?;
        self.keep(|span| span.byte <= byte || span.byte == first.byte)
    }

    /// The byte of the first that went.
    fn keep(&mut self, stays: impl Fn(&Span) -> bool) -> Option<u64> {
        let gone = self.all().filter(|span| !stays(span)).map(|span| span.byte).min();
        let mut kept = 0;
        for index in 0..self.len {
            let span = self.noted[index];
            if stays(&span) {
                self.noted[kept] = span;
                kept += 1;
            }
        }
        self.len = kept;
        gone
    }

    fn around(&self, ns: u64) -> Option<(Span, Option<u64>)> {
        let begun = self.all().filter(|span| i128::from(span.start()) <= i128::from(ns));
        let span = begun.max_by_key(|span| span.byte).or_else(|| self.first())?;
        Some((span, self.behind(span.byte).map(|next| next.byte)))
    }

    fn line(&self, byte: u64, dts: u64) -> Option<Span> {
        let span = self.at(byte)?;
        let Some(next) = self.behind(byte) else { return Some(span) };
        if byte <= next.from || !span_near(&next, dts) {
            return Some(span);
        }
        let (from, to) = (i128::from(span.start()), i128::from(next.start()));
        let due =
            from + (to - from) * i128::from(byte - span.byte) / i128::from(next.byte - span.byte);
        let off = |candidate: &Span| (i128::from(candidate.time(dts)) - due).abs();
        Some(if off(&next) < off(&span) { next } else { span })
    }

    fn again(&self, byte: u64, dts: u64, last: u64, upto: u64, jumped: bool) -> Option<Span> {
        let near = || self.all().filter(|span| span.byte > last && span_near(span, dts));
        let started = near().filter(|span| span.byte <= byte).max_by_key(|span| span.byte);
        if started.is_some() || !jumped {
            return started;
        }
        let sooner = near().filter(|span| span.byte > byte && span.byte <= upto);
        sooner.min_by_key(|span| span.byte).or_else(|| self.at(byte))
    }

    fn break_at(&self, byte: u64, dts: u64, shift: Option<i64>) -> Option<Span> {
        let span = self.line(byte, dts).filter(|span| span_near(span, dts))?;
        let other = self.first() != Some(span)
            && byte.abs_diff(span.byte) <= 256 << 10
            && shift != Some(span.shift_ns);
        (span.byte == byte || other).then_some(span)
    }
}

/// Eight bytes an op, a span noted or the table cut, then every question asked of both.
fn check_span_ops(data: &[u8], spans: &mut Spans) {
    spans.clear();
    let empty = Span { byte: 0, from: 0, ticks: 0, shift_ns: 0 };
    let mut model = SpanModel { noted: [empty; SPAN_OPS_MAX], len: 0 };
    // Few places and times, so that they meet. Half a second and about a kilobyte apart.
    let place = |low: u8, high: u8| u64::from(u16::from_le_bytes([low, high]) & 0x3FF) * 1009;
    let ticks_of = |half_seconds: u8| i64::from(half_seconds as i8) * 45_000;
    for op in data.as_chunks::<8>().0.iter().take(SPAN_OPS_MAX) {
        let &[kind, low, high, back, ticks, start, probe, stamp] = op;
        let byte = place(low, high);
        if kind & 7 == 0 {
            let gone = spans.prune_after(byte).map(|span| span.byte);
            assert_eq!(gone, model.prune_after(byte));
        } else if kind & 7 == 1 {
            let from = place(back, start);
            let shift = model.at(place(probe, high >> 2)).map_or(0, |span| span.shift_ns);
            let stays =
                |span: &Span| span.byte <= from || span.byte > byte || span.shift_ns == shift;
            let gone = spans.drop_passed(from, byte, shift).map(|span| span.byte);
            assert_eq!(gone, model.keep(stays));
        } else {
            let wraps = i64::from(kind >> 3 & 1) * TS_MODULUS as i64;
            let ticks = ticks_of(ticks) + wraps;
            let span = Span {
                byte,
                from: byte.saturating_sub(u64::from(back) * 512),
                ticks,
                shift_ns: ticks_ns(ticks) - i64::from(start as i8) * 1_000_000_000,
            };
            spans.note(span);
            model.note(span);
        }
        assert_eq!(spans.len(), model.len);
        let dts = ticks_of(stamp).rem_euclid(TS_MODULUS as i64) as u64;
        let (asked, last) = (place(probe, high >> 2), place(back, kind >> 6));
        for asked in [asked, byte] {
            assert_eq!(spans.at(asked), model.at(asked));
            assert_eq!(spans.line(asked, dts), model.line(asked, dts));
            for jumped in [false, true] {
                assert_eq!(
                    spans.again((asked, dts), Some(last), byte, jumped),
                    model.again(asked, dts, last, byte, jumped)
                );
            }
            let shift = model.at(last).map(|span| span.shift_ns);
            assert_eq!(spans.break_at(asked, dts, shift), model.break_at(asked, dts, shift));
            assert_eq!(spans.break_at(asked, dts, None), model.break_at(asked, dts, None));
        }
        let ns = u64::from(probe) * 500_000_000;
        assert_eq!(spans.around(ns), model.around(ns));
    }
    spans.clear();
}

fn check_time(data: &[u8], spans: &mut Spans) {
    let mut cursor = data;
    let take_u64 = |slice: &mut &[u8]| -> Option<u64> {
        let (head, rest) = slice.split_first_chunk::<8>()?;
        *slice = rest;
        Some(u64::from_le_bytes(*head))
    };
    let Some(seed_a) = take_u64(&mut cursor) else { return };
    let seed_b = take_u64(&mut cursor).unwrap_or(seed_a.rotate_left(17));
    let seed_c = take_u64(&mut cursor).unwrap_or(!seed_b);

    let raw_mod = match seed_a & 0x07 {
        0 => 0,
        1 => 1,
        2 => 3,
        3 => 7,
        4 => TS_MODULUS,
        5 => PCR_MODULUS,
        6 => u64::MAX,
        _ => seed_b,
    };
    let clamped_mod = raw_mod.clamp(2, 1u64 << 48);
    let mut unwrapper = Unwrapper::new(raw_mod, seed_c);
    unwrapper.prime(seed_a as i64);
    for step_index in 0..6 {
        let raw = take_u64(&mut cursor).unwrap_or(seed_b.wrapping_add(step_index * 90_000));
        let unwrapped = unwrapper.unwrap(raw);
        assert_eq!(unwrapped.ticks.rem_euclid(clamped_mod as i64) as u64, raw % clamped_mod);
        assert_eq!(unwrapper.last(), Some(unwrapped.ticks));
    }
    unwrapper.reset();
    assert_eq!(unwrapper.last(), None);

    let floor = seed_a as i64;
    let raw_ts = seed_b;
    let aligned = congruent(floor, raw_ts);
    assert!(aligned >= floor);
    if aligned < i64::MAX {
        assert_eq!(aligned.rem_euclid(TS_MODULUS as i64) as u64, raw_ts % TS_MODULUS);
        assert!(aligned - floor < TS_MODULUS as i64);
    }

    let pcr_ticks = pcr_to_90k(seed_c);
    assert!(pcr_ticks <= seed_c && seed_c - pcr_ticks * 300 < 300);
    let tick_lo = (seed_a as i64).min(seed_b as i64);
    let tick_hi = (seed_a as i64).max(seed_b as i64);
    assert!(ticks_ns(tick_lo) <= ticks_ns(tick_hi));

    // Extreme spans verify overflow safety and monotonicity of Span::since.
    let extreme_spans = [
        Span { byte: 0, from: 0, ticks: i64::MIN, shift_ns: i64::MAX },
        Span { byte: seed_a.max(1), from: 0, ticks: seed_b as i64, shift_ns: seed_c as i64 },
        Span { byte: u64::MAX, from: 0, ticks: i64::MAX, shift_ns: i64::MIN },
    ];
    let ns_lo = seed_b.min(seed_c);
    let ns_hi = seed_b.max(seed_c);
    spans.clear();
    for span in extreme_spans {
        let _ = span.time(seed_b);
        assert!(span.since(ns_lo) <= span.since(ns_hi));
        assert!(span.since(0) <= span.since(u64::MAX));
        spans.note(span);
    }
    assert!(spans.len() <= SPANS_MAX);
    // Same-byte replacement must preserve len and overwrite the entry.
    let len_before = spans.len();
    let replacement = Span { byte: 0, from: 0, ticks: 1234, shift_ns: 0 };
    spans.note(replacement);
    assert_eq!(spans.len(), len_before);
    assert_eq!(spans.at(0), Some(replacement));
    if let Some((found, Some(next_byte))) = spans.around(seed_b) {
        assert!(next_byte > found.byte);
    }
    assert!(spans.around(u64::MAX).is_some());
    assert!(spans.around(i64::MAX as u64 + 1).is_some());
    if let Some(found) = spans.again((seed_c, seed_b), Some(seed_a), u64::MAX, seed_a & 1 != 0) {
        assert_eq!(spans.at(found.byte), Some(found));
    }
    let _ = spans.break_at(seed_c, seed_b, Some(seed_a as i64));
    let _ = spans.line(u64::MAX - 1, seed_b);

    // Realistic multi-span table exercises line() interpolation (byte > next.from && next.near).
    spans.clear();
    let first = Span { byte: 0, from: 0, ticks: 90_000, shift_ns: 0 };
    let second = Span { byte: 1000, from: 900, ticks: 180_000, shift_ns: -500_000_000 };
    let third = Span { byte: 5000, from: 4900, ticks: 270_000, shift_ns: -1_000_000_000 };
    spans.note(first);
    spans.note(second);
    spans.note(third);
    let interp_byte = 901 + (seed_a % 99);
    let interp_dts = (180_000 + (seed_b % 90_000)) % TS_MODULUS;
    let chosen = spans.line(interp_byte, interp_dts);
    assert!(chosen == Some(first) || chosen == Some(second));
    if let Some((found, Some(next_byte))) = spans.around(seed_c % 5_000_000_000) {
        assert!(next_byte > found.byte);
    }
    spans.clear();
    assert!(spans.is_empty());

    // Heard ignores non-increasing byte offsets and keeps broke => since consistent.
    let mut heard = Heard::default();
    let stamp_a = seed_a % TS_MODULUS;
    let stamp_b = seed_b % TS_MODULUS;
    let stamp_c = seed_c % TS_MODULUS;
    heard.on(100, stamp_a);
    let broke_before = heard.broke(0, 100);
    heard.on(50, (stamp_a + 20 * 90_000) % TS_MODULUS);
    assert_eq!(heard.broke(0, 100), broke_before);
    heard.on(200, stamp_b);
    heard.on(300, stamp_c);
    if heard.broke(100, 300) {
        assert!(heard.since(100));
    }
    assert!(!heard.broke(300, 200));

    // Mark::held verifies congruence, monotonic decode time, and last_state update.
    let base_ticks = (seed_a % TS_MODULUS) as i64;
    let first_mark = Mark { byte: 0, ticks: base_ticks, ns: 0, shift_ns: 0, stretch: 1 };
    let now_mark =
        Mark { byte: 1000, ticks: base_ticks + 90_000, ns: 1_000_000_000, shift_ns: 0, stretch: 1 };
    let prev_decode = base_ticks - 9_000;
    let mut last_state = (1u32, prev_decode);
    let held_dts = (seed_a.wrapping_add(seed_b % 90_000)) % TS_MODULUS;
    let held_pts = (held_dts + 3600) % TS_MODULUS;
    if let Some((decode, present)) =
        first_mark.held(now_mark, (held_dts, held_pts), &mut last_state)
    {
        assert_eq!(decode.rem_euclid(TS_MODULUS as i64) as u64, held_dts % TS_MODULUS);
        assert_eq!(present.rem_euclid(TS_MODULUS as i64) as u64, held_pts % TS_MODULUS);
        assert_eq!(last_state, (1, decode));
        assert!(decode >= prev_decode);
    }
}

struct SynthBuilder<'a> {
    out: &'a mut Vec<u8>,
    size: PacketSize,
    cc: [u8; 32],
    packet_counter: u32,
}

const SYNTH_PIDS: [u16; 16] = [
    PID_PAT, 0x0020, 0x0021, 0x0100, 0x0101, 0x0102, 0x0103, 0x0104, 0x0105, 0x0106, 0x0107,
    0x0108, 0x0109, 0x1000, 0x1001, PID_NULL,
];

const SYNTH_TYPES: [u8; 17] = [
    0x01, 0x02, 0x03, 0x05, 0x06, 0x0F, 0x10, 0x11, 0x15, 0x1B, 0x24, 0x81, 0x87, 0xC1, 0xC2, 0xCF,
    0xDB,
];

impl<'a> SynthBuilder<'a> {
    fn new(out: &'a mut Vec<u8>, size: PacketSize) -> Self {
        out.clear();
        Self { out, size, cc: [0; 32], packet_counter: 0 }
    }

    fn pid_cc(&mut self, pid_slot: usize, advance: bool) -> u8 {
        let slot = pid_slot % self.cc.len();
        let current = self.cc[slot];
        if advance {
            self.cc[slot] = (current + 1) & 0x0F;
        }
        current
    }

    fn emit_raw(&mut self, packet: &[u8; PACKET_LEN]) {
        if self.out.len() + framed_len(self.size) > SYNTH_MAX_BYTES {
            return;
        }
        match self.size {
            PacketSize::Ts188 => self.out.extend_from_slice(packet),
            PacketSize::M2ts192 => {
                let arrival = self.packet_counter.wrapping_mul(1500) & 0x3FFF_FFFF;
                self.out.extend_from_slice(&arrival.to_be_bytes());
                self.out.extend_from_slice(packet);
            }
            PacketSize::Fec204 => {
                self.out.extend_from_slice(packet);
                self.out.extend_from_slice(&[0u8; 16]);
            }
        }
        self.packet_counter = self.packet_counter.wrapping_add(1);
    }

    fn build_packet(
        &mut self,
        pid_slot: usize,
        unit_start: bool,
        af_flags: u8,
        pcr: Option<u64>,
        payload: &[u8],
        scrambling: u8,
    ) -> [u8; PACKET_LEN] {
        let pid = SYNTH_PIDS[pid_slot % SYNTH_PIDS.len()];
        let has_payload = !payload.is_empty();
        let cc = self.pid_cc(pid_slot, has_payload);
        let mut raw = [0xFFu8; PACKET_LEN];
        raw[0] = SYNC_BYTE;
        raw[1] = (u8::from(unit_start) << 6) | ((pid >> 8) as u8 & 0x1F);
        raw[2] = pid as u8;
        let need_af = af_flags != 0 || pcr.is_some() || payload.len() < 184;
        if !need_af {
            raw[3] = ((scrambling & 0x03) << 6) | 0x10 | cc;
            raw[4..188].copy_from_slice(&payload[..184]);
            return raw;
        }
        let af_total = if has_payload { 184 - payload.len() } else { 184 };
        raw[3] = ((scrambling & 0x03) << 6) | 0x20 | (u8::from(has_payload) << 4) | cc;
        raw[4] = (af_total - 1) as u8;
        if af_total > 1 {
            raw[5] = af_flags | if pcr.is_some() { 0x10 } else { 0 };
        }
        if let Some(pcr_val) = pcr
            && af_total >= 8
        {
            let base = pcr_val / 300;
            let ext = pcr_val % 300;
            raw[6] = (base >> 25) as u8;
            raw[7] = (base >> 17) as u8;
            raw[8] = (base >> 9) as u8;
            raw[9] = (base >> 1) as u8;
            raw[10] = (((base & 1) as u8) << 7) | 0x7E | (ext >> 8) as u8;
            raw[11] = ext as u8;
        }
        if has_payload {
            let start = 4 + af_total;
            raw[start..start + payload.len()].copy_from_slice(payload);
        }
        raw
    }

    fn emit_section(&mut self, pid_slot: usize, section: &[u8], pointer_pad: usize) {
        let mut first = [0xFFu8; 184];
        let pad = pointer_pad.min(16);
        first[0] = pad as u8;
        let room = 184 - 1 - pad;
        let take = section.len().min(room);
        first[1 + pad..1 + pad + take].copy_from_slice(&section[..take]);
        let packet = self.build_packet(pid_slot, true, 0, None, &first, 0);
        self.emit_raw(&packet);
        for chunk in section[take..].chunks(184) {
            let mut cont = [0xFFu8; 184];
            cont[..chunk.len()].copy_from_slice(chunk);
            let cont_packet = self.build_packet(pid_slot, false, 0, None, &cont, 0);
            self.emit_raw(&cont_packet);
        }
    }

    fn emit_pes(&mut self, pid_slot: usize, af_flags: u8, pes_data: &[u8], split_first: usize) {
        let first_len = if split_first > 0 {
            split_first.min(pes_data.len()).min(180)
        } else {
            pes_data.len().min(180)
        };
        let head_packet =
            self.build_packet(pid_slot, true, af_flags, None, &pes_data[..first_len], 0);
        self.emit_raw(&head_packet);
        for chunk in pes_data[first_len..].chunks(184) {
            let cont_packet = self.build_packet(pid_slot, false, 0, None, chunk, 0);
            self.emit_raw(&cont_packet);
        }
    }
}

fn finish_psi_section(section: &mut Vec<u8>) {
    let length = section.len() - 3 + 4;
    section[1] = 0xB0 | ((length >> 8) as u8 & 0x0F);
    section[2] = length as u8;
    let crc = mpegts::crc32(section);
    section.extend_from_slice(&crc.to_be_bytes());
}

fn encode_stamp(prefix: u8, value: u64) -> [u8; 5] {
    [
        (prefix << 4) | (((value >> 30) as u8 & 0x07) << 1) | 1,
        (value >> 22) as u8,
        (((value >> 15) as u8) << 1) | 1,
        (value >> 7) as u8,
        ((value as u8) << 1) | 1,
    ]
}

fn build_descriptor(selector: u8, out: &mut Vec<u8>) {
    match selector % 13 {
        0 => out.extend_from_slice(&[0x05, 0x04, b'A', b'C', b'-', b'3']),
        1 => out.extend_from_slice(&[0x05, 0x04, b'E', b'A', b'C', b'3']),
        2 => out.extend_from_slice(&[0x0A, 0x04, b'e', b'n', b'g', 0x01]),
        3 => out.extend_from_slice(&[0x0F, 0x04, b'a', b'c', b'3', b'd']),
        4 => out.extend_from_slice(&[0x0F, 0x04, b'e', b'c', b'3', b'd']),
        5 => out
            .extend_from_slice(&[0x26, 0x09, 0x01, 0x00, 0xFF, b'I', b'D', b'3', b' ', 0x00, 0x0F]),
        6 => out.extend_from_slice(&[
            0x26, 0x0D, 0xFF, 0xFF, b'I', b'D', b'3', b' ', 0xFF, b'I', b'D', b'3', b' ', 0x00,
            0x0F,
        ]),
        7 => out.extend_from_slice(&[0x56, 0x05, b's', b'w', b'e', 0x09, 0x00]),
        8 => out.extend_from_slice(&[0x59, 0x08, b'f', b'r', b'a', 0x10, 0x00, 0x01, 0x00, 0x02]),
        9 => out.extend_from_slice(&[0x6A, 0x01, 0x00]),
        10 => out.extend_from_slice(&[0x7A, 0x01, 0x00]),
        11 => out.extend_from_slice(&[
            0xB0, 0x05, 0x01, 0x00, 0x10, 0x35, 0x40, 0x38, 0x0D, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0x02,
        ]),
        // Truncated descriptor length to trigger SF_DESCRIPTORS_TRUNCATED.
        _ => out.extend_from_slice(&[0x0A, 0x20, b'd', b'e', b'u']),
    }
}

fn synthesize_ts(
    input: &[u8],
    out: &mut Vec<u8>,
    sec: &mut Vec<u8>,
    desc: &mut Vec<u8>,
    pes_buf: &mut Vec<u8>,
) {
    let first = input.first().copied().unwrap_or(0);
    let initial_size = match first % 3 {
        0 => PacketSize::Ts188,
        1 => PacketSize::M2ts192,
        _ => PacketSize::Fec204,
    };
    let mut builder = SynthBuilder::new(out, initial_size);
    let mut cursor = input.get(1..).unwrap_or(&[]);

    for _ in 0..4 {
        let null_pkt = builder.build_packet(15, false, 0, None, &[], 0);
        builder.emit_raw(&null_pkt);
    }

    let mut did_debt_burst = false;

    for _ in 0..SYNTH_MAX_OPS {
        if cursor.len() < 4 || builder.out.len() + 204 >= SYNTH_MAX_BYTES {
            break;
        }
        let op = cursor[0];
        let arg_a = cursor[1];
        let arg_b = cursor[2];
        let arg_c = cursor[3];
        cursor = &cursor[4..];

        match op & 0x0F {
            0 => {
                // Valid-CRC PAT with up to 10 programs, optional network PID and shared PMT PIDs.
                sec.clear();
                let current = u8::from(arg_c & 0x01 != 0);
                let version = (arg_a >> 3) & 0x1F;
                let sec_num = if arg_c & 0x80 != 0 { 1 } else { 0 };
                sec.extend_from_slice(&[
                    TABLE_ID_PAT,
                    0,
                    0,
                    0,
                    arg_a & 0x03,
                    0xC0 | (version << 1) | current,
                    sec_num,
                    sec_num,
                ]);
                let rows = if arg_c & 0x08 != 0 {
                    usize::from(arg_b & 0x07) + 3
                } else {
                    usize::from(arg_b & 0x03) + 1
                };
                for row_index in 0..rows {
                    let prog_num = if row_index == 0 && arg_c & 0x40 != 0 {
                        0u16
                    } else {
                        (row_index as u16) + 1
                    };
                    let pmt_pid = if arg_c & 0x20 != 0 {
                        0x1000
                    } else {
                        SYNTH_PIDS[1 + ((usize::from(arg_b) + row_index) % 14)]
                    };
                    sec.extend_from_slice(&[
                        (prog_num >> 8) as u8,
                        prog_num as u8,
                        0xE0 | ((pmt_pid >> 8) as u8 & 0x1F),
                        pmt_pid as u8,
                    ]);
                }
                finish_psi_section(sec);
                builder.emit_section(0, sec, usize::from(arg_c & 0x06));
            }
            1 => {
                // Valid-CRC PMT with up to 10 streams, Sample-AES, DoVi, HEVC, DVB, ID3, PID moves.
                sec.clear();
                let prog_num = u16::from(arg_a & 0x03) + 1;
                let version = (arg_a >> 3) & 0x1F;
                let pmt_slot = 1 + (usize::from(arg_b) % 14);
                let pcr_pid = SYNTH_PIDS[1 + (usize::from(arg_c) % 15)];
                sec.extend_from_slice(&[
                    TABLE_ID_PMT,
                    0,
                    0,
                    (prog_num >> 8) as u8,
                    prog_num as u8,
                    0xC1 | (version << 1),
                    0,
                    0,
                    0xE0 | ((pcr_pid >> 8) as u8 & 0x1F),
                    pcr_pid as u8,
                ]);
                desc.clear();
                if arg_c & 0x10 != 0 {
                    build_descriptor(arg_b, desc);
                }
                sec.extend_from_slice(&[0xF0 | ((desc.len() >> 8) as u8 & 0x0F), desc.len() as u8]);
                sec.extend_from_slice(desc);
                let streams = if arg_c & 0x08 != 0 {
                    usize::from(arg_b & 0x07) + 3
                } else {
                    usize::from(arg_b & 0x03) + 1
                };
                for stream_index in 0..streams {
                    let stream_type =
                        SYNTH_TYPES[(usize::from(arg_c) + stream_index) % SYNTH_TYPES.len()];
                    let es_pid = SYNTH_PIDS[3 + ((usize::from(arg_a) + stream_index) % 10)];
                    desc.clear();
                    build_descriptor(arg_c.wrapping_add(stream_index as u8), desc);
                    sec.push(stream_type);
                    sec.extend_from_slice(&[0xE0 | ((es_pid >> 8) as u8 & 0x1F), es_pid as u8]);
                    sec.extend_from_slice(&[
                        0xF0 | ((desc.len() >> 8) as u8 & 0x0F),
                        desc.len() as u8,
                    ]);
                    sec.extend_from_slice(desc);
                }
                finish_psi_section(sec);
                builder.emit_section(pmt_slot, sec, 0);
            }
            2..=4 => {
                // Unbounded PES (2), bounded/oversize/truncated PES (3), split-header PES (4).
                let pid_slot = 3 + (usize::from(arg_a) % 10);
                let stream_id = match arg_b & 0x03 {
                    0 => 0xE0,
                    1 => 0xC0,
                    2 => 0xBD,
                    _ => 0xFD,
                };
                let pts = u64::from(arg_a) * 9000 + u64::from(arg_c) * 300;
                let dts = pts.saturating_sub(3600);
                let payload_len = match op & 0x0F {
                    3 => usize::from(arg_c & 0x3F) + 1,
                    _ => usize::from(arg_c) + 20,
                };
                let bounded = (op & 0x0F) == 3;
                pes_buf.clear();
                let mut optional = [0u8; 10];
                let (pts_dts_flags, opt_len) = match (arg_b >> 2) & 0x03 {
                    0 => (0x00u8, 0usize),
                    1 => {
                        optional[..5].copy_from_slice(&encode_stamp(0b0010, pts));
                        (0x80, 5)
                    }
                    2 => {
                        optional[..5].copy_from_slice(&encode_stamp(0b0011, pts));
                        optional[5..10].copy_from_slice(&encode_stamp(0b0001, dts));
                        (0xC0, 10)
                    }
                    _ => (0x40, 0),
                };
                // When op == 3 and arg_b bit 6 is set, declare oversize length for PesTooLarge
                // or oversized bounded length followed by early restart for PesTruncated.
                let pes_len = if !bounded {
                    0
                } else if arg_b & 0x40 != 0 {
                    if arg_c & 0x80 != 0 { 60_000 } else { 300 }
                } else {
                    3 + opt_len + payload_len
                };
                let flag_byte = 0x80 | ((arg_b & 0x30) >> 2) | (arg_b & 0x04);
                pes_buf.extend_from_slice(&[
                    0,
                    0,
                    1,
                    stream_id,
                    (pes_len >> 8) as u8,
                    pes_len as u8,
                    flag_byte,
                    pts_dts_flags,
                    opt_len as u8,
                ]);
                pes_buf.extend_from_slice(&optional[..opt_len]);
                pes_buf.resize(pes_buf.len() + payload_len, arg_a);
                let af_flags = if arg_b & 0x80 != 0 { 0xC0 } else { 0x00 };
                let split_first = if (op & 0x0F) == 4 { 1 + usize::from(arg_c & 0x07) } else { 0 };
                builder.emit_pes(pid_slot, af_flags, pes_buf, split_first);
                // Optional mid-PES continuity break to trigger UF_CORRUPT.
                if (op & 0x0F) == 2 && arg_c & 0x80 != 0 {
                    let cc_slot = pid_slot % builder.cc.len();
                    builder.cc[cc_slot] = (builder.cc[cc_slot] + 2) & 0x0F;
                    let cont = builder.build_packet(pid_slot, false, 0, None, &[0x5A; 64], 0);
                    builder.emit_raw(&cont);
                }
            }
            5 => {
                // Padding (0xBE), headerless (0xBF), or bad start code PES.
                let pid_slot = 3 + (usize::from(arg_a) % 10);
                let stream_id = match arg_b & 0x03 {
                    0 => 0xBE,
                    1 => 0xBF,
                    _ => 0xE0,
                };
                let start = if arg_b & 0x04 != 0 { [0u8, 0, 2] } else { [0u8, 0, 1] };
                pes_buf.clear();
                pes_buf.extend_from_slice(&start);
                pes_buf.extend_from_slice(&[stream_id, 0, 8, 0x40, 0, 0, 1, 2, 3, 4, 5]);
                builder.emit_pes(pid_slot, 0, pes_buf, 0);
            }
            6 => {
                // PCR packet with optional discontinuity or invalid extension.
                let pid_slot = 1 + (usize::from(arg_a) % 14);
                let base = (u64::from(arg_b) << 25) | (u64::from(arg_c) << 9);
                let pcr_val = (base % TS_MODULUS) * 300 + u64::from(arg_a);
                let af_flags = if arg_c & 0x01 != 0 { 0x80 } else { 0x00 };
                let mut pkt =
                    builder.build_packet(pid_slot, false, af_flags, Some(pcr_val), &[], 0);
                if arg_c & 0x02 != 0 {
                    pkt[10] |= 0x01;
                    pkt[11] = 0xFF;
                }
                builder.emit_raw(&pkt);
            }
            7 => {
                // Duplicate packet (exact 2x/3x or mutated payload for ContinuityLoss).
                let pid_slot = 3 + (usize::from(arg_a) % 10);
                let body = [arg_b; 184];
                let mut pkt = builder.build_packet(pid_slot, false, 0, None, &body, 0);
                builder.emit_raw(&pkt);
                if arg_c & 0x01 != 0 {
                    pkt[180] ^= 0xFF;
                }
                builder.emit_raw(&pkt);
                if arg_c & 0x02 != 0 {
                    builder.emit_raw(&pkt);
                }
            }
            8 => {
                // Scrambled, TEI, or invalid adaptation length packet.
                let pid_slot = 3 + (usize::from(arg_a) % 10);
                let body = [arg_b; 180];
                let mut pkt =
                    builder.build_packet(pid_slot, true, 0, None, &body, (arg_c & 0x03).max(1));
                if arg_c & 0x04 != 0 {
                    pkt[1] |= 0x80;
                }
                if arg_c & 0x08 != 0 {
                    pkt[3] = (pkt[3] & 0xCF) | 0x30;
                    pkt[4] = 200;
                }
                builder.emit_raw(&pkt);
            }
            9 => {
                // Back-to-back sections or pointer_field > 0 completing a split prior section.
                sec.clear();
                sec.extend_from_slice(&[
                    TABLE_ID_PAT,
                    0,
                    0,
                    0,
                    1,
                    0xC1 | ((arg_a & 0x1F) << 1),
                    0,
                    0,
                    0,
                    1,
                    0xF0,
                    0x00,
                ]);
                finish_psi_section(sec);
                let first_len = sec.len();
                if arg_c & 0x01 != 0 {
                    // Split first PAT across packet 1 tail and packet 2 pointer_field prefix.
                    let split = 8usize;
                    let mut pkt1 = [0xFFu8; 184];
                    pkt1[0] = (183 - split) as u8;
                    pkt1[184 - split..184].copy_from_slice(&sec[..split]);
                    let raw1 = builder.build_packet(0, true, 0, None, &pkt1, 0);
                    builder.emit_raw(&raw1);

                    let tail_len = first_len - split;
                    let mut pkt2 = [0xFFu8; 184];
                    pkt2[0] = tail_len as u8;
                    pkt2[1..1 + tail_len].copy_from_slice(&sec[split..]);
                    sec[5] = 0xC1 | (((arg_a.wrapping_add(1)) & 0x1F) << 1);
                    let crc = mpegts::crc32(&sec[..first_len - 4]).to_be_bytes();
                    sec[first_len - 4..first_len].copy_from_slice(&crc);
                    pkt2[1 + tail_len..1 + tail_len + first_len].copy_from_slice(sec);
                    let raw2 = builder.build_packet(0, true, 0, None, &pkt2, 0);
                    builder.emit_raw(&raw2);
                } else {
                    let mut double = [0xFFu8; 184];
                    double[0] = 0;
                    double[1..1 + first_len].copy_from_slice(sec);
                    sec[5] = 0xC1 | (((arg_a.wrapping_add(1)) & 0x1F) << 1);
                    let crc = mpegts::crc32(&sec[..first_len - 4]).to_be_bytes();
                    sec[first_len - 4..first_len].copy_from_slice(&crc);
                    double[1 + first_len..1 + 2 * first_len].copy_from_slice(sec);
                    let pkt = builder.build_packet(0, true, 0, None, &double, 0);
                    builder.emit_raw(&pkt);
                }
            }
            10 => {
                // Pack 11 back-to-back PATs per packet across 24 packets (> TABLE_WORK_ALLOWANCE).
                if did_debt_burst {
                    continue;
                }
                did_debt_burst = true;
                for pkt_idx in 0..24u16 {
                    let mut body = [0xFFu8; 184];
                    body[0] = 0;
                    let mut pos = 1usize;
                    for sec_idx in 0..11u16 {
                        let seq = pkt_idx * 11 + sec_idx;
                        let version = ((u16::from(arg_a) + seq) & 0x1F) as u8;
                        sec.clear();
                        sec.extend_from_slice(&[
                            TABLE_ID_PAT,
                            0,
                            0,
                            (seq >> 8) as u8,
                            seq as u8,
                            0xC1 | (version << 1),
                            0,
                            0,
                            0,
                            1,
                            0xF0,
                            (seq & 0x03) as u8,
                        ]);
                        finish_psi_section(sec);
                        body[pos..pos + sec.len()].copy_from_slice(sec);
                        pos += sec.len();
                    }
                    let pkt = builder.build_packet(0, true, 0, None, &body, 0);
                    builder.emit_raw(&pkt);
                }
            }
            11 => {
                // Map PID 0x1000 listed as an ES PID triggers PidConflict.
                sec.clear();
                sec.extend_from_slice(&[
                    TABLE_ID_PMT,
                    0,
                    0,
                    0,
                    1,
                    0xC1 | ((arg_a & 0x1F) << 1),
                    0,
                    0,
                    0xFF,
                    0xFF,
                    0xF0,
                    0x00,
                    0x1B,
                    0xF0,
                    0x00,
                    0xF0,
                    0x00,
                ]);
                finish_psi_section(sec);
                builder.emit_section(13, sec, 0);
            }
            12 => {
                let junk_len = usize::from(arg_a & 0x3F) + 1;
                if builder.out.len() + junk_len <= SYNTH_MAX_BYTES {
                    builder.out.resize(builder.out.len() + junk_len, arg_b);
                }
            }
            13 => {
                let null_pkt = builder.build_packet(15, false, 0, None, &[], 0);
                builder.emit_raw(&null_pkt);
            }
            14 => {
                let slot = (3 + usize::from(arg_a) % 10) % builder.cc.len();
                builder.cc[slot] = (builder.cc[slot] + 1 + (arg_b & 0x03)) & 0x0F;
            }
            _ => {
                builder.size = match arg_a % 3 {
                    0 => PacketSize::Ts188,
                    1 => PacketSize::M2ts192,
                    _ => PacketSize::Fec204,
                };
            }
        }
    }
}

#[derive(Clone, Copy)]
struct EventContext {
    base_offset: u64,
    max_offset: u64,
    max_pes_bytes: usize,
    select_policy: u8,
    select_salt: u8,
    explicit_select_used: bool,
}

fn record_event(
    digest: &mut Digest,
    event: Event<'_>,
    context: EventContext,
    hint: &mut SeekHint,
    select_batch: &mut SelectBatch,
    time_tracker: Option<&mut TimeTracker>,
    pid_offsets: Option<&mut PidOffsets>,
) {
    digest.event_count += 1;
    let hasher = &mut digest.hash;
    match event {
        Event::Pat { transport_stream_id, version, programs } => {
            hasher.write_u64(1);
            hasher.write_u64(u64::from(transport_stream_id));
            hasher.write_u64(u64::from(version));
            hasher.write_u64(programs.len() as u64);
            for (prog_index, program) in programs.iter().enumerate() {
                assert_ne!(program.number, 0, "PAT program number 0 is reserved for network PID");
                assert!(psi::pid_is_assignable(program.pmt_pid));
                for earlier in &programs[..prog_index] {
                    assert_ne!(earlier.number, program.number, "duplicate PAT program number");
                }
                if !program.mapped {
                    assert_eq!(program.pcr_pid, PID_NULL);
                }
                hasher.write_u64(u64::from(program.number));
                hasher.write_u64(u64::from(program.pmt_pid));
                hasher.write_u64(u64::from(program.pcr_pid));
                hasher.write_u64(u64::from(program.version));
                hasher.write_u64(u64::from(program.mapped));
                hasher.write_u64(u64::from(program.registration));
            }
            digest.most_programs = digest.most_programs.max(programs.len());
            digest.pat_count += 1;
            digest.last_pat_tsid = Some(transport_stream_id);
        }
        Event::Pmt { program, streams } => {
            hasher.write_u64(2);
            hasher.write_u64(u64::from(program.number));
            hasher.write_u64(u64::from(program.pmt_pid));
            hasher.write_u64(u64::from(program.version));
            hasher.write_u64(u64::from(program.pcr_pid));
            hasher.write_u64(u64::from(program.registration));
            hasher.write_u64(streams.len() as u64);
            for (stream_index, stream) in streams.iter().enumerate() {
                assert!(psi::pid_is_assignable(stream.pid));
                assert!(usize::from(stream.dovi_len) <= psi::DOVI_BODY_MAX);
                assert!(stream.hdr_wcg_idc == 0xFF || stream.hdr_wcg_idc <= 3);
                hasher.write_u64(u64::from(stream.pid));
                hasher.write_u64(u64::from(stream.stream_type));
                hasher.write_u64(stream.codec as u64);
                hasher.write_u64(stream.encryption as u64);
                hasher.write_u64(u64::from(stream.registration));
                hasher.write_bytes(&stream.language);
                hasher.write_u64(u64::from(stream.audio_type));
                hasher.write_u64(u64::from(stream.subtitling_type));
                hasher.write_u64(u64::from(stream.composition_page));
                hasher.write_u64(u64::from(stream.ancillary_page));
                hasher.write_u64(u64::from(stream.flags));
                let dovi_len = usize::from(stream.dovi_len);
                hasher.write_u64(dovi_len as u64);
                hasher.write_bytes(&stream.dovi[..dovi_len]);
                hasher.write_u64(u64::from(stream.hdr_wcg_idc));
                if hint.first_pes_pid.is_none() && psi::carries_pes(stream.stream_type) {
                    hint.first_pes_pid = Some(stream.pid);
                }
                if context.select_policy == 0 {
                    let enable = stream_index == 0
                        || ((stream.pid
                            ^ u16::from(program.version)
                            ^ u16::from(context.select_salt))
                            & 1
                            == 0);
                    select_batch.push(stream.pid, enable);
                }
            }
            digest.most_streams = digest.most_streams.max(streams.len());
            digest.pmt_count += 1;
        }
        Event::Pcr { pid, pcr, discontinuity, offset, arrival } => {
            assert!(pcr < PCR_MODULUS);
            assert!(offset >= context.base_offset && offset <= context.max_offset);
            let rel_offset = offset - context.base_offset;
            if let Some(ats) = arrival {
                assert!(ats < ARRIVAL_MODULUS);
                digest.saw_arrival_some = true;
            } else {
                digest.saw_arrival_none = true;
            }
            if let Some(tracker) = time_tracker {
                tracker.on_pcr(pcr, discontinuity);
            }
            hasher.write_u64(3);
            hasher.write_u64(u64::from(pid));
            hasher.write_u64(pcr);
            hasher.write_u64(u64::from(discontinuity));
            hasher.write_u64(rel_offset);
            hasher.write_u64(arrival.map_or(u64::MAX, u64::from));
        }
        Event::Pes(unit) => {
            let payload_len = unit.payload.len();
            let payload_hash = hash_bytes(unit.payload);
            assert_eq!(unit.flags & !ALL_UNIT_FLAGS, 0);
            if !context.explicit_select_used {
                assert_eq!(unit.flags & UF_ENCRYPTED, 0, "encrypted unit without select");
            }
            assert!(payload_len <= context.max_pes_bytes);
            assert!(unit.offset >= context.base_offset && unit.offset <= context.max_offset);
            let rel_offset = unit.offset - context.base_offset;
            if let Some(offsets) = pid_offsets {
                offsets.check_and_record(unit.pid, rel_offset);
            }
            if let Some(pts) = unit.pts {
                assert!(pts < TS_MODULUS);
            }
            if let Some(dts) = unit.dts {
                assert!(dts < TS_MODULUS);
            }
            if let Some(ats) = unit.arrival {
                assert!(ats < ARRIVAL_MODULUS);
                digest.saw_arrival_some = true;
            } else {
                digest.saw_arrival_none = true;
            }
            if let Some(stamp) = unit.dts.or(unit.pts) {
                if hint.first_stamp.is_none() {
                    hint.first_stamp = Some(stamp);
                    hint.first_pes_pid = Some(unit.pid);
                    hint.last_stamp = Some(stamp);
                } else if hint.first_pes_pid == Some(unit.pid) {
                    hint.last_stamp = Some(stamp);
                }
            }
            if let Some(tracker) = time_tracker {
                tracker.on_pes(rel_offset, unit.pts, unit.dts);
            }
            if context.select_policy == 2 && (digest.pes_units & 3) == 1 {
                select_batch.push(unit.pid, (digest.pes_units & 4) == 0);
            }
            hasher.write_u64(4);
            hasher.write_u64(u64::from(unit.pid));
            hasher.write_u64(u64::from(unit.stream_id));
            hasher.write_u64(u64::from(unit.flags));
            hasher.write_u64(unit.pts.unwrap_or(u64::MAX));
            hasher.write_u64(unit.dts.unwrap_or(u64::MAX));
            hasher.write_u64(rel_offset);
            hasher.write_u64(unit.arrival.map_or(u64::MAX, u64::from));
            hasher.write_u64(payload_len as u64);
            hasher.write_u64(payload_hash);
            digest.largest_unit = digest.largest_unit.max(payload_len);
            digest.pes_units += 1;
            digest.pes_bytes += payload_len as u64;
        }
        Event::Anomaly(anomaly) => {
            assert!(anomaly.offset >= context.base_offset && anomaly.offset <= context.max_offset);
            let rel_offset = anomaly.offset - context.base_offset;
            if context.select_policy == 1 && anomaly.kind == AnomalyKind::EncryptedStream {
                select_batch.push(anomaly.pid, true);
            }
            hasher.write_u64(5);
            hasher.write_u64(anomaly.kind as u64);
            hasher.write_u64(u64::from(anomaly.pid));
            hasher.write_u64(u64::from(anomaly.detail));
            hasher.write_u64(rel_offset);
            digest.anomalies += 1;
            if anomaly.kind == AnomalyKind::SyncSkipped {
                digest.skipped += u64::from(anomaly.detail);
            }
        }
    }
}

struct PollState<'a> {
    context: EventContext,
    poll_calls: usize,
    poll_limit: usize,
    peak_pes_pids: usize,
    digest: &'a mut Digest,
    hint: &'a mut SeekHint,
    time_tracker: Option<&'a mut TimeTracker>,
    pid_offsets: Option<&'a mut PidOffsets>,
}

fn poll_chunk(demux: &mut Demux, mut chunk: &[u8], state: &mut PollState<'_>) {
    loop {
        state.poll_calls += 1;
        assert!(state.poll_calls <= state.poll_limit, "poll amplification exceeded");
        let mut select_batch = SelectBatch::new();
        let mut pat_emitted: Option<u16> = None;
        {
            let Some(event) = demux.poll(&mut chunk) else {
                break;
            };
            if let Event::Pat { transport_stream_id, .. } = event {
                pat_emitted = Some(transport_stream_id);
            }
            record_event(
                state.digest,
                event,
                state.context,
                state.hint,
                &mut select_batch,
                state.time_tracker.as_deref_mut(),
                state.pid_offsets.as_deref_mut(),
            );
        }
        if let Some(expected_tsid) = pat_emitted {
            assert_eq!(demux.transport_stream_id(), Some(expected_tsid));
        }
        for &(pid, enable) in &select_batch.entries[..select_batch.len] {
            demux.select(pid, enable);
        }
        state.peak_pes_pids = state.peak_pes_pids.max(demux.pes_pids());
    }
    state.peak_pes_pids = state.peak_pes_pids.max(demux.pes_pids());
}

fn feed_slice(demux: &mut Demux, data: &[u8], chunk_size: usize, state: &mut PollState<'_>) {
    if data.is_empty() {
        return;
    }
    if chunk_size >= data.len() {
        poll_chunk(demux, data, state);
        return;
    }
    let head_len = if chunk_size < 64 { data.len().min(FINE_CHUNK_PREFIX) } else { data.len() };
    for chunk in data[..head_len].chunks(chunk_size.max(1)) {
        poll_chunk(demux, chunk, state);
    }
    if head_len < data.len() {
        let tail = &data[head_len..];
        let tail_step = chunk_size.max(tail.len() / 64).max(PACKET_LEN);
        for chunk in tail.chunks(tail_step) {
            poll_chunk(demux, chunk, state);
        }
    }
}

fn finish_and_drain(demux: &mut Demux, state: &mut PollState<'_>) {
    demux.finish();
    poll_chunk(demux, &[], state);
    assert!(!demux.is_locked());
    assert!(demux.poll(&mut &[][..]).is_none());
}

fn assert_limits_and_state(demux: &Demux, digest: &Digest) {
    if let Some(expected_tsid) = digest.last_pat_tsid {
        assert_eq!(demux.transport_stream_id(), Some(expected_tsid));
    }
    let limits = demux.config().limits;
    let stats = *demux.stats();
    assert!(digest.largest_unit <= limits.max_pes_bytes as usize);
    assert!(demux.pes_buffer_capacity() <= limits.max_pes_bytes as usize);
    assert!(demux.pes_pids() <= usize::from(limits.max_pes_pids));
    assert!(demux.programs().len() <= usize::from(limits.max_programs));
    assert!(digest.most_programs <= usize::from(limits.max_programs));
    assert!(digest.most_streams <= usize::from(limits.max_streams_per_program));
    for program in demux.programs() {
        let streams = demux.streams(program);
        assert!(streams.len() <= usize::from(limits.max_streams_per_program));
        if !program.mapped {
            assert!(streams.is_empty());
            assert_eq!(program.pcr_pid, PID_NULL);
        }
    }
    assert!(stats.null_packets + stats.scrambled_packets <= stats.packets);
    assert!(stats.orphan_packets <= stats.packets);
    if anomaly_count(&stats, AnomalyKind::PacketSizeChanged) == 0 {
        match demux.packet_size() {
            Some(PacketSize::Ts188) => {
                assert_eq!(stats.framing_bytes, 0);
                assert!(!digest.saw_arrival_some);
            }
            Some(PacketSize::M2ts192) => {
                assert_eq!(stats.framing_bytes, stats.packets * 4);
                assert!(!digest.saw_arrival_none);
            }
            Some(PacketSize::Fec204) => {
                assert_eq!(stats.framing_bytes, stats.packets * 16);
                assert!(!digest.saw_arrival_some);
            }
            None => {
                assert_eq!(stats.packets, 0);
                assert_eq!(stats.framing_bytes, 0);
            }
        }
    }
}

fn assert_exact_accounting(demux: &Demux, digest: &Digest, base_offset: u64, expected_bytes: u64) {
    let stats = *demux.stats();
    assert_eq!(stats.bytes, expected_bytes);
    let accounted = stats.packets * PACKET_LEN as u64 + stats.framing_bytes + digest.skipped;
    assert_eq!(accounted, expected_bytes);
    assert_eq!(demux.position(), base_offset + expected_bytes);
    assert_eq!(stats.pes_units, digest.pes_units);
    assert_eq!(stats.pes_bytes, digest.pes_bytes);
    assert_eq!(anomaly_total(&stats), digest.anomalies);
}

fn assert_reset_clean(demux: &Demux) {
    assert_eq!(demux.position(), 0);
    assert_eq!(*demux.stats(), Stats::default());
    assert!(demux.programs().is_empty());
    assert_eq!(demux.pes_pids(), 0);
    assert_eq!(demux.packet_size(), None);
    assert_eq!(demux.transport_stream_id(), None);
    assert_eq!(demux.network_pid(), None);
    assert!(!demux.is_locked());
}

struct RunOutcome {
    primary: Digest,
    secondary: Digest,
    stats: Stats,
    packet_size: Option<PacketSize>,
    hint: SeekHint,
    peak_pes_pids: usize,
}

fn split_offset(len: usize, knobs: Knobs) -> usize {
    if len <= 1 {
        return len;
    }
    (len * knobs.split_numerator() / 9).clamp(1, len - 1)
}

fn apply_pre_pat_select(demux: &mut Demux, knobs: Knobs) {
    if knobs.select_policy() == 2 {
        let target_pid = 0x0100u16 + u16::from(knobs.select_salt());
        demux.select(target_pid, true);
        demux.select(0xFFFF, true);
    }
}

fn run_demux(
    demux: &mut Demux,
    data: &[u8],
    chunk_size: usize,
    knobs: Knobs,
    base_offset: u64,
    mut time_tracker: Option<&mut TimeTracker>,
    mut pid_offsets: Option<&mut PidOffsets>,
) -> RunOutcome {
    demux.reset();
    if base_offset > 0 {
        demux.set_position(base_offset);
    }
    apply_pre_pat_select(demux, knobs);
    if let Some(tracker) = time_tracker.as_deref_mut() {
        tracker.reset();
    }
    if let Some(offsets) = pid_offsets.as_deref_mut() {
        offsets.clear();
    }

    let limits = demux.config().limits;
    let poll_limit = data.len().saturating_mul(64).saturating_add(65_536);
    let select_policy = knobs.select_policy();
    let explicit_select_used = select_policy != 3;
    let mode = knobs.lifecycle_mode();
    let total_len = data.len() as u64;

    let mut primary = Digest::default();
    let mut secondary = Digest::default();
    let mut hint = SeekHint::default();
    let mut peak_pes_pids = 0usize;

    let make_ctx = |base: u64, max_rel: u64| EventContext {
        base_offset: base,
        max_offset: base.saturating_add(max_rel),
        max_pes_bytes: limits.max_pes_bytes as usize,
        select_policy,
        select_salt: knobs.select_salt(),
        explicit_select_used,
    };

    if mode == 0 || data.len() <= 1 {
        let mut state = PollState {
            context: make_ctx(base_offset, total_len),
            poll_calls: 0,
            poll_limit,
            peak_pes_pids: 0,
            digest: &mut primary,
            hint: &mut hint,
            time_tracker,
            pid_offsets,
        };
        feed_slice(demux, data, chunk_size, &mut state);
        finish_and_drain(demux, &mut state);
        peak_pes_pids = state.peak_pes_pids;
        assert_limits_and_state(demux, &primary);
        assert_exact_accounting(demux, &primary, base_offset, total_len);
    } else if mode == 1 {
        let split = split_offset(data.len(), knobs);
        let tail_len = (data.len() - split) as u64;
        let mut state = PollState {
            context: make_ctx(base_offset, split as u64),
            poll_calls: 0,
            poll_limit,
            peak_pes_pids: 0,
            digest: &mut primary,
            hint: &mut hint,
            time_tracker,
            pid_offsets,
        };
        feed_slice(demux, &data[..split], chunk_size, &mut state);
        assert_limits_and_state(demux, state.digest);
        let pos_before = demux.position();
        let stats_before = *demux.stats();
        let accounted_before = stats_before.packets * PACKET_LEN as u64
            + stats_before.framing_bytes
            + state.digest.skipped;
        demux.discontinuity();
        if let Some(offsets) = state.pid_offsets.as_deref_mut() {
            offsets.clear();
        }
        state.context = make_ctx(base_offset, total_len);
        feed_slice(demux, &data[split..], chunk_size, &mut state);
        finish_and_drain(demux, &mut state);
        peak_pes_pids = state.peak_pes_pids;
        assert_limits_and_state(demux, &primary);
        let stats_after = *demux.stats();
        let accounted_after =
            stats_after.packets * PACKET_LEN as u64 + stats_after.framing_bytes + primary.skipped;
        assert_eq!(stats_after.bytes, total_len);
        assert_eq!(demux.position(), pos_before + tail_len);
        assert_eq!(accounted_after - accounted_before, tail_len);
        assert_eq!(stats_after.pes_units, primary.pes_units);
        assert_eq!(stats_after.pes_bytes, primary.pes_bytes);
        assert_eq!(anomaly_total(&stats_after), primary.anomalies);
    } else if mode == 2 {
        let split = split_offset(data.len(), knobs);
        let second_len = (data.len() - split) as u64;
        {
            let mut state = PollState {
                context: make_ctx(base_offset, split as u64),
                poll_calls: 0,
                poll_limit,
                peak_pes_pids: 0,
                digest: &mut primary,
                hint: &mut hint,
                time_tracker: time_tracker.as_deref_mut(),
                pid_offsets: pid_offsets.as_deref_mut(),
            };
            feed_slice(demux, &data[..split], chunk_size, &mut state);
            peak_pes_pids = peak_pes_pids.max(state.peak_pes_pids);
            assert_limits_and_state(demux, &primary);
        }
        demux.reset();
        assert_reset_clean(demux);
        apply_pre_pat_select(demux, knobs);
        if let Some(tracker) = time_tracker.as_deref_mut() {
            tracker.reset();
        }
        if let Some(offsets) = pid_offsets.as_deref_mut() {
            offsets.clear();
        }
        let mut second_state = PollState {
            context: make_ctx(0, second_len),
            poll_calls: 0,
            poll_limit,
            peak_pes_pids: 0,
            digest: &mut secondary,
            hint: &mut hint,
            time_tracker,
            pid_offsets,
        };
        feed_slice(demux, &data[split..], chunk_size, &mut second_state);
        finish_and_drain(demux, &mut second_state);
        peak_pes_pids = peak_pes_pids.max(second_state.peak_pes_pids);
        assert_limits_and_state(demux, &secondary);
        assert_exact_accounting(demux, &secondary, 0, second_len);
    } else {
        let split = split_offset(data.len(), knobs);
        let mut state = PollState {
            context: make_ctx(base_offset, split as u64),
            poll_calls: 0,
            poll_limit,
            peak_pes_pids: 0,
            digest: &mut primary,
            hint: &mut hint,
            time_tracker,
            pid_offsets,
        };
        feed_slice(demux, &data[..split], chunk_size, &mut state);
        finish_and_drain(demux, &mut state);
        assert_limits_and_state(demux, state.digest);
        assert_exact_accounting(demux, state.digest, base_offset, split as u64);
        state.context = make_ctx(base_offset, total_len);
        feed_slice(demux, &data[split..], chunk_size, &mut state);
        finish_and_drain(demux, &mut state);
        peak_pes_pids = state.peak_pes_pids;
        assert_limits_and_state(demux, &primary);
        assert_exact_accounting(demux, &primary, base_offset, total_len);
    }

    RunOutcome {
        primary,
        secondary,
        stats: *demux.stats(),
        packet_size: demux.packet_size(),
        hint,
        peak_pes_pids,
    }
}

fn check_interrupt(demux: &mut Demux, data: &[u8], knobs: Knobs) {
    let interrupt_mode = knobs.interrupt_mode();
    if interrupt_mode == 0 || data.len() < 4 || (knobs.select & 0x80 != 0) {
        return;
    }
    demux.reset();
    apply_pre_pat_select(demux, knobs);
    let stop_after = knobs.interrupt_after();
    let mut slice = data;
    let mut seen = 0usize;
    let mut last_pid = PID_PAT;
    while seen < stop_after {
        let Some(event) = demux.poll(&mut slice) else { break };
        seen += 1;
        if let Event::Pes(unit) = event {
            last_pid = unit.pid;
        }
    }
    let split = split_offset(data.len(), knobs);
    let tail_end = (split + 2048).min(data.len());
    let tail = &data[split..tail_end];
    let tail_len = tail.len() as u64;
    let limits = demux.config().limits;
    let mut digest = Digest::default();
    let mut hint = SeekHint::default();
    let poll_limit = data.len().saturating_mul(64).saturating_add(65_536);

    match interrupt_mode {
        1 => {
            demux.discontinuity();
            let pos_before = demux.position();
            let mut state = PollState {
                context: EventContext {
                    base_offset: pos_before,
                    max_offset: pos_before.saturating_add(tail_len),
                    max_pes_bytes: limits.max_pes_bytes as usize,
                    select_policy: knobs.select_policy(),
                    select_salt: knobs.select_salt(),
                    explicit_select_used: knobs.select_policy() != 3,
                },
                poll_calls: 0,
                poll_limit,
                peak_pes_pids: 0,
                digest: &mut digest,
                hint: &mut hint,
                time_tracker: None,
                pid_offsets: None,
            };
            feed_slice(demux, tail, usize::MAX, &mut state);
            finish_and_drain(demux, &mut state);
            assert_eq!(demux.position(), pos_before + tail_len);
            assert_limits_and_state(demux, &digest);
        }
        2 => {
            // Mid-packet set_position without reset keeps current offset and shifts next packet.
            let prev_pos = demux.position();
            let jump_base =
                prev_pos.saturating_add((u64::from(knobs.select_salt()) + 1) * 4096 + 7);
            demux.set_position(jump_base);
            let rest = &slice[..slice.len().min(2048)];
            let mut state = PollState {
                context: EventContext {
                    base_offset: 0,
                    max_offset: jump_base.saturating_add(rest.len() as u64).saturating_add(4096),
                    max_pes_bytes: limits.max_pes_bytes as usize,
                    select_policy: 3,
                    select_salt: knobs.select_salt(),
                    explicit_select_used: knobs.select_policy() != 3,
                },
                poll_calls: 0,
                poll_limit,
                peak_pes_pids: 0,
                digest: &mut digest,
                hint: &mut hint,
                time_tracker: None,
                pid_offsets: None,
            };
            feed_slice(demux, rest, usize::MAX, &mut state);
            finish_and_drain(demux, &mut state);
            assert!(demux.position() >= jump_base);
            assert_limits_and_state(demux, &digest);
        }
        _ => {
            demux.select(last_pid, false);
            demux.select(0xFFFF, true);
            demux.finish();
            let mut state = PollState {
                context: EventContext {
                    base_offset: 0,
                    max_offset: data.len() as u64,
                    max_pes_bytes: limits.max_pes_bytes as usize,
                    select_policy: 3,
                    select_salt: knobs.select_salt(),
                    explicit_select_used: true,
                },
                poll_calls: 0,
                poll_limit,
                peak_pes_pids: 0,
                digest: &mut digest,
                hint: &mut hint,
                time_tracker: None,
                pid_offsets: None,
            };
            poll_chunk(demux, &[], &mut state);
            assert!(!demux.is_locked());
            assert!(demux.poll(&mut &[][..]).is_none());
            assert_limits_and_state(demux, &digest);
        }
    }
}

fn verify_landing(data: &[u8], base: Base, pid: u16, size: PacketSize, at: u64, ticks: i64) {
    let sync_pos = at as usize + sync_offset(size);
    let raw_slice = data
        .get(sync_pos..sync_pos + PACKET_LEN)
        .expect("landing must point to a full transport packet");
    let raw_packet: &[u8; PACKET_LEN] = raw_slice.try_into().expect("packet length");
    let parsed = packet::parse_packet(raw_packet).expect("landing packet must parse");
    assert_eq!(parsed.pid, pid);
    assert_eq!(parsed.flags & (PF_UNIT_START | PF_PAYLOAD), PF_UNIT_START | PF_PAYLOAD);
    let header = pes::parse_pes_header(packet::payload(raw_packet, &parsed))
        .expect("landing PES header must parse")
        .expect("landing PES header must fit");
    let stamp = header.dts.or(header.pts).expect("landing PES must carry a stamp");
    assert_eq!(base.ticks(stamp), ticks);
}

fn check_bisect_direct(
    data: &[u8],
    knob_seek: u8,
    detected_size: Option<PacketSize>,
    hint: SeekHint,
) {
    let size = match knob_seek & 0x03 {
        0 => PacketSize::Ts188,
        1 => PacketSize::M2ts192,
        2 => PacketSize::Fec204,
        _ => detected_size.unwrap_or(PacketSize::Ts188),
    };
    let pid = hint.first_pes_pid.unwrap_or_else(|| {
        if data.len() >= 3 { u16::from_be_bytes([data[1], data[2]]) & 0x1FFF } else { 0x0100 }
    });
    let origin =
        hint.first_stamp.map_or_else(|| i64::from(knob_seek) * 9_000, |stamp| stamp as i64);
    let base = Base { origin, slack: 900_000 };
    let span = hint.last_stamp.map_or(900_000, |last| base.ticks(last).max(0));
    let target_mode = (knob_seek >> 2) & 0x07;
    let target = match target_mode {
        0 => -1,
        1 => 0,
        2 => span / 4,
        3 => span / 2,
        4 => span,
        5 => span.saturating_add(1),
        6 => span.saturating_add(90_000),
        _ => -90_000,
    };
    let file_len = data.len() as u64;
    let bounds_mode = (knob_seek >> 5) & 0x07;
    let short_reads = bounds_mode == 7;
    let bounds = match bounds_mode {
        0..=4 => (file_len / 8 * u64::from(bounds_mode), file_len),
        5 => (file_len, file_len / 2),
        6 => (0, file_len.saturating_add(4096)),
        _ => (0, file_len),
    };
    let expected_floor = bounds.0.min(file_len);
    let expected_hi = bounds.1.min(file_len).max(expected_floor);

    let plain = Bisect::new(base, pid, size, target, bounds, file_len);
    assert_eq!(plain.floor(), expected_floor);
    let verify = |landing: Landing| {
        assert!(
            landing.at >= expected_floor && landing.at < expected_hi && landing.ticks <= target,
            "bad landing {landing:?} for floor {expected_floor} hi {expected_hi} target {target}"
        );
        verify_landing(data, base, pid, size, landing.at, landing.ticks);
    };
    for checked in [false, true] {
        let mut bisect = if checked { plain.checked() } else { plain };
        let mut landed = false;
        for _ in 0..=PROBES_MAX {
            match bisect.step() {
                Step::Probe { at, len } => {
                    assert!(at < file_len && len > 0, "probe out of bounds at {at} len {len}");
                    let full_end = (at + u64::from(len)).min(file_len);
                    let end = if short_reads && full_end - at > 16 {
                        at + (full_end - at) / 2
                    } else {
                        full_end
                    };
                    bisect.served(at, &data[at as usize..end as usize]);
                }
                Step::Land(landing) => {
                    landing.into_iter().for_each(verify);
                    landed = true;
                }
                Step::Break { last, next } => {
                    assert!(checked && last.at < next && next < expected_hi, "{last:?} to {next}");
                    verify(last);
                    landed = true;
                }
            }
            if landed {
                break;
            }
        }
        assert!(landed && bisect.probes() <= PROBES_MAX, "{} probes", bisect.probes());
    }

    // Exercise extreme Base and u64::MAX bounds to verify overflow immunity.
    if bounds_mode == 6 && !data.is_empty() {
        let extreme_base = Base { origin: i64::MIN, slack: i64::MAX };
        let _ = extreme_base.ticks(u64::MAX);
        let plain =
            Bisect::new(extreme_base, pid, size, i64::MAX, (u64::MAX - 4096, u64::MAX), u64::MAX);
        for mut extreme in [plain, plain.checked()] {
            let landed = (0..=PROBES_MAX).any(|_| match extreme.step() {
                Step::Probe { at, len } => {
                    assert!(len > 0);
                    let take = data.len().min(len as usize);
                    extreme.served(at, &data[..take]);
                    false
                }
                Step::Land(_) | Step::Break { .. } => true,
            });
            assert!(landed, "extreme bisect did not land within {PROBES_MAX} probes");
        }
    }
}

#[derive(Clone, Copy)]
struct VirtualStream {
    size: PacketSize,
    pid: u16,
    origin: u64,
    unit_stride_packets: u64,
    gap_start_unit: u64,
    gap_end_unit: u64,
}

fn fill_virtual_window(buf: &mut Vec<u8>, at: u64, len: usize, stream: VirtualStream) {
    buf.clear();
    buf.resize(len, 0xFF);
    let stride = framed_len(stream.size) as u64;
    let lead = sync_offset(stream.size) as u64;
    let first_pkt = at / stride;
    let end_byte = at + len as u64;
    let last_pkt = end_byte.div_ceil(stride);

    for pkt_index in first_pkt..last_pkt {
        let pkt_start = pkt_index * stride;
        let unit_index = pkt_index / stream.unit_stride_packets;
        let is_unit_start = pkt_index % stream.unit_stride_packets == 0
            && !(unit_index >= stream.gap_start_unit && unit_index < stream.gap_end_unit);

        // Packet lies wholly inside the window on the common fast path.
        if pkt_start >= at && pkt_start + stride <= end_byte {
            let base = (pkt_start - at) as usize;
            if stream.size == PacketSize::M2ts192 {
                let arrival = (pkt_index as u32).wrapping_mul(1500) & 0x3FFF_FFFF;
                buf[base..base + 4].copy_from_slice(&arrival.to_be_bytes());
            }
            let sync = base + lead as usize;
            if is_unit_start {
                let dts = (stream.origin + unit_index * 3600) % TS_MODULUS;
                let pts = (dts + 3600) % TS_MODULUS;
                buf[sync..sync + 4].copy_from_slice(&[
                    SYNC_BYTE,
                    0x40 | ((stream.pid >> 8) as u8 & 0x1F),
                    stream.pid as u8,
                    0x10 | (pkt_index as u8 & 0x0F),
                ]);
                buf[sync + 4..sync + 13].copy_from_slice(&[0, 0, 1, 0xE0, 0, 0, 0x80, 0xC0, 10]);
                buf[sync + 13..sync + 18].copy_from_slice(&encode_stamp(0b0011, pts));
                buf[sync + 18..sync + 23].copy_from_slice(&encode_stamp(0b0001, dts));
            } else {
                buf[sync..sync + 4].copy_from_slice(&[SYNC_BYTE, 0x1F, 0xFF, 0x10]);
            }
            continue;
        }

        let mut frame = [0xFFu8; 204];
        if stream.size == PacketSize::M2ts192 {
            let arrival = (pkt_index as u32).wrapping_mul(1500) & 0x3FFF_FFFF;
            frame[..4].copy_from_slice(&arrival.to_be_bytes());
        }
        let sync = lead as usize;
        if is_unit_start {
            let dts = (stream.origin + unit_index * 3600) % TS_MODULUS;
            let pts = (dts + 3600) % TS_MODULUS;
            frame[sync..sync + 4].copy_from_slice(&[
                SYNC_BYTE,
                0x40 | ((stream.pid >> 8) as u8 & 0x1F),
                stream.pid as u8,
                0x10 | (pkt_index as u8 & 0x0F),
            ]);
            frame[sync + 4..sync + 13].copy_from_slice(&[0, 0, 1, 0xE0, 0, 0, 0x80, 0xC0, 10]);
            frame[sync + 13..sync + 18].copy_from_slice(&encode_stamp(0b0011, pts));
            frame[sync + 18..sync + 23].copy_from_slice(&encode_stamp(0b0001, dts));
        } else {
            frame[sync..sync + 4].copy_from_slice(&[SYNC_BYTE, 0x1F, 0xFF, 0x10]);
        }

        let copy_start = at.max(pkt_start);
        let copy_end = end_byte.min(pkt_start + stride);
        if copy_start < copy_end {
            let src_from = (copy_start - pkt_start) as usize;
            let dst_from = (copy_start - at) as usize;
            let copy_len = (copy_end - copy_start) as usize;
            buf[dst_from..dst_from + copy_len]
                .copy_from_slice(&frame[src_from..src_from + copy_len]);
        }
    }
}

fn check_bisect_virtual(data: &[u8], knob_seek: u8, probe_buf: &mut Vec<u8>) {
    let size = match knob_seek & 0x03 {
        0 => PacketSize::Ts188,
        1 => PacketSize::M2ts192,
        _ => PacketSize::Fec204,
    };
    let stride = framed_len(size) as u64;
    let pid = 0x0100u16;
    let huge_gap = (knob_seek & 0xE0) == 0xE0;
    // Spacing > PROBE_LEN triggers ReadOn, huge_gap (> 4 MiB) triggers READ_ON_MAX abort.
    let unit_stride_packets = if huge_gap || (knob_seek & 0x08 != 0) { 420u64 } else { 40u64 };
    let total_units = if huge_gap {
        57u64
    } else if unit_stride_packets > 100 {
        6u64
    } else {
        48u64
    };
    let total_packets = total_units * unit_stride_packets;
    let file_len = total_packets * stride;
    let origin = if knob_seek & 0x10 != 0 { TS_MODULUS - 18_000 } else { 90_000 };
    let base = Base { origin: origin as i64, slack: 90_000 };
    let (gap_start, gap_end) = if huge_gap {
        // 55 * 420 * 188 = 4.34 MiB > READ_ON_MAX (4 MiB).
        (1u64, 56u64)
    } else if knob_seek & 0x20 != 0 {
        let start = total_units / 3;
        (start, (total_units * 2 / 3).max(start + 1))
    } else {
        (total_units, total_units)
    };
    let stream = VirtualStream {
        size,
        pid,
        origin,
        unit_stride_packets,
        gap_start_unit: gap_start,
        gap_end_unit: gap_end,
    };
    let selector = data.first().copied().unwrap_or(knob_seek);
    let target_unit = u64::from(selector) % (total_units + 2);
    let target = if target_unit == 0 { -1 } else { ((target_unit - 1) * 3600 + 1800) as i64 };
    let floor = if knob_seek & 0x40 != 0 { stride * unit_stride_packets } else { 0 };

    let mut expected = None;
    for unit_index in 0..total_units {
        if unit_index >= gap_start && unit_index < gap_end {
            continue;
        }
        let unit_at = unit_index * unit_stride_packets * stride;
        let ticks = (unit_index * 3600) as i64;
        if unit_at >= floor && unit_at < file_len && ticks <= target {
            expected = Some((unit_at, ticks));
        }
    }

    // One clock, so a look for breaks finds none and lands alike.
    let plain = Bisect::new(base, pid, size, target, (floor, file_len), file_len);
    for mut bisect in [plain, plain.checked()] {
        let landed = (0..=PROBES_MAX).any(|_| match bisect.step() {
            Step::Probe { at, len } => {
                assert!(at < file_len && len > 0);
                let actual_len = (at + u64::from(len)).min(file_len) - at;
                fill_virtual_window(probe_buf, at, actual_len as usize, stream);
                bisect.served(at, probe_buf);
                false
            }
            Step::Land(landing) if huge_gap => {
                if let Some(found) = landing {
                    assert!(found.at >= floor && found.at < file_len && found.ticks <= target);
                    assert_eq!(found.at % (unit_stride_packets * stride), 0);
                }
                true
            }
            Step::Land(landing) => {
                assert_eq!(landing.map(|found| (found.at, found.ticks)), expected);
                true
            }
            Step::Break { last, next } => panic!("no break at {last:?} to {next}"),
        });
        assert!(landed, "virtual bisect did not land within {PROBES_MAX} probes");
    }
}

/// Every byte buffered is one of the input and in one buffer, which at most doubles to take it. A
/// buffer that moves is there twice for a moment. So this holds whatever became of the units.
fn check_heap_bound(limits: Limits, data_len: usize, peak_pes_pids: usize, grew: usize) {
    // The PIDs of a new table may take slots before those of the one before give theirs up.
    let slots = usize::from(limits.max_pes_pids).min(2 * peak_pes_pids);
    let (reserve, unit_max) =
        (limits.pes_reserve_bytes.max(MIN_PES_BYTES) as usize, limits.max_pes_bytes as usize);
    let buffered = data_len.saturating_mul(3).min((slots + 1) * unit_max);
    let bound = slots * reserve + buffered;
    assert!(grew <= bound, "Demux heap grew {grew} bytes on {data_len}, bound {bound}");
}

fuzz_target!(|input: &[u8]| {
    let Some((&[flow, seek, mutate, select], raw_data)) = input.split_first_chunk::<4>() else {
        return;
    };
    let knobs = Knobs { flow, seek, mutate, select };
    check_config_validation(knobs.select_salt());

    POOL.with(|cell| {
        let mut pool_ref = cell.borrow_mut();
        let pool = &mut *pool_ref;

        check_time(raw_data, &mut pool.time_spans);
        check_span_ops(raw_data, &mut pool.time_spans);

        let preset = knobs.preset_index();
        let config = config_for(preset);

        let data: &[u8] = if knobs.synth_mode() {
            synthesize_ts(
                raw_data,
                &mut pool.synth_buf,
                &mut pool.synth_sec,
                &mut pool.synth_desc,
                &mut pool.synth_pes,
            );
            &pool.synth_buf
        } else if knobs.repair_crc() {
            pool.repair_state.repair(
                raw_data,
                &mut pool.repair_buf,
                usize::from(config.limits.sync_confirm),
            );
            &pool.repair_buf
        } else {
            raw_data
        };

        check_parsers(data, knobs);

        let chunk_size = knobs.chunk_size();

        // TimeTracker runs on demux_whole so live time invariants execute on 100% of inputs.
        let whole_mark = heap_mark();
        let whole = run_demux(
            &mut pool.demux_whole[preset],
            data,
            usize::MAX,
            knobs,
            0,
            Some(&mut pool.time_tracker),
            Some(&mut pool.pid_offsets),
        );
        let whole_grew = heap_growth(whole_mark);
        check_heap_bound(config.limits, data.len(), whole.peak_pes_pids, whole_grew);

        let saw_too_large = anomaly_count(&whole.stats, AnomalyKind::PesTooLarge) > 0;
        let saw_alloc_err = anomaly_count(&whole.stats, AnomalyKind::PesAlloc) > 0;
        let reserve = config.limits.pes_reserve_bytes.max(MIN_PES_BYTES) as usize;

        if chunk_size < data.len() {
            let heap_before = heap_mark();
            let chunked =
                run_demux(&mut pool.demux_chunked[preset], data, chunk_size, knobs, 0, None, None);
            let grew = heap_growth(heap_before);
            check_heap_bound(config.limits, data.len(), chunked.peak_pes_pids, grew);
            assert_eq!(whole.primary, chunked.primary, "chunking changed primary digest");
            assert_eq!(whole.secondary, chunked.secondary, "chunking changed secondary digest");
            assert_eq!(whole.stats, chunked.stats, "chunking changed stats");
            assert_eq!(whole.packet_size, chunked.packet_size, "chunking changed packet size");
        }

        // Steady-state zero-allocation check on an already-warmed Demux when no slot can
        // grow past reserve and shrink back via rebuild.
        let no_slot_shrink = (whole.primary.pat_count <= 1
            && whole.primary.pmt_count <= 1
            && knobs.select_policy() == 3)
            || whole.stats.packets.saturating_mul(184) <= reserve as u64;
        if knobs.lifecycle_mode() == 0
            && !saw_too_large
            && !saw_alloc_err
            && no_slot_shrink
            && (whole_grew > 0 || (knobs.select & 0xE0) == 0)
        {
            let warm_mark = heap_mark();
            let repeat =
                run_demux(&mut pool.demux_whole[preset], data, usize::MAX, knobs, 0, None, None);
            let warm_grew = heap_growth(warm_mark);
            assert_eq!(warm_grew, 0, "warmed steady-state Demux allocated {warm_grew} bytes");
            assert_eq!(whole.primary, repeat.primary, "repeat changed digest");
            assert_eq!(whole.stats, repeat.stats, "repeat changed stats");
        }

        // Verify post-reset state matches a brand-new Demux::new on the second segment.
        let fresh_allowed = if preset == 0 || preset == 7 {
            (knobs.select & 0xE0) == 0
        } else {
            (knobs.select & 0x20) == 0
        };
        if knobs.lifecycle_mode() == 2 && data.len() > 1 && fresh_allowed {
            let split = split_offset(data.len(), knobs);
            let mut fresh = Demux::new(config).expect("valid preset config");
            let fresh_knobs = Knobs { flow: knobs.flow & 0x3F, ..knobs };
            // No buffer is warm here, so the bound is at its tightest.
            let fresh_mark = heap_mark();
            let fresh_out =
                run_demux(&mut fresh, &data[split..], usize::MAX, fresh_knobs, 0, None, None);
            let fresh_grew = heap_growth(fresh_mark);
            check_heap_bound(
                config.limits,
                data.len() - split,
                fresh_out.peak_pes_pids,
                fresh_grew,
            );
            assert_eq!(whole.secondary, fresh_out.primary, "reset left stale state");
            assert_eq!(whole.stats, fresh_out.stats, "reset left stale stats");
        }

        // Verify set_position shifts every emitted offset by exactly base_offset.
        if knobs.lifecycle_mode() == 0
            && knobs.position_shift_enabled()
            && (knobs.select & 0x10 == 0)
        {
            let base = (u64::from(knobs.select_salt()) + 1) * 4096 + 13;
            let shifted =
                run_demux(&mut pool.demux_extra[preset], data, usize::MAX, knobs, base, None, None);
            assert_eq!(whole.primary, shifted.primary, "set_position changed relative digest");
            assert_eq!(whole.stats, shifted.stats, "set_position changed stats");
        }

        check_interrupt(&mut pool.demux_extra[preset], data, knobs);
        check_bisect_direct(data, knobs.seek, whole.packet_size, whole.hint);
        // Gate virtual bisect on bits orthogonal to knobs.seek so every seek bit stays live.
        if (knobs.mutate & 0x1C) == 0 && (knobs.select & 0x60) == 0 {
            check_bisect_virtual(raw_data, knobs.seek, &mut pool.virtual_probe);
        }
    });
});
