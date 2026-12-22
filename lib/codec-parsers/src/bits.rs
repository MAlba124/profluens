/// Copies `body` into `out` without its emulation prevention bytes (H.264 7.4.1), the length
/// written. A last `00 00 03` loses its 0x03 too, the one that follows a cabac_zero_word.
pub fn de_emulate(body: &[u8], out: &mut [u8]) -> usize {
    let mut n = 0;
    let mut zeros = 0;
    let mut idx = 0;
    while idx < body.len() && n < out.len() {
        let b = body[idx];
        if zeros >= 2 && b == 0x03 && body.get(idx + 1).is_none_or(|&next| next <= 0x03) {
            zeros = 0;
            idx += 1;
            continue;
        }
        out[n] = b;
        n += 1;
        zeros = if b == 0 { zeros + 1 } else { 0 };
        idx += 1;
    }
    n
}

/// Big-endian bit reader with Exp-Golomb helpers (H.264 9.1).
pub struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    overlong: bool,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        BitReader { data, pos: 0, overlong: false }
    }

    pub fn bit_pos(&self) -> usize {
        self.pos
    }

    /// Whether a read went past the data or met an Exp-Golomb code too long for a u32.
    pub fn overran(&self) -> bool {
        self.overlong || self.pos.div_ceil(8) > self.data.len()
    }

    fn bit(&mut self) -> u32 {
        let byte = self.pos >> 3;
        if byte >= self.data.len() {
            self.pos += 1;
            return 0;
        }
        let shift = 7 - (self.pos & 7);
        self.pos += 1;
        ((self.data[byte] >> shift) & 1) as u32
    }

    pub fn u(&mut self, mut n: u32) -> u32 {
        let mut v = 0u32;
        while n > 0 {
            let byte = self.pos >> 3;
            let avail = 8 - (self.pos & 7) as u32;
            let take = n.min(avail);
            if byte >= self.data.len() {
                self.pos += take as usize;
                v <<= take;
            } else {
                let shift = avail - take;
                let mask = ((1u32 << take) - 1) as u8;
                let chunk = ((self.data[byte] >> shift) & mask) as u32;
                self.pos += take as usize;
                v = (v << take) | chunk;
            }
            n -= take;
        }
        v
    }

    pub fn flag(&mut self) -> bool {
        self.bit() != 0
    }

    /// Counts leading zero bits up to `limit`, consuming the terminating 1 bit if reached within
    /// `limit`.
    fn count_leading_zeros(&mut self, limit: u32) -> u32 {
        let mut zeros = 0u32;
        while zeros <= limit {
            let byte_idx = self.pos >> 3;
            let bit_off = (self.pos & 7) as u32;
            let avail = 8 - bit_off;
            if byte_idx >= self.data.len() {
                let step = (limit + 1 - zeros).min(avail);
                self.pos += step as usize;
                zeros += step;
                continue;
            }
            let shifted = self.data[byte_idx] << bit_off;
            let leading = shifted.leading_zeros().min(avail);
            if leading < avail {
                let total = zeros + leading;
                if total <= limit {
                    self.pos += (leading + 1) as usize;
                    return total;
                }
                let step = limit + 1 - zeros;
                self.pos += step as usize;
                return limit + 1;
            }
            let step = (limit + 1 - zeros).min(avail);
            self.pos += step as usize;
            zeros += step;
        }
        zeros
    }

    fn ue_u64(&mut self) -> Option<u64> {
        let zeros = self.count_leading_zeros(32);
        if zeros > 32 {
            self.overlong = true;
            return None;
        }
        if zeros == 0 {
            return Some(0);
        }
        let suffix = u64::from(self.u(zeros));
        Some(((1u64 << zeros) - 1) + suffix)
    }

    /// Unsigned Exp-Golomb `ue(v)` (9.1).
    pub fn ue(&mut self) -> u32 {
        let Some(code_num) = self.ue_u64() else {
            return 0;
        };
        match u32::try_from(code_num) {
            Ok(val) => val,
            Err(_) => {
                self.overlong = true;
                0
            }
        }
    }

    /// Signed Exp-Golomb `se(v)` (9.1.1).
    pub fn se(&mut self) -> i32 {
        let Some(code_num) = self.ue_u64() else {
            return 0;
        };
        if code_num & 1 == 1 {
            let mag = (code_num + 1) >> 1;
            match i32::try_from(mag) {
                Ok(val) => val,
                Err(_) => {
                    self.overlong = true;
                    0
                }
            }
        } else {
            let mag = code_num >> 1;
            if mag > (i32::MAX as u64) + 1 {
                self.overlong = true;
                0
            } else {
                (0i64 - mag as i64) as i32
            }
        }
    }

    /// `more_rbsp_data` (7.2).
    pub fn more_rbsp_data(&self) -> bool {
        for byte_idx in (0..self.data.len()).rev() {
            let byte = self.data[byte_idx];
            if byte != 0 {
                let stop = byte_idx * 8 + (7 - byte.trailing_zeros() as usize);
                return self.pos < stop;
            }
        }
        false
    }
}

