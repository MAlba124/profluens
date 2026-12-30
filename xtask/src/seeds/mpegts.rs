//! Synthetic valid-CRC MPEG-TS seeds exercising edge-case state transitions in `mpegts::Demux`.

const PACKET_LEN: usize = 188;
const SYNC_BYTE: u8 = 0x47;
const PID_PAT: u16 = 0x0000;
const PID_NULL: u16 = 0x1FFF;

fn crc32_mpeg2(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in bytes {
        crc ^= u32::from(byte) << 24;
        for _ in 0..8 {
            if crc & 0x8000_0000 != 0 {
                crc = (crc << 1) ^ 0x04C1_1DB7;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

fn finish_section(mut section: Vec<u8>) -> Vec<u8> {
    let length = section.len() - 3 + 4;
    section[1] = 0xB0 | ((length >> 8) as u8 & 0x0F);
    section[2] = length as u8;
    let crc = crc32_mpeg2(&section);
    section.extend_from_slice(&crc.to_be_bytes());
    section
}

fn pat_section(
    tsid: u16,
    version: u8,
    current: bool,
    section_number: u8,
    rows: &[(u16, u16)],
) -> Vec<u8> {
    let mut section = vec![
        0x00,
        0,
        0,
        (tsid >> 8) as u8,
        tsid as u8,
        0xC0 | ((version & 0x1F) << 1) | u8::from(current),
        section_number,
        section_number,
    ];
    for &(program_number, pid) in rows {
        section.extend_from_slice(&[
            (program_number >> 8) as u8,
            program_number as u8,
            0xE0 | ((pid >> 8) as u8 & 0x1F),
            pid as u8,
        ]);
    }
    finish_section(section)
}

fn pmt_section(
    program: u16,
    version: u8,
    current: bool,
    pcr_pid: u16,
    program_info: &[u8],
    streams: &[(u8, u16, &[u8])],
) -> Vec<u8> {
    let mut section = vec![
        0x02,
        0,
        0,
        (program >> 8) as u8,
        program as u8,
        0xC0 | ((version & 0x1F) << 1) | u8::from(current),
        0,
        0,
        0xE0 | ((pcr_pid >> 8) as u8 & 0x1F),
        pcr_pid as u8,
        0xF0 | ((program_info.len() >> 8) as u8 & 0x0F),
        program_info.len() as u8,
    ];
    section.extend_from_slice(program_info);
    for &(stream_type, pid, info) in streams {
        section.extend_from_slice(&[
            stream_type,
            0xE0 | ((pid >> 8) as u8 & 0x1F),
            pid as u8,
            0xF0 | ((info.len() >> 8) as u8 & 0x0F),
            info.len() as u8,
        ]);
        section.extend_from_slice(info);
    }
    finish_section(section)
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

fn pes_packet(
    stream_id: u8,
    pts: Option<u64>,
    dts: Option<u64>,
    payload: &[u8],
    bounded: bool,
) -> Vec<u8> {
    let mut optional = Vec::new();
    let flags = match (pts, dts) {
        (Some(pts_val), Some(dts_val)) => {
            optional.extend_from_slice(&encode_stamp(0b0011, pts_val));
            optional.extend_from_slice(&encode_stamp(0b0001, dts_val));
            0xC0
        }
        (Some(pts_val), None) => {
            optional.extend_from_slice(&encode_stamp(0b0010, pts_val));
            0x80
        }
        _ => 0x00,
    };
    let length = if bounded { 3 + optional.len() + payload.len() } else { 0 };
    let mut pes = vec![
        0,
        0,
        1,
        stream_id,
        (length >> 8) as u8,
        length as u8,
        0x84,
        flags,
        optional.len() as u8,
    ];
    pes.extend_from_slice(&optional);
    pes.extend_from_slice(payload);
    pes
}

struct TsWriter {
    out: Vec<u8>,
    cc: Vec<u8>,
}

impl TsWriter {
    fn new() -> Self {
        Self { out: Vec::new(), cc: vec![0u8; 8192] }
    }

    fn next_cc(&mut self, pid: u16, has_payload: bool) -> u8 {
        let slot = usize::from(pid & 0x1FFF);
        let value = self.cc[slot];
        if has_payload {
            self.cc[slot] = (value + 1) & 0x0F;
        }
        value
    }

    fn build_packet(
        &mut self,
        pid: u16,
        unit_start: bool,
        af_flags: u8,
        pcr: Option<u64>,
        payload: &[u8],
        scrambling: u8,
    ) -> [u8; PACKET_LEN] {
        let has_payload = !payload.is_empty();
        let cc = self.next_cc(pid, has_payload);
        let mut raw = [0xFFu8; PACKET_LEN];
        raw[0] = SYNC_BYTE;
        raw[1] = (u8::from(unit_start) << 6) | ((pid >> 8) as u8 & 0x1F);
        raw[2] = pid as u8;
        let need_af = af_flags != 0 || pcr.is_some() || payload.len() < 184;
        if !need_af {
            raw[3] = ((scrambling & 0x03) << 6) | 0x10 | cc;
            raw[4..PACKET_LEN].copy_from_slice(&payload[..184]);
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

    fn emit(&mut self, packet: [u8; PACKET_LEN]) {
        self.out.extend_from_slice(&packet);
    }

    fn null_packets(&mut self, count: usize) {
        for _ in 0..count {
            let mut raw = [0xFFu8; PACKET_LEN];
            raw[..4].copy_from_slice(&[SYNC_BYTE, 0x1F, 0xFF, 0x10]);
            self.emit(raw);
        }
    }

    fn section(&mut self, pid: u16, section: &[u8]) {
        let mut first = [0xFFu8; 184];
        first[0] = 0;
        let head = section.len().min(183);
        first[1..1 + head].copy_from_slice(&section[..head]);
        let pkt = self.build_packet(pid, true, 0, None, &first, 0);
        self.emit(pkt);
        for chunk in section[head..].chunks(184) {
            let mut body = [0xFFu8; 184];
            body[..chunk.len()].copy_from_slice(chunk);
            let cont = self.build_packet(pid, false, 0, None, &body, 0);
            self.emit(cont);
        }
    }

    fn pes(&mut self, pid: u16, af_flags: u8, bytes: &[u8], first_limit: usize) {
        let take = bytes.len().min(first_limit.min(180));
        let pkt = self.build_packet(pid, true, af_flags, None, &bytes[..take], 0);
        self.emit(pkt);
        for chunk in bytes[take..].chunks(184) {
            let cont = self.build_packet(pid, false, 0, None, chunk, 0);
            self.emit(cont);
        }
    }
}

/// PMT version bump moving a stream PID and dropping a PID mid-unbounded-PES.
fn seed_pmt_follow() -> Vec<u8> {
    let mut ts = TsWriter::new();
    ts.section(PID_PAT, &pat_section(1, 0, true, 0, &[(1, 0x1000)]));
    ts.section(
        0x1000,
        &pmt_section(1, 0, true, 0x0100, &[], &[(0x1B, 0x0100, &[]), (0x0F, 0x0101, &[])]),
    );
    let unbounded = pes_packet(0xE0, Some(90_000), Some(86_400), &[0xAA; 260], false);
    ts.pes(0x0100, 0x40, &unbounded, 180);
    let audio_unbounded = pes_packet(0xC0, Some(90_000), None, &[0xBB; 120], false);
    ts.pes(0x0101, 0, &audio_unbounded, 120);
    // Version 1 moves video to 0x0200 and drops audio PID 0x0101 while both unbounded units are
    // open.
    ts.section(0x1000, &pmt_section(1, 1, true, 0x0200, &[], &[(0x1B, 0x0200, &[])]));
    let moved_unit = pes_packet(0xE0, Some(93_600), Some(90_000), &[0xCC; 220], false);
    ts.pes(0x0200, 0x40, &moved_unit, 180);
    ts.null_packets(6);
    ts.out
}

/// Shared PMT PID across two programs, network PID, non-zero PAT section, and PAT swap.
fn seed_shared_pmt_pat_swap() -> Vec<u8> {
    let mut ts = TsWriter::new();
    ts.section(
        PID_PAT,
        &pat_section(7, 0, true, 0, &[(0, 0x0010), (1, 0x1000), (2, 0x1000), (3, 0x1001)]),
    );
    // Ignored PAT section_number != 0.
    ts.section(PID_PAT, &pat_section(7, 0, true, 1, &[(4, 0x1002)]));
    ts.section(0x1000, &pmt_section(1, 0, true, 0x0100, &[], &[(0x1B, 0x0100, &[])]));
    ts.section(0x1000, &pmt_section(2, 0, true, 0x0101, &[], &[(0x0F, 0x0101, &[])]));
    ts.section(0x1001, &pmt_section(3, 0, true, PID_NULL, &[], &[(0x81, 0x0102, &[])]));
    let unit_a = pes_packet(0xE0, Some(10_000), None, &[0x11; 64], true);
    let unit_b = pes_packet(0xC0, Some(10_000), None, &[0x22; 64], true);
    ts.pes(0x0100, 0, &unit_a, 180);
    ts.pes(0x0101, 0, &unit_b, 180);
    // PAT v1 drops program 2 and 3, adds program 4 on 0x1002.
    ts.section(PID_PAT, &pat_section(7, 1, true, 0, &[(1, 0x1000), (4, 0x1002)]));
    ts.section(0x1002, &pmt_section(4, 0, true, 0x0104, &[], &[(0x24, 0x0104, &[])]));
    ts.pes(0x0104, 0, &pes_packet(0xE0, Some(13_600), None, &[0x33; 80], false), 180);
    ts.null_packets(6);
    ts.out
}

/// Sample-AES, DoVi, HEVC, DVB subtitles/teletext/AC3/EAC3, ID3, truncated descriptor, PidConflict.
fn seed_descriptors_crypto_conflict() -> Vec<u8> {
    let mut ts = TsWriter::new();
    ts.section(PID_PAT, &pat_section(2, 0, true, 0, &[(1, 0x1000)]));
    let dovi_hevc: &[u8] = &[
        0xB0, 0x05, 0x01, 0x00, 0x10, 0x35, 0x40, 0x38, 0x0D, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0x02,
    ];
    let dvb_sub: &[u8] = &[0x59, 0x08, b'e', b'n', b'g', 0x10, 0x00, 0x02, 0x00, 0x03];
    let dvb_teletext: &[u8] = &[0x56, 0x05, b's', b'w', b'e', 0x09, 0x00];
    let dvb_ac3: &[u8] = &[0x6A, 0x01, 0x00, 0x0A, 0x04, b'd', b'e', b'u', 0x00];
    let dvb_eac3: &[u8] = &[0x7A, 0x01, 0x00];
    let id3_desc: &[u8] = &[0x26, 0x09, 0x01, 0x00, 0xFF, b'I', b'D', b'3', b' ', 0x00, 0x0F];
    let id3_ext_desc: &[u8] =
        &[0x26, 0x0D, 0xFF, 0xFF, b'I', b'D', b'3', b' ', 0xFF, b'I', b'D', b'3', b' ', 0x00, 0x0F];
    let sample_ac3: &[u8] = &[0x0F, 0x04, b'a', b'c', b'3', b'd'];
    let sample_eac3: &[u8] = &[0x0F, 0x04, b'e', b'c', b'3', b'd'];
    let trunc_desc: &[u8] = &[0x0A, 0x20, b'f', b'r', b'a'];
    let prog_info: &[u8] = &[0x05, 0x04, b'H', b'D', b'M', b'V'];
    let rows: &[(u8, u16, &[u8])] = &[
        (0x24, 0x0100, dovi_hevc),
        (0x06, 0x0101, dvb_sub),
        (0x06, 0x0102, dvb_teletext),
        (0x06, 0x0103, dvb_ac3),
        (0x06, 0x0104, dvb_eac3),
        (0x15, 0x0105, id3_desc),
        (0x15, 0x010B, id3_ext_desc),
        (0xDB, 0x0106, &[]),
        (0xCF, 0x0107, &[]),
        (0xC1, 0x0108, sample_ac3),
        (0xC2, 0x0109, sample_eac3),
        (0x0F, 0x010A, trunc_desc),
        // Map PID 0x1000 listed as an elementary stream triggers PidConflict.
        (0x1B, 0x1000, &[]),
    ];
    ts.section(0x1000, &pmt_section(1, 0, true, 0x0100, prog_info, rows));
    for pid in 0x0100u16..=0x010A {
        let unit = pes_packet(0xE0, Some(90_000 + u64::from(pid) * 100), None, &[0x55; 40], true);
        ts.pes(pid, 0, &unit, 180);
    }
    ts.null_packets(6);
    ts.out
}

/// Multi-section PSI with pointer_field > 0, back-to-back sections, split 3-byte header, next=0.
fn seed_multi_section_psi() -> Vec<u8> {
    let mut ts = TsWriter::new();
    let pat_next = pat_section(3, 0, false, 0, &[(1, 0x1000)]);
    let pat_v1 = pat_section(3, 1, true, 0, &[(1, 0x1000)]);
    let pat_v2 = pat_section(3, 2, true, 0, &[(1, 0x1000), (2, 0x1001)]);

    // First packet carries current_next=0 then v1 back to back with pointer_field=0.
    let mut pkt1_body = [0xFFu8; 184];
    pkt1_body[0] = 0;
    let first_end = 1 + pat_next.len();
    pkt1_body[1..first_end].copy_from_slice(&pat_next);
    let second_end = first_end + pat_v1.len();
    pkt1_body[first_end..second_end].copy_from_slice(&pat_v1);
    let pkt1 = ts.build_packet(PID_PAT, true, 0, None, &pkt1_body, 0);
    ts.emit(pkt1);

    // Split a section's 3-byte header across two packets (2 bytes at end of pkt2, rest in pkt3).
    let mut pkt2_body = [0xFFu8; 184];
    pkt2_body[0] = 181;
    pkt2_body[182] = pat_v2[0];
    pkt2_body[183] = pat_v2[1];
    let pkt2 = ts.build_packet(PID_PAT, true, 0, None, &pkt2_body, 0);
    ts.emit(pkt2);

    // Continuation finishes v2, then another section starts via pointer_field in pkt4.
    let mut pkt3_body = [0xFFu8; 184];
    let rest = &pat_v2[2..];
    pkt3_body[..rest.len()].copy_from_slice(rest);
    let pkt3 = ts.build_packet(PID_PAT, false, 0, None, &pkt3_body, 0);
    ts.emit(pkt3);

    let pmt = pmt_section(1, 0, true, 0x0100, &[], &[(0x1B, 0x0100, &[])]);
    let mut pmt_pkt = [0xFFu8; 184];
    pmt_pkt[0] = 4;
    pmt_pkt[5..5 + pmt.len()].copy_from_slice(&pmt);
    let pkt4 = ts.build_packet(0x1000, true, 0, None, &pmt_pkt, 0);
    ts.emit(pkt4);
    ts.null_packets(6);
    ts.out
}

/// Rapid packed PAT/PMT burst exceeding TABLE_WORK_ALLOWANCE (1 MiB) across all presets.
fn seed_table_debt_hold() -> Vec<u8> {
    let mut ts = TsWriter::new();
    // 26 packets * 11 back-to-back 16-byte PAT sections = 286 applied PATs (> 1.17M base work).
    for packet_index in 0..26u16 {
        let mut body = [0xFFu8; 184];
        body[0] = 0;
        let mut pos = 1usize;
        for sec_index in 0..11u16 {
            let seq = packet_index * 11 + sec_index;
            let pmt_pid = 0x1000 + (seq & 0x03);
            let pat = pat_section(seq, (seq & 0x1F) as u8, true, 0, &[(1, pmt_pid)]);
            body[pos..pos + pat.len()].copy_from_slice(&pat);
            pos += pat.len();
        }
        let pkt = ts.build_packet(PID_PAT, true, 0, None, &body, 0);
        ts.emit(pkt);
    }
    ts.section(0x1000, &pmt_section(1, 1, true, 0x0100, &[], &[(0x1B, 0x0100, &[])]));
    ts.null_packets(12);
    ts.out
}

/// Split PES headers, single-packet bounded, padding/headerless, bad stamps, dupes, scrambled, PCR.
fn seed_pes_edge_cases() -> Vec<u8> {
    let mut ts = TsWriter::new();
    ts.section(PID_PAT, &pat_section(5, 0, true, 0, &[(1, 0x1000)]));
    ts.section(
        0x1000,
        &pmt_section(1, 0, true, 0x0100, &[], &[(0x1B, 0x0100, &[]), (0x0F, 0x0101, &[])]),
    );
    // Split PES header across 2 packets (first packet only carries 5 bytes of the PES header).
    let near_wrap = (1u64 << 33) - 9000;
    let split_pes = pes_packet(0xE0, Some(near_wrap), Some(near_wrap - 3600), &[0x42; 120], false);
    ts.pes(0x0100, 0x40, &split_pes, 5);
    // Single-packet bounded PES (Step::Whole).
    let whole_pes = pes_packet(0xC0, Some(3600), None, &[0x24; 32], true);
    ts.pes(0x0101, 0, &whole_pes, 180);
    // Padding (0xBE) and headerless (0xBF) PES packets.
    ts.pes(0x0101, 0, &[0, 0, 1, 0xBE, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0], 180);
    ts.pes(0x0101, 0, &[0, 0, 1, 0xBF, 0, 4, 1, 2, 3, 4], 180);
    // Bad timestamp (forbidden PTS_DTS_flags '01').
    ts.pes(0x0100, 0, &[0, 0, 1, 0xE0, 0, 10, 0x80, 0x40, 0, 9, 8, 7, 6, 5, 4, 3], 180);
    // Exact 2x/3x duplicate and mutated-payload duplicate.
    let dup = ts.build_packet(0x0100, false, 0, None, &[0x77; 184], 0);
    ts.emit(dup);
    ts.emit(dup);
    ts.emit(dup);
    let mut mutated = dup;
    mutated[180] ^= 0xFF;
    ts.emit(mutated);
    // Scrambled packet on PES PID.
    let scrambled = ts.build_packet(0x0100, true, 0, None, &[0x88; 64], 2);
    ts.emit(scrambled);
    // PCR discontinuity near wrap + invalid PCR ext (>= 300).
    let pcr_wrap = ((1u64 << 33) - 1800) * 300 + 299;
    let pcr_pkt = ts.build_packet(0x0100, false, 0x80, Some(pcr_wrap), &[], 0);
    ts.emit(pcr_pkt);
    let mut bad_pcr = ts.build_packet(0x0100, false, 0, Some(90_000 * 300), &[], 0);
    bad_pcr[10] |= 0x01;
    bad_pcr[11] = 0xFF;
    ts.emit(bad_pcr);
    ts.null_packets(6);
    ts.out
}

/// Ts188 locked, >16 KiB junk (past RESYNC_BUDGET), then M2ts192 lock (PacketSizeChanged).
fn seed_resync_size_change() -> Vec<u8> {
    let mut ts = TsWriter::new();
    ts.section(PID_PAT, &pat_section(9, 0, true, 0, &[(1, 0x1000)]));
    ts.section(0x1000, &pmt_section(1, 0, true, 0x0100, &[], &[(0x1B, 0x0100, &[])]));
    ts.pes(0x0100, 0x40, &pes_packet(0xE0, Some(90_000), None, &[0x12; 100], true), 180);
    ts.null_packets(6);
    let mut out = ts.out;
    // 17 KiB of non-sync junk exceeds RESYNC_BUDGET (16 KiB) so candidate set widens to M2ts192.
    out.resize(out.len() + 17 * 1024, 0x33);

    let mut m2ts = TsWriter::new();
    m2ts.section(PID_PAT, &pat_section(9, 1, true, 0, &[(1, 0x1000)]));
    m2ts.section(0x1000, &pmt_section(1, 1, true, 0x0100, &[], &[(0x1B, 0x0100, &[])]));
    m2ts.pes(0x0100, 0x40, &pes_packet(0xE0, Some(180_000), None, &[0x34; 100], true), 180);
    m2ts.null_packets(6);
    let (packets, _) = m2ts.out.as_chunks::<PACKET_LEN>();
    for (packet_index, packet) in packets.iter().enumerate() {
        let arrival = (packet_index as u32).wrapping_mul(1500) & 0x3FFF_FFFF;
        out.extend_from_slice(&arrival.to_be_bytes());
        out.extend_from_slice(packet);
    }
    out
}

/// One unit that is most of the file, all of it behind the split a fresh demuxer starts at, so a
/// buffer grown too far shows against the size of the input.
fn seed_one_unit() -> Vec<u8> {
    let mut ts = TsWriter::new();
    ts.null_packets(5);
    ts.section(PID_PAT, &pat_section(1, 0, true, 0, &[(1, 0x1000)]));
    ts.section(0x1000, &pmt_section(1, 0, true, 0x0100, &[], &[(0x1B, 0x0100, &[])]));
    ts.pes(0x0100, 0x40, &pes_packet(0xE0, Some(90_000), None, &[0x5A; 4200], true), 180);
    ts.null_packets(1);
    ts.out
}

/// Synthetic `(name, knobs, bytes)` corpus entries for `mpegts_demux`.
pub fn synthetic_seeds() -> Vec<(&'static str, [u8; 4], Vec<u8>)> {
    vec![
        ("syn_pmt_follow", [0x04, 0x03, 0x00, 0x00], seed_pmt_follow()),
        ("syn_pmt_follow_sel", [0x12, 0x0B, 0x24, 0x00], seed_pmt_follow()),
        ("syn_shared_pmt_swap", [0x03, 0x07, 0x08, 0x03], seed_shared_pmt_pat_swap()),
        ("syn_desc_crypto", [0x04, 0x03, 0x00, 0x01], seed_descriptors_crypto_conflict()),
        ("syn_desc_crypto_clean", [0x0B, 0x13, 0x80, 0x03], seed_descriptors_crypto_conflict()),
        ("syn_multi_psi", [0x01, 0x03, 0x00, 0x00], seed_multi_section_psi()),
        ("syn_table_debt", [0x04, 0x03, 0x00, 0x00], seed_table_debt_hold()),
        ("syn_pes_edges", [0x02, 0x17, 0x4C, 0x02], seed_pes_edge_cases()),
        ("syn_one_unit", [0x84, 0x03, 0x00, 0x03], seed_one_unit()),
        ("syn_resync_size", [0x04, 0x03, 0x00, 0x03], seed_resync_size_change()),
        // Structured synthesis opcode seeds (1-byte size selector + 4-byte opcodes).
        (
            "syn_opcodes_a",
            [0x04, 0x0B, 0x02, 0x00],
            vec![
                0, // initial_size Ts188
                0, 0, 0, 1, 0, 1, 0, 1, 1, 1, 0, 0, 2, 0, 0x88, 64, 3, 1, 0x04, 32, 4, 0, 0x08, 40,
                6, 0, 1, 3, 7, 0, 9, 1, 9, 2, 0, 0, 10, 0, 0, 0, 11, 1, 0, 0,
            ],
        ),
        (
            "syn_opcodes_b",
            [0x99, 0x2F, 0x42, 0x01],
            vec![
                1, // initial_size M2ts192
                0, 0, 0, 1, 1, 1, 1, 0x0D, 2, 0, 0x08, 80, 5, 0, 0, 0, 8, 0, 0x55, 0x05, 12, 16,
                0x22, 0, 15, 1, 0, 0, 0, 2, 0, 1, 1, 2, 0, 0x0A, 2, 0, 0x04, 48,
            ],
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_mpeg2_validates_pat_section() {
        let pat = pat_section(1, 0, true, 0, &[(1, 0x1000)]);
        assert_eq!(crc32_mpeg2(&pat), 0);
    }

    #[test]
    fn synthetic_seeds_are_non_empty_and_framed() {
        let seeds = synthetic_seeds();
        assert_eq!(seeds.len(), 12);
        for (name, knobs, bytes) in &seeds {
            assert!(!bytes.is_empty(), "{name} should not be empty");
            if knobs[2] & 0x02 != 0 {
                assert!(bytes.len() > 1 && (bytes.len() - 1).is_multiple_of(4), "{name} alignment");
            }
        }
        let debt = &seeds[6].2;
        assert!(debt.len() >= 26 * PACKET_LEN);
        let resync = &seeds[9].2;
        assert!(resync.len() > 17 * 1024);
    }
}
