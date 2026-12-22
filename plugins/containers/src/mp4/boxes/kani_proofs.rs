#![allow(clippy::disallowed_methods)]

use super::*;

#[kani::proof]
fn read_box_header_is_bounded_and_advances() {
    let data: [u8; 24] = kani::any();
    let data_len: usize = kani::any();
    kani::assume(data_len <= data.len());
    let offset: usize = kani::any();

    let slice = &data[..data_len];
    match read_box_header(slice, offset) {
        Ok(header) => {
            assert!(offset < data_len);
            assert!(header.body_start >= offset + 8);
            assert!(header.body_start <= header.end);
            assert!(header.end <= data_len);
            assert!(header.end > offset);

            let body = header.body(slice);
            assert!(body.len() == header.end - header.body_start);

            let size32 = u32::from_be_bytes([
                slice[offset],
                slice[offset + 1],
                slice[offset + 2],
                slice[offset + 3],
            ]);
            kani::cover!(size32 == 0, "size zero runs to end");
            kani::cover!(size32 == 1, "64-bit largesize box");
            kani::cover!(size32 >= 8, "standard 32-bit size box");
            kani::cover!(header.kind == fourcc(b"uuid"), "uuid extended box");
        }
        Err(BoxError::Truncated(_)) => {
            kani::cover!(true, "truncated box header or payload");
        }
        Err(BoxError::Malformed(_)) => {
            kani::cover!(true, "malformed box size");
        }
    }
}

#[kani::proof]
#[kani::unwind(6)]
fn for_each_child_terminates_and_matches_find_child() {
    let data: [u8; 20] = kani::any();
    let data_len: usize = kani::any();
    kani::assume(data_len <= data.len());
    let slice = &data[..data_len];
    let target: FourCc = kani::any();

    let mut count = 0usize;
    let mut prev_end = 0usize;
    let mut first_match: Option<BoxHeader> = None;

    let walk = for_each_child(slice, |header| {
        count += 1;
        assert!(count <= data_len / 8);
        assert!(header.body_start >= prev_end + 8);
        assert!(header.end > prev_end);
        assert!(header.end <= data_len);
        let _ = header.body(slice);
        prev_end = header.end;
        if first_match.is_none() && header.kind == target {
            first_match = Some(*header);
        }
        Ok(())
    });

    let found = find_child(slice, target);
    match walk {
        Ok(()) => {
            assert!(found == Ok(first_match));
            kani::cover!(count >= 2, "walked two children cleanly");
            kani::cover!(first_match.is_some() && count >= 2, "found target among siblings");
        }
        Err(_) => {
            // find_child may stop early at a matching child before a later malformed sibling.
            if let Some(matched) = first_match {
                assert!(found == Ok(Some(matched)));
                kani::cover!(true, "find_child stopped before bad sibling");
            } else {
                assert!(found.is_err());
                kani::cover!(true, "malformed sibling rejected");
            }
        }
    }
}

#[kani::proof]
fn cursor_rows_clamps_without_overflow() {
    let data: [u8; 32] = kani::any();
    let data_len: usize = kani::any();
    kani::assume(data_len <= data.len());
    let at: usize = kani::any();
    kani::assume(at <= data_len);
    let declared: usize = kani::any();
    let width: usize = kani::any();

    let cursor = Cursor::at(&data[..data_len], at);
    let rows = cursor.rows(declared, width);
    let remaining = data_len - at;
    let stride = width.max(1);

    assert!(rows <= declared);
    assert!((rows as u128) * (stride as u128) <= remaining as u128);
    if (declared as u128) * (stride as u128) <= remaining as u128 {
        assert!(rows == declared);
    }

    kani::cover!(rows < declared, "untrusted row count clamped");
    kani::cover!(rows == declared && declared > 0, "declared row count fits");
    kani::cover!(width == 0, "zero width guarded");
}

