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
        // both rate codes reserved
        11..=16 if h[4] >> 4 == 0x0F => return None,
        11..=16 => (u32::from(h[2] & 7) << 8 | u32::from(h[3])) + 1,
        _ => return None,
    };
    Some(words * 2)
}

/// The samples the frame `data` starts with decodes to and their rate, six blocks of 256 in AC-3
/// (A/52 5.4.1.3) and one to six in E-AC-3, six at a halved rate (E.2.3.1.4 and .5). None where
/// [`frame_len`] is.
pub fn samples(data: &[u8]) -> Option<(u32, u32)> {
    frame_len(data)?;
    let (bsid, codes) = (data[5] >> 3, data[4]);
    let rates = [48_000, 44_100, 32_000];
    let named = |code: u8| rates.get(usize::from(code)).copied();
    match (bsid, codes >> 6) {
        // the half and quarter rates of the bsid past 8
        (0..=10, code) => Some((1536, named(code)? >> bsid.saturating_sub(8))),
        (_, 3) => Some((1536, named(codes >> 4 & 3)? / 2)),
        (_, code) => Some(([1, 2, 3, 6][usize::from(codes >> 4 & 3)] * 256, named(code)?)),
    }
}

/// What decodes on its own in E-AC-3, a frame of the first independent substream, which can be an
/// AC-3 one, and those of the other substreams behind it, all of the same time (A/52 Annex E).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unit {
    pub len: usize,
    pub samples: u32,
    pub rate: u32,
}

/// The unit `data` starts with, None where no frame does. One that is cut or has something else
/// behind it goes on to the end of `data`.
pub fn unit(data: &[u8]) -> Option<Unit> {
    let (samples, rate) = samples(data)?;
    let mut len = 0;
    loop {
        let rest = &data[len..];
        let Some(frame) = frame_len(rest).map(|frame| frame as usize) else {
            return Some(Unit { len: data.len(), samples, rate });
        };
        // bsid, then strmtyp 1 for a dependent one and the substream id
        let first = rest[5] >> 3 <= 10 || rest[2] >> 6 != 1 && rest[2] >> 3 & 7 == 0;
        if first && len > 0 {
            return Some(Unit { len, samples, rate });
        }
        len += frame;
        if len >= data.len() {
            return Some(Unit { len: data.len(), samples, rate });
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)] // test fixtures

    use super::*;

    #[test]
    fn samples_follow_the_blocks_and_the_rate() {
        let of = |byte: u8, bsid: u8| samples(&[0x0B, 0x77, 0, 1, byte, bsid << 3]);
        assert_eq!((of(30, 8), of(0x40, 8)), (Some((1536, 48_000)), Some((1536, 44_100))));
        assert_eq!(of(30, 9), Some((1536, 24_000)), "half rate");
        assert_eq!(of(0b0011_0000, 16), Some((1536, 48_000)), "six blocks");
        assert_eq!(of(0b0100_0000, 16), Some((256, 44_100)), "one block");
        assert_eq!(of(0b1101_0000, 16), Some((1536, 22_050)), "a halved rate");
        assert_eq!((of(0b1111_0000, 16), of(0xC0, 8)), (None, None), "reserved rates");
        assert_eq!(samples(&[0, 0, 0, 0, 0, 0]), None, "no sync word");
    }

    /// An E-AC-3 frame of 16 bytes at 48 kHz.
    fn eac3(stream: u8, substream: u8, blocks: u8) -> [u8; 16] {
        let mut frame = [0x33; 16];
        frame[..6].copy_from_slice(&[
            0x0B,
            0x77,
            stream << 6 | substream << 3,
            7,
            blocks << 4,
            128,
        ]);
        frame
    }

    #[test]
    fn a_unit_ends_ahead_of_the_next_frame_of_its_first_substream() {
        let of = |frames: &[[u8; 16]]| unit(frames.as_flattened()).map(|u| (u.len, u.samples));
        let (own, dependent, second) = (eac3(0, 0, 2), eac3(1, 0, 2), eac3(0, 1, 2));
        assert_eq!(of(&[own]), Some((16, 768)));
        assert_eq!(of(&[own, own]), Some((16, 768)));
        assert_eq!(of(&[own, dependent, second, own, dependent]), Some((48, 768)));
        assert_eq!(of(&[eac3(2, 0, 3), dependent, eac3(2, 0, 3)]), Some((32, 1536)), "from AC-3");
        // an AC-3 frame as the first substream, 32 kbit/s at 48 kHz
        let mut core = vec![0x33; 128];
        core[..6].copy_from_slice(&[0x0B, 0x77, 0, 0, 0, 8 << 3]);
        let twice = [&core[..], &dependent, &core, &dependent].concat();
        assert_eq!(unit(&twice).map(|u| (u.len, u.samples, u.rate)), Some((144, 1536, 48_000)));
        // what does not parse on goes with the unit, what does not start with a frame is none
        let mut broken = [own, dependent, own].as_flattened().to_vec();
        broken[16] = 0;
        assert_eq!(unit(&broken).map(|u| u.len), Some(48));
        assert_eq!(
            unit(&[own, own].as_flattened()[..30]).map(|u| u.len),
            Some(16),
            "the next is cut"
        );
        assert_eq!(unit(&own[..15]).map(|u| u.len), Some(15), "cut itself");
        let mut reserved = own;
        reserved[4] = 0xF0;
        assert_eq!(of(&[own, reserved, own]), Some((48, 768)), "a reserved rate is no next unit");
        assert_eq!(unit(&broken[16..]), None);
    }

    #[test]
    fn lengths_follow_the_rate_and_the_size_code() {
        let ac3 = |byte: u8| frame_len(&[0x0B, 0x77, 0, 0, byte, 8 << 3]);
        assert_eq!(ac3(30), Some(1792), "448 kbit/s at 48 kHz");
        assert_eq!((ac3(0x40), ac3(0x41)), (Some(138), Some(140)), "44.1 kHz pads by a word");
        assert_eq!(ac3(0x80), Some(192), "32 kHz");
        assert_eq!((ac3(38), ac3(0xC0)), (None, None), "reserved codes");
        assert_eq!(frame_len(&[0x0B, 0x77, 0x01, 0xFE, 0, 16 << 3]), Some(1022), "E-AC-3");
        assert_eq!(frame_len(&[0x0B, 0x77, 0, 0, 0xF0, 16 << 3]), None, "a reserved E-AC-3 rate");
        assert_eq!(frame_len(&[0x0B, 0x77, 0, 0, 0, 17 << 3]), None, "a bsid past both");
        assert_eq!(frame_len(&[0x0B, 0x77, 0, 0, 30]), None, "cut");
    }
}
