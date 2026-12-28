//! Big endian MSB first bit reader, `None` past the end, the bit writer and the emulation
//! prevention of NAL units.

#![deny(unsafe_code)]
#![warn(dead_code)]

/// Outside semver, for the workspace's own parsers.
#[doc(hidden)]
#[derive(Clone)]
pub struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Bits<'a> {
    pub fn new(data: &'a [u8]) -> Bits<'a> {
        Bits { data, pos: 0 }
    }

    pub fn left(&self) -> usize {
        (self.data.len() * 8).saturating_sub(self.pos)
    }

    pub fn pos(&self) -> usize {
        self.pos
    }

    /// `n` bits, at most 32.
    pub fn u(&mut self, n: u32) -> Option<u32> {
        debug_assert!(n <= 32);
        if (n as usize) > self.left() {
            return None;
        }
        let mut v = 0u64;
        for _ in 0..n {
            let byte = self.data[self.pos / 8];
            v = v << 1 | u64::from(byte >> (7 - self.pos % 8) & 1);
            self.pos += 1;
        }
        Some(v as u32)
    }

    pub fn flag(&mut self) -> Option<bool> {
        Some(self.u(1)? == 1)
    }

    pub fn skip(&mut self, n: usize) -> Option<()> {
        if n > self.left() {
            return None;
        }
        self.pos += n;
        Some(())
    }

    /// Exp-Golomb `ue(v)`, at most 2^32 - 2 (H.264 9.1).
    pub fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1u32 << zeros) - 1 + self.u(zeros)?)
    }
}

/// Copy `nal` into `out` without emulation prevention bytes (H.264 7.4.1, H.265 7.4.2).
pub fn unescape_into(nal: &[u8], out: &mut [u8]) -> usize {
    let (mut zeros, mut n) = (0, 0);
    for &b in nal {
        if n == out.len() {
            break;
        }
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out[n] = b;
        n += 1;
    }
    n
}

/// MSB first bit writer with the codes of H.264 9.1. The fields chain.
pub struct BitWriter {
    bytes: Vec<u8>,
    free: u32,
}

impl Default for BitWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl BitWriter {
    // Cold, one writer per parameter set, or one a session keeps and clears per frame.
    #[allow(clippy::disallowed_methods)]
    pub fn new() -> Self {
        BitWriter { bytes: Vec::with_capacity(64), free: 0 }
    }

    /// Empties the writer and keeps its storage.
    pub fn clear(&mut self) {
        self.bytes.clear();
        self.free = 0;
    }

    pub fn bit_len(&self) -> u32 {
        self.bytes.len() as u32 * 8 - self.free
    }

    fn write_bits_u64(&mut self, val: u64, mut n: u32) {
        debug_assert!(n <= 64);
        if n == 0 {
            return;
        }
        let extra = n.saturating_sub(self.free).div_ceil(8) as usize;
        let mut cursor = if self.free == 0 { self.bytes.len() } else { self.bytes.len() - 1 };
        if extra > 0 {
            self.bytes.extend_from_slice(&[0u8; 9][..extra]);
        }
        // Up to 64 bits span at most 9 bytes regardless of starting bit offset.
        for _ in 0..9 {
            if n == 0 {
                break;
            }
            if self.free == 0 {
                self.free = 8;
            }
            let take = n.min(self.free);
            let shift = n - take;
            let mask = (1u64 << take) - 1;
            let chunk = ((val >> shift) & mask) as u8;
            self.free -= take;
            self.bytes[cursor] |= chunk << self.free;
            if self.free == 0 {
                cursor += 1;
            }
            n -= take;
        }
    }

    /// `val` in `n` bits, at most 32.
    pub fn u(&mut self, val: u32, n: u32) -> &mut Self {
        debug_assert!(n <= 32);
        debug_assert!(n == 32 || val < (1u64 << n) as u32, "u({val},{n}) overflows the field");
        self.write_bits_u64(u64::from(val), n);
        self
    }

    pub fn flag(&mut self, b: bool) -> &mut Self {
        self.u(b as u32, 1)
    }

    fn ue_code(&mut self, code: u64) -> &mut Self {
        let bits = 64 - code.leading_zeros(); // floor(log2(code)) + 1
        if bits > 32 {
            // bits == 33 for u32::MAX (code == 2^32) and se(i32::MIN) (code == 2^32 + 1).
            self.write_bits_u64(0, 1);
            self.write_bits_u64(code, 64);
        } else {
            self.write_bits_u64(code, 2 * bits - 1);
        }
        self
    }

    /// `ue(v)`, H.264 section 9.1.
    pub fn ue(&mut self, v: u32) -> &mut Self {
        self.ue_code(u64::from(v) + 1)
    }

    /// `se(v)`, H.264 section 9.1.1.
    pub fn se(&mut self, v: i32) -> &mut Self {
        let code_num = if v > 0 { (v as u64) * 2 - 1 } else { u64::from(v.unsigned_abs()) * 2 };
        self.ue_code(code_num + 1)
    }

