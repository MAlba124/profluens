#![allow(clippy::disallowed_methods)]

use super::*;

#[kani::proof]
#[kani::unwind(10)]
fn de_emulate_is_bounded_and_preserves_tail() {
    let body: [u8; 8] = kani::any();
    let body_len: usize = kani::any();
    kani::assume(body_len <= body.len());

    let initial_out: [u8; 8] = kani::any();
    let mut out = initial_out;
    let out_len: usize = kani::any();
    kani::assume(out_len <= out.len());

    let written = de_emulate(&body[..body_len], &mut out[..out_len]);
    assert!(written <= body_len);
    assert!(written <= out_len);

    let mut tail_idx = written;
    while tail_idx < out.len() {
        assert!(out[tail_idx] == initial_out[tail_idx]);
        tail_idx += 1;
    }

    kani::cover!(written < body_len && written < out_len, "removed emulation byte");
    kani::cover!(written == out_len && out_len < body_len, "truncated to output capacity");
}

#[kani::proof]
#[kani::unwind(10)]
fn push_ebsp_avoids_start_codes_and_round_trips() {
    let rbsp: [u8; 5] = kani::any();
    let rbsp_len: usize = kani::any();
    kani::assume(rbsp_len <= rbsp.len());
    let input = &rbsp[..rbsp_len];

    // At most one 0x03 byte can be inserted per two zeros, so 10 bytes never reallocates.
    let mut ebsp = Vec::with_capacity(10);
    push_ebsp(input, &mut ebsp);

    assert!(ebsp.len() >= rbsp_len);
    assert!(ebsp.len() <= rbsp_len + rbsp_len / 2);

    let mut scan = 0usize;
    while scan + 2 < ebsp.len() {
        let forbidden = ebsp[scan] == 0 && ebsp[scan + 1] == 0 && ebsp[scan + 2] <= 0x02;
        assert!(!forbidden);
        scan += 1;
    }

    let mut decoded = [0u8; 5];
    let written = de_emulate(&ebsp, &mut decoded);
    assert!(written == rbsp_len);
    let mut cmp_idx = 0usize;
    while cmp_idx < rbsp_len {
        assert!(decoded[cmp_idx] == input[cmp_idx]);
        cmp_idx += 1;
    }

    kani::cover!(ebsp.len() == rbsp_len + 1, "one emulation byte inserted");
    kani::cover!(ebsp.len() >= rbsp_len + 2, "two emulation bytes inserted");
}

#[kani::proof]
#[kani::unwind(10)]
fn bit_writer_and_reader_u_round_trip() {
    let prefix_bits: u32 = kani::any();
    kani::assume(prefix_bits <= 7);
    let prefix_raw: u32 = kani::any();
    let prefix_val = if prefix_bits == 0 { 0 } else { prefix_raw & ((1u32 << prefix_bits) - 1) };

    let width: u32 = kani::any();
    kani::assume(width <= 32);
    let value: u32 = kani::any();
    kani::assume(width == 32 || value < (1u64 << width) as u32);

    let mut writer = BitWriter { bytes: Vec::with_capacity(16), free: 0 };
    writer.u(prefix_val, prefix_bits);
    writer.u(value, width);
    assert!(writer.bit_len() == prefix_bits + width);

    let mut reader = BitReader::new(writer.as_bytes());
    let got_prefix = reader.u(prefix_bits);
    let got_value = reader.u(width);

    assert!(got_prefix == prefix_val);
    assert!(got_value == value);
    assert!(reader.bit_pos() == (prefix_bits + width) as usize);
    assert!(!reader.overran());

    kani::cover!(width == 0, "zero-width read");
    kani::cover!(width == 32 && prefix_bits > 0, "unaligned 32-bit field");
}

#[kani::proof]
#[kani::unwind(10)]
fn bit_writer_and_reader_ue_round_trip() {
    let value: u32 = kani::any();

    let mut writer = BitWriter { bytes: Vec::with_capacity(16), free: 0 };
    writer.ue(value);

    let mut reader = BitReader::new(writer.as_bytes());
    let got = reader.ue();

    assert!(got == value);
    assert!(!reader.overran());
    assert!(reader.bit_pos() == writer.bit_len() as usize);

    kani::cover!(value == 0, "ue zero");
    kani::cover!(value == u32::MAX, "ue max");
}

#[kani::proof]
#[kani::unwind(10)]
fn bit_writer_and_reader_se_round_trip() {
    let value: i32 = kani::any();

    let mut writer = BitWriter { bytes: Vec::with_capacity(16), free: 0 };
    writer.se(value);

    let mut reader = BitReader::new(writer.as_bytes());
    let got = reader.se();

    assert!(got == value);
    assert!(!reader.overran());
    assert!(reader.bit_pos() == writer.bit_len() as usize);

    kani::cover!(value == 0, "se zero");
    kani::cover!(value == i32::MAX, "se max");
    kani::cover!(value == i32::MIN, "se min");
}

#[kani::proof]
#[kani::unwind(10)]
fn bit_reader_arbitrary_input_never_panics() {
    let data: [u8; 5] = kani::any();
    let data_len: usize = kani::any();
    kani::assume(data_len <= data.len());
    let slice = &data[..data_len];

    let mut reader = BitReader::new(slice);
    let action: u8 = kani::any();
    match action % 4 {
        0 => {
            let width: u32 = kani::any();
            kani::assume(width <= 32);
            let _ = reader.u(width);
            assert!(reader.overran() == (reader.bit_pos().div_ceil(8) > data_len));
        }
        1 => {
            let _ = reader.flag();
            assert!(reader.overran() == (data_len == 0));
        }
        2 => {
            let _ = reader.ue();
        }
        _ => {
            let _ = reader.se();
        }
    }

    if reader.bit_pos().div_ceil(8) > data_len {
        assert!(reader.overran());
    }
    kani::cover!(reader.overran(), "reader overran input");
    kani::cover!(!reader.overran() && data_len > 0, "reader stayed within input");
}

#[kani::proof]
#[kani::unwind(10)]
fn more_rbsp_data_matches_trailing_stop_bit() {
    let payload_bits: u32 = kani::any();
    kani::assume(payload_bits <= 24);
    let raw_payload: u32 = kani::any();
    let payload = if payload_bits == 0 { 0 } else { raw_payload & ((1u32 << payload_bits) - 1) };

    let mut writer = BitWriter { bytes: Vec::with_capacity(8), free: 0 };
    writer.u(payload, payload_bits);
    writer.rbsp_trailing_bits();
    assert!(writer.bit_len().is_multiple_of(8));

    let mut reader = BitReader::new(writer.as_bytes());
    let probe: u32 = kani::any();
    kani::assume(probe <= writer.bit_len());
    let _ = reader.u(probe);

    assert!(reader.more_rbsp_data() == (probe < payload_bits));
    kani::cover!(probe < payload_bits, "before trailing stop bit");
    kani::cover!(probe == payload_bits, "at trailing stop bit");
}