#[kani::proof]
fn mdhd_language_always_produces_ascii_lowercase() {
    let packed: u16 = kani::any();
    let code = mdhd_language(packed);

    assert!(code[0].is_ascii_lowercase());
    assert!(code[1].is_ascii_lowercase());
    assert!(code[2].is_ascii_lowercase());

    let c0 = ((packed >> 10) & 0x1f) as u8;
    let c1 = ((packed >> 5) & 0x1f) as u8;
    let c2 = (packed & 0x1f) as u8;
    let all_valid = (1..=26).contains(&c0) && (1..=26).contains(&c1) && (1..=26).contains(&c2);
    if all_valid {
        assert!(code == [c0 + 0x60, c1 + 0x60, c2 + 0x60]);
    } else {
        assert!(code == *b"und");
    }

    kani::cover!(all_valid && code != *b"und", "valid non-und language");
    kani::cover!(!all_valid, "invalid packed language falls back to und");
}

#[kani::proof]
fn rotation_of_accepts_only_proper_quarter_turns() {
    let m00: i32 = kani::any();
    let m01: i32 = kani::any();
    let m10: i32 = kani::any();
    let m11: i32 = kani::any();

    let angle = rotation_of(m00, m01, m10, m11);
    assert!(matches!(angle, 0 | 90 | 180 | 270));

    let det = i64::from(m00.signum()) * i64::from(m11.signum())
        - i64::from(m01.signum()) * i64::from(m10.signum());
    if angle != 0 {
        assert!(det == 1);
    }

    kani::cover!(angle == 0, "zero rotation");
    kani::cover!(angle == 90, "90 degree turn");
    kani::cover!(angle == 180, "180 degree turn");
    kani::cover!(angle == 270, "270 degree turn");
}

#[kani::proof]
fn parse_mvhd_and_mdhd_never_panic() {
    let body: [u8; 36] = kani::any();
    let body_len: usize = kani::any();
    kani::assume(body_len <= body.len());
    let slice = &body[..body_len];

    if let Ok(_mvhd) = parse_mvhd(slice) {
        assert!(slice[0] == 0 || slice[0] == 1);
        kani::cover!(slice[0] == 0, "mvhd v0");
        kani::cover!(slice[0] == 1, "mvhd v1");
    }

    if let Ok(mdhd) = parse_mdhd(slice) {
        assert!(slice[0] == 0 || slice[0] == 1);
        assert!(mdhd.duration != u64::MAX);
        assert!(mdhd.language[0].is_ascii_lowercase());
        assert!(mdhd.language[1].is_ascii_lowercase());
        assert!(mdhd.language[2].is_ascii_lowercase());
        kani::cover!(slice[0] == 0 && mdhd.duration == 0, "mdhd v0 zero or unknown duration");
        kani::cover!(slice[0] == 1 && mdhd.duration == 0, "mdhd v1 zero or unknown duration");
    }
}

#[cfg(feature = "mp4_demux")]
#[kani::proof]
#[kani::unwind(12)]
fn parse_kind_and_elng_return_nul_free_sub_slices() {
    let body: [u8; 10] = kani::any();
    let body_len: usize = kani::any();
    kani::assume(body_len <= body.len());
    let slice = &body[..body_len];

    if let Some((scheme, value)) = parse_kind(slice) {
        assert!(body_len >= 5);
        assert!(scheme.len() + value.len() < body_len - 4);
        let mut idx = 0usize;
        while idx < scheme.len() {
            assert!(scheme[idx] != 0);
            idx += 1;
        }
        let mut val_idx = 0usize;
        while val_idx < value.len() {
            assert!(value[val_idx] != 0);
            val_idx += 1;
        }
        kani::cover!(!scheme.is_empty() && !value.is_empty(), "non-empty kind scheme and value");
    }

    if let Some(tag) = parse_elng(slice) {
        assert!(!tag.is_empty());
        assert!(tag.len() <= body_len - 4);
        let bytes = tag.as_bytes();
        let mut idx = 0usize;
        while idx < bytes.len() {
            assert!(bytes[idx] != 0);
            idx += 1;
        }
        kani::cover!(true, "valid elng language tag");
    }
}
