#![allow(clippy::disallowed_methods)]

use super::*;

fn plain_vint_ref(data: &[u8], offset: usize) -> Result<(u64, usize, bool), ReadError> {
    let first = *data.get(offset).ok_or(ReadError::Incomplete)?;
    if first == 0 {
        return Err(ReadError::VintTooLong);
    }
    let width = first.leading_zeros() as usize + 1;
    let tail = data.get(offset + 1..offset + width).ok_or(ReadError::Incomplete)?;
    let mask = (0xFFu16 >> width) as u8;
    let mut value = u64::from(first & mask);
    let mut all_ones = (first & mask) == mask;
    let mut idx = 0usize;
    while idx < tail.len() {
        value = (value << 8) | u64::from(tail[idx]);
        all_ones &= tail[idx] == 0xFF;
        idx += 1;
    }
    Ok((value, width, all_ones))
}

#[kani::proof]
#[kani::unwind(12)]
fn read_vint_matches_byte_reference() {
    let data: [u8; 10] = kani::any();
    let data_len: usize = kani::any();
    kani::assume(data_len <= data.len());
    let offset: usize = kani::any();

    let slice = &data[..data_len];
    let got = read_vint(slice, offset);
    let expected = plain_vint_ref(slice, offset);
    assert!(got == expected);

    let remaining = data_len.saturating_sub(offset);
    kani::cover!(got.is_ok() && remaining >= 8, "fast 8-byte chunk path");
    kani::cover!(got.is_ok() && remaining < 8, "short tail copy path");
    kani::cover!(matches!(got, Ok((_, _, true))), "all-ones marker");
    kani::cover!(got == Err(ReadError::Incomplete), "incomplete vint");
    kani::cover!(got == Err(ReadError::VintTooLong), "zero leading byte");
}

#[kani::proof]
#[kani::unwind(10)]
fn write_size_is_minimal_and_round_trips() {
    let value: u64 = kani::any();
    kani::assume(value <= MAX_VINT_DATA);

    let width = vint_size_len(value);
    assert!((1..=8).contains(&width));
    assert!(value < (1u64 << (7 * width)) - 1);
    if width > 1 {
        assert!(value >= (1u64 << (7 * (width - 1))) - 1);
    }

    let mut encoded = Vec::with_capacity(8);
    write_size(&mut encoded, value);
    assert!(encoded.len() == width);

    let decoded = read_size(&encoded, 0);
    assert!(decoded == Ok((Some(value), width)));

    kani::cover!(width == 1, "1-byte size");
    kani::cover!(width == 4, "4-byte size");
    kani::cover!(width == 8, "8-byte size");
    kani::cover!(value == MAX_VINT_DATA, "maximum definite size");
}

#[kani::proof]
#[kani::unwind(10)]
fn write_size_fixed_round_trips_and_marks_unknown() {
    let width: usize = kani::any();
    kani::assume((1..=8).contains(&width));
    let all_ones = (1u64 << (7 * width)) - 1;
    let value: u64 = kani::any();
    kani::assume(value <= all_ones);

    let mut encoded = Vec::with_capacity(8);
    write_size_fixed(&mut encoded, value, width);
    assert!(encoded.len() == width);

    let expected = if value == all_ones { None } else { Some(value) };
    assert!(read_size(&encoded, 0) == Ok((expected, width)));

    kani::cover!(expected.is_some(), "definite fixed-width size");
    kani::cover!(expected.is_none(), "unknown all-ones size");
}

#[kani::proof]
#[kani::unwind(10)]
fn reserve_and_patch_size_round_trip() {
    let data_len: u64 = kani::any();
    kani::assume(data_len <= MAX_VINT_DATA);

    let mut encoded = Vec::with_capacity(12);
    encoded.push(0xAA);
    let slot = reserve_size(&mut encoded);
    assert!(slot == 1);
    assert!(encoded.len() == 1 + BACKPATCH_SIZE_LEN);

    patch_size(&mut encoded, slot, data_len);
    assert!(read_size(&encoded, slot) == Ok((Some(data_len), BACKPATCH_SIZE_LEN)));
    assert!(encoded[0] == 0xAA);

    kani::cover!(data_len == 0, "patched zero");
    kani::cover!(data_len == MAX_VINT_DATA, "patched max");
}

