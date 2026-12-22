use super::*;
use crate::mpegts::time::TS_MODULUS;

fn encode_timestamp(prefix: u8, ticks: u64) -> [u8; 5] {
    [
        (prefix << 4) | (((ticks >> 30) as u8 & 0x07) << 1) | 1,
        (ticks >> 22) as u8,
        (((ticks >> 15) as u8) << 1) | 1,
        (ticks >> 7) as u8,
        ((ticks as u8) << 1) | 1,
    ]
}

#[kani::proof]
fn timestamp_unpacking_validates_prefix_markers_and_round_trips() {
    let raw: [u8; 6] = kani::any();
    let slice_len: usize = kani::any();
    let prefix: u8 = kani::any();
    kani::assume(slice_len <= 6);

    let unpacked = timestamp(&raw[..slice_len], prefix);
    if slice_len < 5 {
        assert!(unpacked.is_none());
    } else {
        let prefix_ok = (raw[0] >> 4) == prefix;
        let markers_ok = (raw[0] & 1 == 1) && (raw[2] & 1 == 1) && (raw[4] & 1 == 1);
        assert!(unpacked.is_some() == (prefix_ok && markers_ok));
        if let Some(ticks) = unpacked {
            assert!(ticks < TS_MODULUS);
        }
    }

    let valid_prefix: u8 = kani::any();
    let valid_ticks: u64 = kani::any();
    kani::assume(valid_prefix < 16);
    kani::assume(valid_ticks < TS_MODULUS);

    let encoded = encode_timestamp(valid_prefix, valid_ticks);
    assert!(timestamp(&encoded, valid_prefix) == Some(valid_ticks));

    let corrupt_idx: usize = kani::any();
    kani::assume(corrupt_idx == 0 || corrupt_idx == 2 || corrupt_idx == 4);
    let mut bad_marker = encoded;
    bad_marker[corrupt_idx] &= 0xFE;
    assert!(timestamp(&bad_marker, valid_prefix).is_none());

    kani::cover!(slice_len < 5, "short slice rejected");
    kani::cover!(slice_len >= 5 && (raw[0] >> 4) != prefix, "prefix mismatch rejected");
    kani::cover!(
        slice_len >= 5 && (raw[0] >> 4) == prefix && (raw[0] & 1 == 0),
        "first marker bit cleared"
    );
    kani::cover!(
        slice_len >= 5 && (raw[0] >> 4) == prefix && (raw[2] & 1 == 0),
        "middle marker bit cleared"
    );
    kani::cover!(
        slice_len >= 5 && (raw[0] >> 4) == prefix && (raw[4] & 1 == 0),
        "last marker bit cleared"
    );
    kani::cover!(unpacked == Some(0), "zero timestamp");
    kani::cover!(unpacked == Some(TS_MODULUS - 1), "max 33-bit timestamp");
}

