//! The NAL units of an Annex B byte stream (ITU-T H.264 and H.265 Annex B).
//! Reads headers only, emulation prevention bytes are left in place.

/// An H.264 end of sequence NAL behind a four byte start code (7.3.2.5).
pub const H264_EOS: [u8; 5] = [0, 0, 0, 1, 0x0a];
/// An HEVC end of sequence NAL behind a four byte start code (7.3.2.6), type 36.
pub const HEVC_EOS: [u8; 6] = [0, 0, 0, 1, 0x48, 0x01];

/// Where the first `00 00 01` start code prefix at or past `from` begins (B.1.1). Steps between
/// the 0x01 bytes by memchr, which a slice payload holds few of.
pub fn start_code(data: &[u8], from: usize) -> Option<usize> {
    let mut at = from.checked_add(2)?;
    while at < data.len() {
        let one = at + memchr::memchr(1, &data[at..])?;
        if data[one - 1] == 0 && data[one - 2] == 0 {
            return Some(one - 2);
        }
        at = one + 1;
    }
    None
}

pub struct Nals<'a> {
    rest: &'a [u8],
}

/// Walk the NAL units of `unit`, skipping bytes ahead of the first start code.
pub fn nals(unit: &[u8]) -> Nals<'_> {
    let rest = start_code(unit, 0).map_or(&[][..], |at| &unit[at + 3..]);
    Nals { rest }
}

impl<'a> Iterator for Nals<'a> {
    type Item = &'a [u8];

    // Trailing zero bytes stay on the unit, they may lead the next start code.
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

    /// Bytes thick with zeros and ones, so start codes, near misses and runs of zeros come often.
    fn dense(seed: u64, len: usize) -> Vec<u8> {
        let mut x = seed | 1;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                [0, 0, 0, 0, 1, 1, 3, 0x40, 0x26, 0xAA][(x % 10) as usize]
            })
            .collect()
    }

    #[test]
    fn start_code_finds_what_a_byte_walk_finds() {
        for seed in 0..400u64 {
            let d = dense(seed, (seed % 70) as usize);
            for from in 0..=d.len() + 1 {
                let walk = (from..d.len().saturating_sub(2)).find(|&i| d[i..i + 3] == [0, 0, 1]);
                assert_eq!(start_code(&d, from), walk, "{d:?} from {from}");
            }
        }
        assert_eq!(start_code(&[0, 0, 1], usize::MAX), None);
    }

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
