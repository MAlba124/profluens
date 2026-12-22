use super::*;
use crate::mpegts::time::{PCR_MODULUS, TS_MODULUS, pcr_to_90k};

#[kani::proof]
fn parse_packet_arbitrary_bytes_invariants() {
    let raw: [u8; PACKET_LEN] = kani::any();
    let header_pid = pid_of(&raw);
    assert!(usize::from(header_pid) < PID_COUNT);
    assert!(header_pid <= PID_NULL);

    let result = parse_packet(&raw);
    let control = (raw[3] >> 4) & 0x03;

    match result {
        Err(PacketError::Sync) => {
            assert!(raw[0] != SYNC_BYTE);
        }
        Err(PacketError::TransportError) => {
            assert!(raw[0] == SYNC_BYTE);
            assert!(raw[1] & 0x80 != 0);
        }
        Err(PacketError::ReservedControl) => {
            assert!(raw[0] == SYNC_BYTE);
            assert!(raw[1] & 0x80 == 0);
            assert!(control == 0);
        }
        Err(PacketError::AdaptationLength) => {
            assert!(raw[0] == SYNC_BYTE);
            assert!(raw[1] & 0x80 == 0);
            assert!(control == 2 || control == 3);
            let adapt_len = usize::from(raw[4]);
            let max_adapt = if control == 3 { 182 } else { 183 };
            let too_long = adapt_len > max_adapt;
            let short_pcr = adapt_len > 0 && (raw[5] & 0x10 != 0) && adapt_len < 7;
            assert!(too_long || short_pcr);
        }
        Ok(pkt) => {
            assert!(raw[0] == SYNC_BYTE);
            assert!(raw[1] & 0x80 == 0);
            assert!(control >= 1 && control <= 3);
            assert!(pkt.pid == header_pid);
            assert!(usize::from(pkt.pid) < PID_COUNT);
            assert!(pkt.continuity < 16);
            assert!(pkt.continuity == (raw[3] & 0x0F));
            assert!(pkt.scrambling < 4);
            assert!(pkt.scrambling == (raw[3] >> 6));
            assert!(pkt.payload_start >= 4);
            assert!(usize::from(pkt.payload_start) <= PACKET_LEN);

            let body = payload(&raw, &pkt);
            assert!(body.len() == PACKET_LEN - usize::from(pkt.payload_start));
            assert!((pkt.flags & PF_PAYLOAD != 0) == !body.is_empty());
            assert!((pkt.flags & PF_UNIT_START != 0) == (raw[1] & 0x40 != 0));
            assert!((pkt.flags & PF_PRIORITY != 0) == (raw[1] & 0x20 != 0));

            let has_pcr = pkt.flags & PF_PCR != 0;
            let has_bad_pcr = pkt.flags & PF_PCR_INVALID != 0;
            assert!(!(has_pcr && has_bad_pcr));
            if has_pcr {
                assert!(pkt.pcr < PCR_MODULUS);
                assert!(pcr_to_90k(pkt.pcr) < TS_MODULUS);
                assert!(control >= 2 && raw[4] >= 7 && (raw[5] & 0x10 != 0));
            } else {
                assert!(pkt.pcr == 0);
            }

            if control == 1 {
                assert!(pkt.payload_start == 4);
                assert!(body.len() == 184);
                assert!(
                    pkt.flags
                        & (PF_DISCONTINUITY
                            | PF_RANDOM_ACCESS
                            | PF_ES_PRIORITY
                            | PF_PCR
                            | PF_PCR_INVALID)
                        == 0
                );
            } else if control == 2 {
                assert!(usize::from(raw[4]) <= 183);
                assert!(usize::from(pkt.payload_start) == PACKET_LEN);
                assert!(body.is_empty());
            } else {
                assert!(usize::from(raw[4]) <= 182);
                assert!(usize::from(pkt.payload_start) == 5 + usize::from(raw[4]));
                assert!(!body.is_empty());
            }
        }
    }

    kani::cover!(result == Err(PacketError::Sync), "sync error");
    kani::cover!(result == Err(PacketError::TransportError), "transport error");
    kani::cover!(result == Err(PacketError::ReservedControl), "reserved control");
    kani::cover!(
        result == Err(PacketError::AdaptationLength) && control == 3 && raw[4] == 183,
        "adaptation too long with payload"
    );
    kani::cover!(
        result == Err(PacketError::AdaptationLength) && control == 2 && raw[4] == 184,
        "adaptation too long without payload"
    );
    kani::cover!(
        result == Err(PacketError::AdaptationLength) && raw[4] > 0 && raw[4] < 7,
        "adaptation too short for pcr"
    );
    kani::cover!(matches!(result, Ok(_)) && control == 1, "payload only");
    kani::cover!(matches!(result, Ok(_)) && control == 2 && raw[4] == 0, "empty adaptation only");
    kani::cover!(matches!(result, Ok(_)) && control == 2 && raw[4] == 183, "full adaptation only");
    kani::cover!(
        matches!(result, Ok(_)) && control == 3 && raw[4] == 182,
        "max adaptation with one payload byte"
    );
    kani::cover!(
        matches!(result, Ok(pkt) if pkt.flags & PF_PCR != 0 && pkt.pcr == PCR_MODULUS - 1),
        "max valid pcr"
    );
    kani::cover!(
        matches!(result, Ok(pkt) if pkt.flags & PF_PCR_INVALID != 0),
        "invalid pcr extension"
    );
    kani::cover!(matches!(result, Ok(pkt) if pkt.pid == PID_PAT), "pat pid");
    kani::cover!(matches!(result, Ok(pkt) if pkt.pid == PID_NULL), "null pid");
}

