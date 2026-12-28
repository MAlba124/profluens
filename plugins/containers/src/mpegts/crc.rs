//! CRC-32 of the PSI sections, H.222.0 Annex A.

/// Register starts at all ones, MSB first, no final xor, so a section with its CRC_32 yields
/// zero.
pub use profluens_video::rpu::crc32;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_value() {
        assert_eq!(crc32(b"123456789"), 0x0376_E6E7);
    }

    #[test]
    fn appended_crc_gives_zero() {
        let mut section =
            [0x00u8, 0xB0, 0x0D, 0x00, 0x01, 0xC1, 0x00, 0x00, 0x00, 0x01, 0xF0, 0x00, 0, 0, 0, 0];
        let crc = crc32(&section[..12]);
        section[12..].copy_from_slice(&crc.to_be_bytes());
        assert_eq!(crc32(&section), 0);
        section[5] ^= 0x02;
        assert_ne!(crc32(&section), 0);
    }

    #[test]
    fn empty_input_is_the_preset() {
        assert_eq!(crc32(&[]), 0xFFFF_FFFF);
    }
}