/// MSB-first writer for H.264 and H.265 headers.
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

    pub fn u(&mut self, val: u32, n: u32) {
        debug_assert!(n <= 32);
        debug_assert!(n == 32 || val < (1u64 << n) as u32, "u({val},{n}) overflows the field");
        self.write_bits_u64(u64::from(val), n);
    }

    pub fn flag(&mut self, b: bool) {
        self.u(b as u32, 1);
    }

    fn ue_code(&mut self, code: u64) {
        let bits = 64 - code.leading_zeros(); // floor(log2(code)) + 1
        if bits > 32 {
            // bits == 33 for u32::MAX (code == 2^32) and se(i32::MIN) (code == 2^32 + 1).
            self.write_bits_u64(0, 1);
            self.write_bits_u64(code, 64);
        } else {
            self.write_bits_u64(code, 2 * bits - 1);
        }
    }

    /// `ue(v)`, H.264 section 9.1.
    pub fn ue(&mut self, v: u32) {
        self.ue_code(u64::from(v) + 1);
    }

    /// `se(v)`, H.264 section 9.1.1.
    pub fn se(&mut self, v: i32) {
        let code_num = if v > 0 { (v as u64) * 2 - 1 } else { u64::from(v.unsigned_abs()) * 2 };
        self.ue_code(code_num + 1);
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

/// Appends `rbsp` to `out` with `emulation_prevention_three_byte`s inserted (H.264 7.4.1.1).
pub fn push_ebsp(rbsp: &[u8], out: &mut Vec<u8>) {
    let mut zeros = 0u32;
    for &b in rbsp {
        if zeros >= 2 && b <= 0x03 {
            out.push(0x03);
            zeros = 0;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
}

// Cold, once per parameter set a session writes.
#[allow(clippy::disallowed_methods)]
pub fn annexb_nal(header: &[u8], rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + header.len() + rbsp.len() + 8);
    out.extend_from_slice(&[0, 0, 0, 1]);
    out.extend_from_slice(header);
    push_ebsp(rbsp, &mut out);
    out
}

#[cfg(kani)]
mod kani_proofs;

#[cfg(test)]
// Test vectors, not an element hot path.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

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

    #[test]
    fn exp_golomb_extremes_round_trip() {
        for value in [0u32, 1, 2, u32::MAX - 1, u32::MAX] {
            let mut writer = BitWriter::new();
            writer.ue(value);
            let mut reader = BitReader::new(writer.as_bytes());
            assert_eq!(reader.ue(), value);
            assert!(!reader.overran());
            assert_eq!(reader.bit_pos(), writer.bit_len() as usize);
        }

        for value in [i32::MIN, i32::MIN + 1, -1, 0, 1, i32::MAX] {
            let mut writer = BitWriter::new();
            writer.se(value);
            let mut reader = BitReader::new(writer.as_bytes());
            assert_eq!(reader.se(), value);
            assert!(!reader.overran());
            assert_eq!(reader.bit_pos(), writer.bit_len() as usize);
        }

        // codeNum = u32::MAX maps to +2^31 in se(v), which overflows i32.
        let mut writer = BitWriter::new();
        writer.ue(u32::MAX);
        let mut reader = BitReader::new(writer.as_bytes());
        assert_eq!(reader.se(), 0);
        assert!(reader.overran());

        // codeNum = 2^32 (se(i32::MIN)) overflows u32 when read as ue(v).
        let mut writer = BitWriter::new();
        writer.se(i32::MIN);
        let mut reader = BitReader::new(writer.as_bytes());
        assert_eq!(reader.ue(), 0);
        assert!(reader.overran());
    }

    #[test]
    fn annexb_frames_header_and_payload() {
        let nal = annexb_nal(&[0x67], &[0x42, 0x00, 0x00, 0x00]);
        assert_eq!(nal, &[0, 0, 0, 1, 0x67, 0x42, 0x00, 0x00, 0x03, 0x00]);
    }
}