#[kani::proof]
fn parse_pes_header_max_buffer_never_returns_none() {
    let raw: [u8; PES_HEADER_MAX] = kani::any();
    let result = parse_pes_header(&raw);
    assert!(result != Ok(None));

    let start_ok = raw[0] == 0 && raw[1] == 0 && raw[2] == 1;
    let stream_id = raw[3];
    let packet_length = u16::from_be_bytes([raw[4], raw[5]]);
    let no_opt_header = stream_id == STREAM_ID_PADDING || is_headerless(stream_id);

    match result {
        Err(PesError::StartCode) => {
            assert!(!start_ok);
        }
        Err(PesError::Syntax) => {
            assert!(start_ok && !no_opt_header);
            assert!(raw[6] & 0xC0 != 0x80);
        }
        Err(PesError::Length) => {
            assert!(start_ok && !no_opt_header);
            assert!(raw[6] & 0xC0 == 0x80);
            assert!(packet_length != 0);
            assert!(usize::from(packet_length) < 3 + usize::from(raw[8]));
        }
        Ok(Some(hdr)) => {
            assert!(start_ok);
            assert!(hdr.stream_id == stream_id);
            assert!(hdr.header_len >= 6);
            assert!(usize::from(hdr.header_len) <= PES_HEADER_MAX);

            if no_opt_header {
                assert!(hdr.header_len == 6);
                assert!(hdr.pts.is_none());
                assert!(hdr.dts.is_none());
                assert!(hdr.payload_len == Some(u32::from(packet_length)));
                let expected_flags = if stream_id == STREAM_ID_PADDING { PH_PADDING } else { 0 };
                assert!(hdr.flags == expected_flags);
            } else {
                assert!(raw[6] & 0xC0 == 0x80);
                assert!(hdr.header_len == 9 + u16::from(raw[8]));
                assert!(hdr.flags & PH_PADDING == 0);
                assert!((hdr.flags & PH_SCRAMBLED != 0) == (raw[6] & 0x30 != 0));
                assert!((hdr.flags & PH_DATA_ALIGNED != 0) == (raw[6] & 0x04 != 0));

                if let Some(pts) = hdr.pts {
                    assert!(pts < TS_MODULUS);
                }
                if let Some(dts) = hdr.dts {
                    assert!(dts < TS_MODULUS);
                    assert!(hdr.pts.is_some());
                }
                let bad_ts = hdr.flags & PH_BAD_TIMESTAMP != 0;
                if bad_ts {
                    assert!(hdr.pts.is_none() && hdr.dts.is_none());
                }

                match raw[7] >> 6 {
                    0b00 => {
                        assert!(hdr.pts.is_none() && hdr.dts.is_none() && !bad_ts);
                    }
                    0b01 => {
                        assert!(hdr.pts.is_none() && hdr.dts.is_none() && bad_ts);
                    }
                    0b10 => {
                        assert!(hdr.dts.is_none() && (hdr.pts.is_some() != bad_ts));
                    }
                    0b11 => {
                        assert!((hdr.pts.is_some() && hdr.dts.is_some()) != bad_ts);
                    }
                    _ => unreachable!(),
                }

                if packet_length == 0 {
                    assert!(hdr.payload_len.is_none());
                } else {
                    let payload_len = hdr.payload_len.expect("bounded pes has payload_len");
                    assert!(
                        usize::from(hdr.header_len) + payload_len as usize
                            == 6 + usize::from(packet_length)
                    );
                }
            }
        }
        Ok(None) => unreachable!(),
    }

    kani::cover!(result == Err(PesError::StartCode), "bad start code");
    kani::cover!(result == Err(PesError::Syntax), "bad marker bits");
    kani::cover!(result == Err(PesError::Length), "packet length too small");
    kani::cover!(matches!(result, Ok(Some(hdr)) if hdr.flags == PH_PADDING), "padding stream");
    kani::cover!(
        matches!(result, Ok(Some(hdr)) if is_headerless(hdr.stream_id)),
        "headerless stream"
    );
    kani::cover!(
        matches!(result, Ok(Some(hdr)) if hdr.pts.is_some() && hdr.dts.is_none()),
        "pts only"
    );
    kani::cover!(
        matches!(result, Ok(Some(hdr)) if hdr.pts.is_some() && hdr.dts.is_some()),
        "pts and dts"
    );
    kani::cover!(
        matches!(result, Ok(Some(hdr)) if (hdr.flags & PH_BAD_TIMESTAMP != 0) && (raw[7] >> 6 == 0b01)),
        "forbidden pts_dts_flags 01"
    );
    kani::cover!(
        matches!(result, Ok(Some(hdr)) if (hdr.flags & PH_BAD_TIMESTAMP != 0) && (raw[7] >> 6 == 0b11)),
        "malformed pts or dts"
    );
    kani::cover!(
        matches!(result, Ok(Some(hdr)) if hdr.header_len == PES_HEADER_MAX as u16),
        "max optional header length"
    );
    kani::cover!(
        matches!(result, Ok(Some(hdr)) if hdr.payload_len.is_none()),
        "unbounded pes packet"
    );
    kani::cover!(
        matches!(result, Ok(Some(hdr)) if hdr.payload_len.is_some() && hdr.header_len >= 9),
        "bounded standard pes packet"
    );
}