#[kani::proof]
#[kani::unwind(10)]
fn write_uint_is_minimal_and_round_trips() {
    let value: u64 = kani::any();
    let width = uint_len(value);
    assert!((1..=8).contains(&width));
    if width > 1 {
        assert!((value >> (8 * (width - 1))) != 0);
    }
    if width < 8 {
        assert!((value >> (8 * width)) == 0);
    }

    let mut encoded = Vec::with_capacity(16);
    write_uint(&mut encoded, id::TIMESTAMP_SCALE, value);

    let id_len = id::TIMESTAMP_SCALE.len();
    assert!(encoded.len() == id_len + 1 + width);
    assert!(&encoded[..id_len] == id::TIMESTAMP_SCALE);
    assert!(encoded[id_len] == (0x80 | width as u8));

    let payload = &encoded[id_len + 1..];
    let mut decoded = 0u64;
    let mut idx = 0usize;
    while idx < width {
        decoded = (decoded << 8) | u64::from(payload[idx]);
        idx += 1;
    }
    assert!(decoded == value);

    kani::cover!(width == 1, "1-byte uint");
    kani::cover!(width == 8, "8-byte uint");
}

#[kani::proof]
fn end_within_matches_wide_arithmetic() {
    let start: usize = kani::any();
    let size: u64 = kani::any();
    let space: u64 = kani::any();

    let got = end_within(start, size, space);
    let limit = space.min(usize::MAX as u64) as u128;
    let wide_end = (start as u128) + (size as u128);

    if wide_end <= limit {
        assert!(got == Ok(wide_end as usize));
    } else {
        assert!(got.is_err());
    }

    kani::cover!(got.is_ok(), "end fits in space");
    kani::cover!(
        got.is_err() && (start as u64).checked_add(size).is_none(),
        "u64 addition overflow"
    );
    kani::cover!(got.is_err() && (start as u64).checked_add(size).is_some(), "exceeds space limit");
}

#[kani::proof]
#[kani::unwind(12)]
fn read_element_header_never_panics_and_advances() {
    let data: [u8; 10] = kani::any();
    let data_len: usize = kani::any();
    kani::assume(data_len <= data.len());
    let offset: usize = kani::any();

    let slice = &data[..data_len];
    if let Ok(header) = read_element_header(slice, offset) {
        assert!(offset < data_len);
        assert!(!header.id.is_empty());
        assert!(header.id.len() <= 8);
        assert!(header.data_start > offset + header.id.len());
        assert!(header.data_start <= data_len);
        let base = slice.as_ptr() as usize;
        let id_ptr = header.id.as_ptr() as usize;
        assert!(id_ptr == base + offset);
        kani::cover!(header.size.is_some(), "definite element header");
        kani::cover!(header.size.is_none(), "unknown-size element header");
    }
}

#[cfg(feature = "mkv_demux")]
#[kani::proof]
#[kani::unwind(10)]
fn child_walk_terminates_and_stays_in_bounds() {
    let data: [u8; 8] = kani::any();
    let data_len: usize = kani::any();
    kani::assume(data_len <= data.len());
    let slice = &data[..data_len];
    let base = slice.as_ptr() as usize;
    let slice_end = base + data_len;

    let mut cursor = 0usize;
    let mut yielded = 0usize;
    let max_children = data_len / 2;

    loop {
        let prev = cursor;
        match child(slice, &mut cursor, UNSAID) {
            Ok(Some((elem_id, body))) => {
                yielded += 1;
                assert!(yielded <= max_children);
                assert!(cursor > prev);
                assert!(cursor <= data_len);

                let id_ptr = elem_id.as_ptr() as usize;
                let body_ptr = body.as_ptr() as usize;
                assert!(id_ptr >= base && id_ptr + elem_id.len() <= slice_end);
                assert!(body_ptr >= base && body_ptr + body.len() <= slice_end);
                assert!(body_ptr + body.len() == base + cursor);
            }
            Ok(None) => {
                assert!(cursor == data_len);
                kani::cover!(yielded >= 2, "walked multiple children cleanly");
                break;
            }
            Err(_) => {
                kani::cover!(yielded >= 1, "errored after yielding a child");
                break;
            }
        }
    }
}

#[kani::proof]
#[kani::unwind(10)]
fn read_string_stops_at_first_nul() {
    let data: [u8; 8] = kani::any();
    let data_len: usize = kani::any();
    kani::assume(data_len <= data.len());
    let slice = &data[..data_len];

    let out = read_string(slice);
    assert!(out.len() <= data_len);
    let mut idx = 0usize;
    while idx < out.len() {
        assert!(out[idx] == slice[idx]);
        assert!(out[idx] != 0);
        idx += 1;
    }
    if out.len() < data_len {
        assert!(slice[out.len()] == 0);
    }

    kani::cover!(out.len() < data_len, "trimmed at nul");
    kani::cover!(out.len() == data_len && data_len > 0, "no nul byte");
}