    pub fn rbsp_trailing_bits(&mut self) {
        self.flag(true);
        self.free = 0;
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// Where a NAL unit takes an `emulation_prevention_three_byte` (H.264 7.4.1.1, H.265 7.4.2).
#[derive(Default)]
pub(crate) struct Escape {
    zeros: u32,
}

impl Escape {
    /// Whether a 0x03 goes ahead of `byte`, the unit's next.
    pub(crate) fn guards(&mut self, byte: u8) -> bool {
        let guard = self.zeros >= 2 && byte <= 3;
        self.zeros = match byte {
            0 if guard => 1,
            0 => self.zeros + 1,
            _ => 0,
        };
        guard
    }
}

/// Appends `rbsp` to `out` with its emulation prevention bytes.
pub fn push_ebsp(rbsp: &[u8], out: &mut Vec<u8>) {
    let mut escape = Escape::default();
    for &byte in rbsp {
        if escape.guards(byte) {
            out.push(3);
        }
        out.push(byte);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]
    use super::*;

    #[test]
    fn reads_msb_first_across_bytes() {
        let mut b = Bits::new(&[0b1010_0000, 0xFF]);
        assert_eq!(b.u(3), Some(0b101));
        assert_eq!(b.u(9), Some(0b0_0000_1111));
        assert_eq!(b.left(), 4);
        assert_eq!(b.u(5), None, "past the end");
    }

    #[test]
    fn exp_golomb_per_h264_table_9_2() {
        let mut b = Bits::new(&[0b1010_0110, 0b0100_0000]);
        assert_eq!(b.ue(), Some(0));
        assert_eq!(b.ue(), Some(1));
        assert_eq!(b.ue(), Some(2));
        assert_eq!(b.ue(), Some(3));
        let coded = |value: u32| {
            let mut w = BitWriter::default();
            w.ue(value);
            w.into_bytes()
        };
        assert_eq!(Bits::new(&coded(u32::MAX - 1)).ue(), Some(u32::MAX - 1));
        assert_eq!(Bits::new(&coded(u32::MAX)).ue(), None, "past the range of ue(v)");
    }

    #[test]
    fn emulation_prevention_is_removed() {
        let mut out = [0u8; 8];
        let n = unescape_into(&[0x00, 0x00, 0x03, 0x01, 0x00, 0x00, 0x03, 0x00], &mut out);
        assert_eq!(&out[..n], &[0, 0, 1, 0, 0, 0]);
        assert_eq!(unescape_into(&[1, 2, 3, 4], &mut out[..2]), 2, "bounded by the output");
    }

    fn to_ebsp(rbsp: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        push_ebsp(rbsp, &mut out);
        out
    }

    #[test]
    fn ue_matches_spec_table() {
        // H.264 Table 9-1.
        let cases: [(u32, &[u8], u32); 6] = [
            (0, &[0b1000_0000], 1), // "1"
            (1, &[0b0100_0000], 3), // "010"
            (2, &[0b0110_0000], 3), // "011"
            (3, &[0b0010_0000], 5), // "00100"
            (4, &[0b0010_1000], 5), // "00101"
            (8, &[0b0001_0010], 7), // "0001001"
        ];
        for (v, bytes, bits) in cases {
            let mut w = BitWriter::new();
            w.ue(v);
            assert_eq!(w.bit_len(), bits, "ue({v}) bit length");
            assert_eq!(w.as_bytes(), bytes, "ue({v}) bits");
        }
    }

    #[test]
    fn se_maps_signed_per_9_1_1() {
        // H.264 Table 9-3.
        for (v, code) in [(0i32, 0u32), (1, 1), (-1, 2), (2, 3), (-2, 4), (3, 5), (-3, 6)] {
            let mut a = BitWriter::new();
            a.se(v);
            let mut b = BitWriter::new();
            b.ue(code);
            assert_eq!(a.as_bytes(), b.as_bytes(), "se({v}) == ue({code})");
        }
    }

    #[test]
    fn trailing_bits_align() {
        let mut w = BitWriter::new();
        w.u(0b101, 3);
        w.rbsp_trailing_bits();
        assert_eq!(w.as_bytes(), &[0b1011_0000]);
        assert_eq!(w.bit_len(), 8);

        let mut w = BitWriter::new();
        w.u(0xAB, 8);
        w.rbsp_trailing_bits();
        assert_eq!(w.as_bytes(), &[0xAB, 0x80]);
    }

    #[test]
    fn ebsp_guards_start_codes() {
        assert_eq!(to_ebsp(&[0, 0, 0]), &[0, 0, 3, 0]);
        assert_eq!(to_ebsp(&[0, 0, 1]), &[0, 0, 3, 1]);
        assert_eq!(to_ebsp(&[0, 0, 2]), &[0, 0, 3, 2]);
        assert_eq!(to_ebsp(&[0, 0, 3]), &[0, 0, 3, 3]);
        assert_eq!(to_ebsp(&[0, 0, 4]), &[0, 0, 4]); // > 3: legal, untouched
        assert_eq!(to_ebsp(&[1, 0, 0]), &[1, 0, 0]); // trailing zeros: no third byte
        assert_eq!(to_ebsp(&[0, 0, 0, 0, 1]), &[0, 0, 3, 0, 0, 3, 1]);
    }
}
