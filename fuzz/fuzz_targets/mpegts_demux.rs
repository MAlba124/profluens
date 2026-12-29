//! Sans-IO `profluens_containers::mpegts` and `tsdemux::seek` fuzz target.
//! Byte 0 picks chunk size (bits 0..3), config preset (bits 3..6), and lifecycle mode (bits 6..8).
//! Byte 1 picks seek packet size (bits 0..2), floor/split point (bits 2..5), and seek target (bits
//! 5..8).

#![no_main]
// Fuzz target, not an element.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use libfuzzer_sys::fuzz_target;
use profluens_containers::mpegts::packet::{self, PACKET_LEN, PF_PAYLOAD, PF_PCR};
use profluens_containers::mpegts::pes;
use profluens_containers::mpegts::psi;
use profluens_containers::mpegts::sync;
use profluens_containers::mpegts::{
    self, AnomalyKind, Config, Demux, Event, Limits, MIN_PES_BYTES, PacketSize,
    SYNC_CONFIRM_DEFAULT, Stats, anomaly_total,
};
use profluens_containers::tsdemux::seek::{Base, Bisect, PROBES_MAX, Step};

const CHUNK_SIZES: [usize; 8] = [1, 3, 7, 64, 188, 192, 204, usize::MAX];
const TS_MODULUS: u64 = 1 << 33;
const PCR_MODULUS: u64 = TS_MODULUS * 300;
const ARRIVAL_MODULUS: u32 = 1 << 30;
const SELECT_BATCH_MAX: usize = 32;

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
        self.write_bytes(&value.to_le_bytes());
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
}

#[derive(Clone, Copy, Default)]
struct SeekHint {
    first_pes_pid: Option<u16>,
    first_stamp: Option<u64>,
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

fn config_for(knob_flow: u8) -> Config {
    match (knob_flow >> 3) & 0x07 {
        0 => Config::default(),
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
        2 => Config { limits: Limits::default(), select_all: false },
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
                max_programs: 2,
                max_streams_per_program: 4,
                max_pes_pids: 2,
                max_pes_bytes: 4096,
                pes_reserve_bytes: 0,
                max_section_bytes: 1024,
                sync_confirm: 1,
            },
            select_all: false,
        },
        _ => Config {
            limits: Limits {
                max_programs: 8,
                max_streams_per_program: 8,
                max_pes_pids: 8,
                max_pes_bytes: 16_384,
                pes_reserve_bytes: 1024,
                max_section_bytes: 4096,
                sync_confirm: SYNC_CONFIRM_DEFAULT,
            },
            select_all: true,
        },
    }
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
    }
    if let Ok(Some(header)) = pes::parse_mpeg1_pes_header(bytes) {
        assert!(usize::from(header.header_len) >= 6);
        assert!(usize::from(header.header_len) <= bytes.len());
        if let Some(pts) = header.pts {
            assert!(pts < TS_MODULUS);
        }
        if let Some(dts) = header.dts {
            assert!(dts < TS_MODULUS);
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
            let _ = mpegts::language_str(&info);
            let _ = mpegts::media_of(info.codec);
        }
        assert!(streams.is_empty());
    }
}

fn check_parsers(data: &[u8], knob_flow: u8) {
    if let Some(raw_packet) = data.first_chunk::<PACKET_LEN>() {
        check_packet(raw_packet);
    }
    if data.first().is_some_and(|&first| first != packet::SYNC_BYTE)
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
        let _ = mpegts::language_str(&info);
        let _ = mpegts::media_of(info.codec);
    }
    let confirm = if knob_flow & 0x10 != 0 { 1 } else { usize::from(SYNC_CONFIRM_DEFAULT) };
    let found = sync::scan(data, 0, confirm, sync::ANY_SIZE, data.len());
    assert!(found.at <= data.len());
}

#[derive(Clone, Copy)]
struct EventContext {
    max_offset: u64,
    max_pes_bytes: usize,
    select_all: bool,
    knob_seek: u8,
}

