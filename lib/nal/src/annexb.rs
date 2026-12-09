//! The NAL units of an Annex B byte stream (ITU-T H.264 and H.265 Annex B).
//! Reads headers only, emulation prevention bytes are left in place.

pub use profluens_video::h26x::start_code;

/// An H.264 end of sequence NAL behind a four byte start code (7.3.2.5).
pub const H264_EOS: [u8; 5] = [0, 0, 0, 1, 0x0a];
/// An HEVC end of sequence NAL behind a four byte start code (7.3.2.6), type 36.
pub const HEVC_EOS: [u8; 6] = [0, 0, 0, 1, 0x48, 0x01];

/// The units [`nals`] yields, in order.
pub struct Nals<'a> {
    rest: &'a [u8],
}

/// The NAL units of `unit` as slices of it, each from a `00 00 01` start code to the next one.
/// Bytes ahead of the first start code are skipped. Every trailing zero byte stays on its unit,
/// the first zero of a four byte start code included, as it may lead the next start code. Two
/// start codes back to back yield an empty unit.
///
/// The other two splitters, on the same bytes
/// - [`crate::config::nal_ranges`] gives offsets, strips every trailing zero, skips empty units.
/// - [`crate::h264parse::for_each_nal`] drops the one zero ahead of a start code, skips empty
///   units.
pub fn nals(unit: &[u8]) -> Nals<'_> {
    let rest = start_code(unit, 0).map_or(&[][..], |at| &unit[at + 3..]);
    Nals { rest }
}

impl<'a> Iterator for Nals<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        if self.rest.is_empty() {
            return None;
        }
        let (nal, rest) = match start_code(self.rest, 0) {
            Some(end) => (&self.rest[..end], &self.rest[end + 3..]),
            None => (self.rest, &[][..]),
        };
        self.rest = rest;
        Some(nal)
    }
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
}