#[kani::proof]
fn payload_accessor_never_panics_for_any_offset() {
    let raw: [u8; PACKET_LEN] = kani::any();
    let payload_start: u8 = kani::any();
    let pkt =
        Packet { pcr: 0, pid: PID_PAT, flags: 0, scrambling: 0, continuity: 0, payload_start };

    let body = payload(&raw, &pkt);
    let start = usize::from(payload_start);
    if start <= PACKET_LEN {
        assert!(body.len() == PACKET_LEN - start);
        if !body.is_empty() {
            let probe: usize = kani::any();
            kani::assume(probe < body.len());
            assert!(body[probe] == raw[start + probe]);
        }
    } else {
        assert!(body.is_empty());
    }

    kani::cover!(start == 0, "offset zero");
    kani::cover!(start == PACKET_LEN, "offset at packet end");
    kani::cover!(start > PACKET_LEN, "offset past packet end");
}

#[kani::proof]
fn pcr_encoding_round_trips_and_validates_extension() {
    let base: u64 = kani::any();
    let ext: u64 = kani::any();
    let reserved: u8 = kani::any();
    kani::assume(base < TS_MODULUS);
    kani::assume(ext < 512);

    let mut raw = [0u8; PACKET_LEN];
    raw[0] = SYNC_BYTE;
    raw[1] = 0x01;
    raw[2] = 0x00;
    raw[3] = 0x30;
    raw[4] = 7;
    raw[5] = 0x10;
    raw[6] = (base >> 25) as u8;
    raw[7] = (base >> 17) as u8;
    raw[8] = (base >> 9) as u8;
    raw[9] = (base >> 1) as u8;
    raw[10] = (((base & 1) as u8) << 7) | ((reserved & 0x3F) << 1) | ((ext >> 8) as u8);
    raw[11] = ext as u8;

    let pkt = parse_packet(&raw).expect("valid adaptation packet");
    assert!(pkt.payload_start == 12);

    if ext < 300 {
        assert!(pkt.flags & PF_PCR != 0);
        assert!(pkt.flags & PF_PCR_INVALID == 0);
        assert!(pkt.pcr == base * 300 + ext);
        assert!(pkt.pcr < PCR_MODULUS);
    } else {
        assert!(pkt.flags & PF_PCR == 0);
        assert!(pkt.flags & PF_PCR_INVALID != 0);
        assert!(pkt.pcr == 0);
    }

    kani::cover!(base == 0 && ext == 0, "zero pcr");
    kani::cover!(base == TS_MODULUS - 1 && ext == 299, "max valid pcr");
    kani::cover!(ext == 300, "first invalid extension");
    kani::cover!(ext == 511, "max invalid extension");
}
