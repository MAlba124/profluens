pub use profluens_video::bits::{BitWriter, push_ebsp};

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