#[kani::proof]
#[kani::unwind(6)]
fn parse_pes_header_arbitrary_slice_bounds() {
    let raw: [u8; 24] = kani::any();
    let slice_len: usize = kani::any();
    kani::assume(slice_len <= 24);

    let data = &raw[..slice_len];
    let result = parse_pes_header(data);

    if slice_len < 6 {
        let check_len = slice_len.min(3);
        let prefix = [0u8, 0, 1];
        if data[..check_len] == prefix[..check_len] {
            assert!(result == Ok(None));
        } else {
            assert!(result == Err(PesError::StartCode));
        }
    }

    if let Ok(Some(hdr)) = result {
        assert!(hdr.header_len >= 6);
        assert!(usize::from(hdr.header_len) <= slice_len);
        assert!(hdr.stream_id == data[3]);
        if let Some(pts) = hdr.pts {
            assert!(pts < TS_MODULUS);
        }
        if let Some(dts) = hdr.dts {
            assert!(dts < TS_MODULUS);
            assert!(hdr.pts.is_some());
        }
    }

    kani::cover!(slice_len == 0 && result == Ok(None), "empty slice needs more bytes");
    kani::cover!(
        slice_len > 0 && slice_len < 6 && result == Err(PesError::StartCode),
        "short slice bad start code"
    );
    kani::cover!(slice_len == 5 && result == Ok(None), "five bytes valid prefix needs more");
    kani::cover!(
        slice_len == 6 && matches!(result, Ok(Some(hdr)) if hdr.header_len == 6),
        "six byte headerless complete"
    );
    kani::cover!(slice_len == 7 && result == Ok(None), "truncated fixed header");
    kani::cover!(slice_len >= 9 && result == Ok(None), "truncated optional header");
    kani::cover!(
        matches!(result, Ok(Some(hdr)) if hdr.pts.is_some() && hdr.dts.is_some()),
        "complete pts and dts"
    );
}

#[kani::proof]
#[kani::unwind(12)]
fn parse_mpeg1_pes_header_bounded_slice_invariants() {
    let raw: [u8; 16] = kani::any();
    let slice_len: usize = kani::any();
    kani::assume(slice_len <= 16);

    let data = &raw[..slice_len];
    let result = parse_mpeg1_pes_header(data);

    if slice_len >= 6 {
        let packet_length = u16::from_be_bytes([data[4], data[5]]);
        if slice_len >= 6 + usize::from(packet_length) {
            assert!(result != Ok(None));
        }
    }

    if let Ok(Some(hdr)) = result {
        assert!(hdr.header_len >= 6);
        assert!(usize::from(hdr.header_len) <= slice_len);
        assert!(hdr.stream_id == data[3]);
        let packet_length = u16::from_be_bytes([data[4], data[5]]);
        let payload_len = hdr.payload_len.expect("mpeg1 pes always has payload_len");
        assert!(
            usize::from(hdr.header_len) + payload_len as usize == 6 + usize::from(packet_length)
        );
        if let Some(pts) = hdr.pts {
            assert!(pts < TS_MODULUS);
        }
        if let Some(dts) = hdr.dts {
            assert!(dts < TS_MODULUS);
            assert!(hdr.pts.is_some());
        }
        if hdr.flags & PH_BAD_TIMESTAMP != 0 {
            assert!(hdr.pts.is_none() && hdr.dts.is_none());
        }
    }

    kani::cover!(result == Ok(None), "mpeg1 needs more bytes");
    kani::cover!(result == Err(PesError::StartCode), "mpeg1 start code error");
    kani::cover!(result == Err(PesError::Syntax), "mpeg1 syntax error");
    kani::cover!(result == Err(PesError::Length), "mpeg1 length error");
    kani::cover!(
        matches!(result, Ok(Some(hdr)) if hdr.flags == PH_PADDING),
        "mpeg1 padding stream"
    );
    kani::cover!(
        matches!(result, Ok(Some(hdr)) if hdr.pts.is_none() && hdr.dts.is_none() && hdr.header_len > 6 && hdr.flags == 0),
        "mpeg1 0x0f no timestamps"
    );
    kani::cover!(
        matches!(result, Ok(Some(hdr)) if hdr.pts.is_some() && hdr.dts.is_none() && hdr.header_len >= 14),
        "mpeg1 stuffing std buffer and pts"
    );
    kani::cover!(
        matches!(result, Ok(Some(hdr)) if hdr.pts.is_some() && hdr.dts.is_some()),
        "mpeg1 pts and dts"
    );
    kani::cover!(
        matches!(result, Ok(Some(hdr)) if hdr.flags & PH_BAD_TIMESTAMP != 0),
        "mpeg1 bad timestamp"
    );
}
