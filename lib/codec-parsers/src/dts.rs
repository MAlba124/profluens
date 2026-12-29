//! How long a DTS core frame lasts (ETSI TS 102 114 5.3).

use crate::bits::BitReader;

/// The core rates by SFREQ (Table 5-5), 0 for the reserved codes.
pub const RATES: [u32; 16] =
    [0, 8_000, 16_000, 32_000, 0, 0, 11_025, 22_050, 44_100, 0, 0, 12_000, 24_000, 48_000, 0, 0];

/// The samples the core frame `data` starts with decodes to and their rate, NBLKS + 1 blocks of
/// 32. An extension doubles both. None for one not in 16 bit big endian words, without a core or
/// with a reserved code.
pub fn samples(data: &[u8]) -> Option<(u32, u32)> {
    let head = data.get(4..9).filter(|_| data.starts_with(&[0x7F, 0xFE, 0x80, 0x01]))?;
    let mut bits = BitReader::new(head);
    // FTYPE, SHORT and CPF
    bits.u(7);
    let blocks = bits.u(7) + 1;
    // FSIZE and AMODE
    bits.u(20);
    let rate = RATES[bits.u(4) as usize];
    (blocks > 5 && rate > 0).then_some((blocks * 32, rate))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_core_frame_states_its_blocks_and_its_rate() {
        // 16 blocks, a size of 2012, SFREQ 13
        let frame = [0x7F, 0xFE, 0x80, 0x01, 0xFC, 0x3C, 0x7D, 0xB2, 0x74, 0];
        assert_eq!(samples(&frame), Some((512, 48_000)));
        let cd = [&frame[..8], &[0x60, 0]].concat();
        assert_eq!(samples(&cd), Some((512, 44_100)));
        let reserved = [&frame[..8], &[0x40, 0]].concat();
        assert_eq!(samples(&reserved), None);
        for len in 0..9 {
            assert_eq!(samples(&frame[..len]), None, "{len}");
        }
        assert_eq!(samples(&[0x64, 0x58, 0x20, 0x25, 0, 0, 0, 0, 0]), None, "no core");
    }
}