fn record_event(
    digest: &mut Digest,
    event: Event<'_>,
    context: EventContext,
    hint: &mut SeekHint,
    select_batch: &mut SelectBatch,
) {
    digest.event_count += 1;
    let hasher = &mut digest.hash;
    match event {
        Event::Pat { transport_stream_id, version, programs } => {
            hasher.write_u64(1);
            hasher.write_u64(u64::from(transport_stream_id));
            hasher.write_u64(u64::from(version));
            hasher.write_u64(programs.len() as u64);
            for program in programs {
                hasher.write_u64(u64::from(program.number));
                hasher.write_u64(u64::from(program.pmt_pid));
                hasher.write_u64(u64::from(program.pcr_pid));
                hasher.write_u64(u64::from(program.version));
                hasher.write_u64(u64::from(program.mapped));
                hasher.write_u64(u64::from(program.registration));
            }
            digest.most_programs = digest.most_programs.max(programs.len());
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
                let dovi_len = usize::from(stream.dovi_len).min(psi::DOVI_BODY_MAX);
                hasher.write_u64(dovi_len as u64);
                hasher.write_bytes(&stream.dovi[..dovi_len]);
                hasher.write_u64(u64::from(stream.hdr_wcg_idc));
                if hint.first_pes_pid.is_none() && psi::carries_pes(stream.stream_type) {
                    hint.first_pes_pid = Some(stream.pid);
                }
                if !context.select_all {
                    let enable = stream_index == 0
                        || ((stream.pid
                            ^ u16::from(program.version)
                            ^ u16::from(context.knob_seek))
                            & 1
                            == 0);
                    select_batch.push(stream.pid, enable);
                }
            }
            digest.most_streams = digest.most_streams.max(streams.len());
        }
        Event::Pcr { pid, pcr, discontinuity, offset, arrival } => {
            assert!(pcr < PCR_MODULUS);
            assert!(offset <= context.max_offset);
            if let Some(ats) = arrival {
                assert!(ats < ARRIVAL_MODULUS);
            }
            hasher.write_u64(3);
            hasher.write_u64(u64::from(pid));
            hasher.write_u64(pcr);
            hasher.write_u64(u64::from(discontinuity));
            hasher.write_u64(offset);
            hasher.write_u64(arrival.map_or(u64::MAX, u64::from));
        }
        Event::Pes(unit) => {
            let payload_len = unit.payload.len();
            let payload_hash = hash_bytes(unit.payload);
            assert!(payload_len <= context.max_pes_bytes);
            assert!(unit.offset <= context.max_offset);
            if let Some(pts) = unit.pts {
                assert!(pts < TS_MODULUS);
            }
            if let Some(dts) = unit.dts {
                assert!(dts < TS_MODULUS);
            }
            if let Some(ats) = unit.arrival {
                assert!(ats < ARRIVAL_MODULUS);
            }
            if hint.first_stamp.is_none()
                && let Some(stamp) = unit.dts.or(unit.pts)
            {
                hint.first_stamp = Some(stamp);
                hint.first_pes_pid = Some(unit.pid);
            }
            hasher.write_u64(4);
            hasher.write_u64(u64::from(unit.pid));
            hasher.write_u64(u64::from(unit.stream_id));
            hasher.write_u64(u64::from(unit.flags));
            hasher.write_u64(unit.pts.unwrap_or(u64::MAX));
            hasher.write_u64(unit.dts.unwrap_or(u64::MAX));
            hasher.write_u64(unit.offset);
            hasher.write_u64(unit.arrival.map_or(u64::MAX, u64::from));
            hasher.write_u64(payload_len as u64);
            hasher.write_u64(payload_hash);
            digest.largest_unit = digest.largest_unit.max(payload_len);
            digest.pes_units += 1;
            digest.pes_bytes += payload_len as u64;
        }
        Event::Anomaly(anomaly) => {
            assert!(anomaly.offset <= context.max_offset);
            hasher.write_u64(5);
            hasher.write_u64(anomaly.kind as u64);
            hasher.write_u64(u64::from(anomaly.pid));
            hasher.write_u64(u64::from(anomaly.detail));
            hasher.write_u64(anomaly.offset);
            digest.anomalies += 1;
            if anomaly.kind == AnomalyKind::SyncSkipped {
                digest.skipped += u64::from(anomaly.detail);
            }
        }
    }
}

fn poll_chunk(
    demux: &mut Demux,
    mut chunk: &[u8],
    max_offset: u64,
    knob_seek: u8,
    digest: &mut Digest,
    hint: &mut SeekHint,
) {
    let config = *demux.config();
    let context = EventContext {
        max_offset,
        max_pes_bytes: config.limits.max_pes_bytes as usize,
        select_all: config.select_all,
        knob_seek,
    };
    loop {
        let mut select_batch = SelectBatch::new();
        {
            let Some(event) = demux.poll(&mut chunk) else {
                break;
            };
            record_event(digest, event, context, hint, &mut select_batch);
        }
        for &(pid, enable) in &select_batch.entries[..select_batch.len] {
            demux.select(pid, enable);
        }
    }
}

