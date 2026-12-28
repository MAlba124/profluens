//! The NAL units of an Annex B byte stream (ITU-T H.264 and H.265 Annex B).
//! Reads headers only, emulation prevention bytes are left in place.
//!
//! Three splitters cut the same bytes
//! - [`nals`] gives slices, keeps every trailing zero, yields empty units.
//! - [`crate::config::nal_ranges`] gives offsets, strips every trailing zero, skips empty units.
//! - [`crate::h264parse::for_each_nal`] drops the one zero ahead of a start code, skips empty
//!   units.

pub use profluens_video::h26x::{Nals, nals, start_code, start_codes};

/// An H.264 end of sequence NAL behind a four byte start code (7.3.2.5).
pub const H264_EOS: [u8; 5] = [0, 0, 0, 1, 0x0a];
/// An HEVC end of sequence NAL behind a four byte start code (7.3.2.6), type 36.
pub const HEVC_EOS: [u8; 6] = [0, 0, 0, 1, 0x48, 0x01];

/// Where the unit from `open` to the start code at `code` ends, the one zero ahead of it dropped.
pub(crate) fn unit_end(data: &[u8], open: usize, code: usize) -> usize {
    if code > open && data[code - 1] == 0 { code - 1 } else { code }
}

/// Calls `visit` with the bounds of each unit, the one zero ahead of a start code dropped, empty
/// ones too.
pub(crate) fn for_each_range(unit: &[u8], mut visit: impl FnMut(usize, usize)) {
    let Some(first) = start_code(unit, 0) else { return };
    let mut open = first + 3;
    while let Some(at) = start_code(unit, open) {
        visit(open, unit_end(unit, open, at));
        open = at + 3;
    }
    visit(open, unit.len());
}

/// Whether the first slice of a unit is an H.264 IDR (type 5) or an H.265 IRAP (16 to 23), Table
/// 7-1 of each. `None` without a slice.
pub fn starts_with_key(unit: &[u8], hevc: bool) -> Option<bool> {
    for at in start_codes(unit) {
        let header = *unit.get(at + 3)?;
        match hevc {
            false => match header & 0x1F {
                5 => return Some(true),
                1..=4 => return Some(false),
                _ => {}
            },
            true => match (header >> 1) & 0x3F {
                16..=23 => return Some(true),
                0..=31 => return Some(false),
                _ => {}
            },
        }
    }
    None
}

#[cfg(test)]
mod tests {
    // Test code.
    #![allow(clippy::disallowed_methods)]

    use super::*;

    fn walk(unit: &[u8]) -> Vec<&[u8]> {
        nals(unit).collect()
    }

    #[test]
    fn units_are_split_at_three_and_four_byte_start_codes() {
        let unit = [0, 0, 0, 1, 0x09, 0xF0, 0, 0, 1, 0x41, 0x9A, 0, 0, 0, 1, 0x01];
        assert_eq!(walk(&unit), [&[0x09, 0xF0][..], &[0x41, 0x9A, 0][..], &[0x01][..]]);
    }

    #[test]
    fn bytes_with_no_start_code_are_no_unit() {
        assert!(walk(&[]).is_empty());
        assert!(walk(&[0x41, 0x9A, 0x00]).is_empty());
        assert!(walk(&[0, 0, 1]).is_empty(), "a start code and nothing after");
        assert_eq!(walk(&[0xFF, 0, 0, 1, 0x41]), [&[0x41][..]], "junk ahead is passed over");
    }

    #[test]
    fn back_to_back_start_codes_yield_an_empty_unit() {
        assert_eq!(walk(&[0, 0, 1, 0, 0, 1, 0x41]), [&[][..], &[0x41][..]]);
    }

    #[test]
    fn the_first_slice_says_whether_a_decoder_can_start() {
        let sps_then_idr = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x65, 9];
        let delta = [0, 0, 0, 1, 0x09, 0xF0, 0, 0, 1, 0x41, 9];
        assert_eq!(starts_with_key(&sps_then_idr, false), Some(true));
        assert_eq!(starts_with_key(&delta, false), Some(false));
        assert_eq!(starts_with_key(&[0, 0, 1, 0x09, 0xF0], false), None);
        assert_eq!(starts_with_key(&[0, 0, 1, 0x40, 1, 0, 0, 1, 0x26, 1], true), Some(true));
        assert_eq!(starts_with_key(&[0, 0, 1, 0x02, 1], true), Some(false));
    }
}
