//! The length of an AC-3 or E-AC-3 sync frame (A/52 5.4.1 and Annex E).

/// The AC-3 bit rates by `frmsizecod >> 1`, kbit/s, A/52 Table 5.18.
pub const AC3_KBPS: [u32; 19] =
    [32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 576, 640];

/// The bytes a frame is told by, the sync word through bsid.
const HEADER: usize = 6;

/// The bytes of the frame `data` starts with, its bsid telling AC-3 from E-AC-3. None without a
/// sync word and for a reserved rate or size code.
pub fn frame_len(data: &[u8]) -> Option<u32> {
    let h = data.get(..HEADER)?;
    if h[..2] != [0x0B, 0x77] {
        return None;
    }
    let words = match h[5] >> 3 {
        0..=10 => {
            let code = h[4] & 0x3F;
            let kbps = *AC3_KBPS.get(usize::from(code >> 1))?;
            match h[4] >> 6 {
                0 => kbps * 2,
                1 => kbps * 96_000 / 44_100 + u32::from(code & 1),
                2 => kbps * 3,
                _ => return None,
            }
        }
        11..=16 => (u32::from(h[2] & 7) << 8 | u32::from(h[3])) + 1,
        _ => return None,
    };
    Some(words * 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths_follow_the_rate_and_the_size_code() {
        let ac3 = |byte: u8| frame_len(&[0x0B, 0x77, 0, 0, byte, 8 << 3]);
        assert_eq!(ac3(30), Some(1792), "448 kbit/s at 48 kHz");
        assert_eq!((ac3(0x40), ac3(0x41)), (Some(138), Some(140)), "44.1 kHz pads by a word");
        assert_eq!(ac3(0x80), Some(192), "32 kHz");
        assert_eq!((ac3(38), ac3(0xC0)), (None, None), "reserved codes");
        assert_eq!(frame_len(&[0x0B, 0x77, 0x01, 0xFE, 0, 16 << 3]), Some(1022), "E-AC-3");
        assert_eq!(frame_len(&[0x0B, 0x77, 0, 0, 0, 17 << 3]), None, "a bsid past both");
        assert_eq!(frame_len(&[0x0B, 0x77, 0, 0, 30]), None, "cut");
    }
}