fn feed_slice(
    demux: &mut Demux,
    data: &[u8],
    chunk_size: usize,
    max_offset: u64,
    knob_seek: u8,
    digest: &mut Digest,
    hint: &mut SeekHint,
) {
    let step = chunk_size.min(data.len()).max(1);
    for chunk in data.chunks(step) {
        poll_chunk(demux, chunk, max_offset, knob_seek, digest, hint);
    }
}

fn finish_and_drain(
    demux: &mut Demux,
    max_offset: u64,
    knob_seek: u8,
    digest: &mut Digest,
    hint: &mut SeekHint,
) {
    demux.finish();
    poll_chunk(demux, &[], max_offset, knob_seek, digest, hint);
}

fn assert_limits(demux: &Demux, digest: &Digest) {
    let limits = demux.config().limits;
    assert!(digest.largest_unit <= limits.max_pes_bytes as usize);
    assert!(demux.pes_buffer_capacity() <= limits.max_pes_bytes as usize);
    assert!(demux.pes_pids() <= usize::from(limits.max_pes_pids));
    assert!(demux.programs().len() <= usize::from(limits.max_programs));
    assert!(digest.most_programs <= usize::from(limits.max_programs));
    assert!(digest.most_streams <= usize::from(limits.max_streams_per_program));
    for program in demux.programs() {
        assert!(demux.streams(program).len() <= usize::from(limits.max_streams_per_program));
    }
}

fn assert_exact_accounting(demux: &Demux, digest: &Digest, expected_bytes: u64) {
    let stats = *demux.stats();
    assert_eq!(stats.bytes, expected_bytes);
    let accounted = stats.packets * PACKET_LEN as u64 + stats.framing_bytes + digest.skipped;
    assert_eq!(accounted, expected_bytes);
    assert_eq!(demux.position(), expected_bytes);
    assert_eq!(stats.pes_units, digest.pes_units);
    assert_eq!(stats.pes_bytes, digest.pes_bytes);
    assert_eq!(anomaly_total(&stats), digest.anomalies);
}

struct RunOutcome {
    primary: Digest,
    secondary: Digest,
    stats: Stats,
    packet_size: Option<PacketSize>,
    hint: SeekHint,
}

fn split_offset(len: usize, knob_seek: u8) -> usize {
    if len <= 1 {
        return len;
    }
    let numerator = 1 + usize::from((knob_seek >> 2) & 0x07);
    (len * numerator / 9).clamp(1, len - 1)
}

fn run_demux(
    config: Config,
    data: &[u8],
    chunk_size: usize,
    knob_flow: u8,
    knob_seek: u8,
) -> RunOutcome {
    let mut demux = Demux::new(config).expect("valid preset config");
    let mut primary = Digest::default();
    let mut secondary = Digest::default();
    let mut hint = SeekHint::default();
    let mode = (knob_flow >> 6) & 0x03;
    let total_len = data.len() as u64;

    if mode == 0 || data.len() <= 1 {
        feed_slice(&mut demux, data, chunk_size, total_len, knob_seek, &mut primary, &mut hint);
        finish_and_drain(&mut demux, total_len, knob_seek, &mut primary, &mut hint);
        assert_limits(&demux, &primary);
        assert_exact_accounting(&demux, &primary, total_len);
    } else if mode == 1 {
        let split = split_offset(data.len(), knob_seek);
        feed_slice(
            &mut demux,
            &data[..split],
            chunk_size,
            split as u64,
            knob_seek,
            &mut primary,
            &mut hint,
        );
        assert_limits(&demux, &primary);
        demux.discontinuity();
        feed_slice(
            &mut demux,
            &data[split..],
            chunk_size,
            total_len,
            knob_seek,
            &mut primary,
            &mut hint,
        );
        finish_and_drain(&mut demux, total_len, knob_seek, &mut primary, &mut hint);
        assert_limits(&demux, &primary);
        let stats = *demux.stats();
        let accounted = stats.packets * PACKET_LEN as u64 + stats.framing_bytes + primary.skipped;
        assert_eq!(stats.bytes, total_len);
        assert!(accounted <= total_len);
        assert!(demux.position() <= total_len);
        assert_eq!(stats.pes_units, primary.pes_units);
        assert_eq!(stats.pes_bytes, primary.pes_bytes);
        assert_eq!(anomaly_total(&stats), primary.anomalies);
    } else if mode == 2 {
        let split = split_offset(data.len(), knob_seek);
        feed_slice(
            &mut demux,
            &data[..split],
            chunk_size,
            split as u64,
            knob_seek,
            &mut primary,
            &mut hint,
        );
        assert_limits(&demux, &primary);
        demux.reset();
        assert_eq!(demux.position(), 0);
        assert_eq!(*demux.stats(), Stats::default());
        assert!(demux.programs().is_empty());
        assert_eq!(demux.pes_pids(), 0);
        assert_eq!(demux.packet_size(), None);
        assert!(!demux.is_locked());
        let second_len = (data.len() - split) as u64;
        feed_slice(
            &mut demux,
            &data[split..],
            chunk_size,
            second_len,
            knob_seek,
            &mut secondary,
            &mut hint,
        );
        finish_and_drain(&mut demux, second_len, knob_seek, &mut secondary, &mut hint);
        assert_limits(&demux, &secondary);
        assert_exact_accounting(&demux, &secondary, second_len);
    } else {
        let split = split_offset(data.len(), knob_seek);
        feed_slice(
            &mut demux,
            &data[..split],
            chunk_size,
            split as u64,
            knob_seek,
            &mut primary,
            &mut hint,
        );
        finish_and_drain(&mut demux, split as u64, knob_seek, &mut primary, &mut hint);
        assert_limits(&demux, &primary);
        assert_exact_accounting(&demux, &primary, split as u64);
        feed_slice(
            &mut demux,
            &data[split..],
            chunk_size,
            total_len,
            knob_seek,
            &mut primary,
            &mut hint,
        );
        finish_and_drain(&mut demux, total_len, knob_seek, &mut primary, &mut hint);
        assert_limits(&demux, &primary);
        assert_exact_accounting(&demux, &primary, total_len);
    }

    RunOutcome { primary, secondary, stats: *demux.stats(), packet_size: demux.packet_size(), hint }
}

fn check_bisect(data: &[u8], knob_seek: u8, detected_size: Option<PacketSize>, hint: SeekHint) {
    let size = match knob_seek & 0x03 {
        0 => PacketSize::Ts188,
        1 => PacketSize::M2ts192,
        2 => PacketSize::Fec204,
        _ => detected_size.unwrap_or(PacketSize::Ts188),
    };
    let pid = hint.first_pes_pid.unwrap_or_else(|| {
        if data.len() >= 3 { u16::from_be_bytes([data[1], data[2]]) & 0x1FFF } else { 0x0100 }
    });
    let origin = if (knob_seek & 0x08) == 0 {
        hint.first_stamp.map_or_else(|| i64::from(knob_seek) * 9_000, |stamp| stamp as i64)
    } else {
        i64::from(knob_seek) * 9_000
    };
    let base = Base { origin, slack: 900_000 };
    let target = i64::from(knob_seek >> 5) * 450_000 - 90_000;
    let file_len = data.len() as u64;
    let floor = file_len / 16 * u64::from((knob_seek >> 2) & 0x07);
    let mut bisect = Bisect::new(base, pid, size, target, (floor, file_len), file_len);
    assert_eq!(bisect.floor(), floor);
    for _ in 0..=PROBES_MAX {
        match bisect.step() {
            Step::Probe { at, len } => {
                assert!(at < file_len && len > 0, "probe out of bounds at {at} len {len}");
                let end = (at + u64::from(len)).min(file_len);
                bisect.served(at, &data[at as usize..end as usize]);
            }
            Step::Land(landing) => {
                assert!(bisect.probes() <= PROBES_MAX);
                if let Some(landing) = landing {
                    assert!(
                        landing.at >= floor && landing.at < file_len && landing.ticks <= target,
                        "bad landing {landing:?} for floor {floor} len {file_len} target {target}"
                    );
                }
                return;
            }
        }
    }
    panic!("bisect did not land within {PROBES_MAX} probes");
}

fuzz_target!(|input: &[u8]| {
    let Some((&[knob_flow, knob_seek], data)) = input.split_first_chunk::<2>() else { return };
    check_parsers(data, knob_flow);
    let config = config_for(knob_flow);
    let chunk_size = CHUNK_SIZES[usize::from(knob_flow & 0x07)];
    let whole = run_demux(config, data, usize::MAX, knob_flow, knob_seek);
    if chunk_size != usize::MAX {
        let chunked = run_demux(config, data, chunk_size, knob_flow, knob_seek);
        assert_eq!(whole.primary, chunked.primary, "chunking changed primary digest");
        assert_eq!(whole.secondary, chunked.secondary, "chunking changed secondary digest");
        assert_eq!(whole.stats, chunked.stats, "chunking changed stats");
        assert_eq!(whole.packet_size, chunked.packet_size, "chunking changed packet size");
    }
    check_bisect(data, knob_seek, whole.packet_size, whole.hint);
});
