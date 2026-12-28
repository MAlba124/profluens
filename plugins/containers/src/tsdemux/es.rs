//! The little read of elementary streams, the first Annex B slice or MPEG picture header.

pub use profluens_codec_parsers::adts::{ADTS_FRAME_MAX, Adts};

/// H.264 IDR (type 5) or H.265 IRAP (16 to 23), Table 7-1 of each. `None` without a slice.
pub fn starts_with_key(unit: &[u8], hevc: bool) -> Option<bool> {
    let mut at = 0usize;
    while let Some(found) =
        unit.get(at..).and_then(|rest| rest.windows(3).position(|w| w == [0, 0, 1]))
    {
        let header = *unit.get(at + found + 3)?;
        at += found + 3;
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

/// Whether the first picture of a unit is intra coded, `None` without a picture header. MPEG-1 and
/// MPEG-2 picture_coding_type 1 (ISO/IEC 13818-2 6.3.9 and Table 6-12), MPEG-4 Part 2
/// vop_coding_type 0 (ISO/IEC 14496-2 6.3.5). Headers ahead of it hold no start code emulation.
pub fn starts_intra(unit: &[u8], mpeg4: bool) -> Option<bool> {
    let mut at = 0usize;
    while let Some(found) =
        unit.get(at..).and_then(|rest| rest.windows(3).position(|w| w == [0, 0, 1]))
    {
        at += found + 3;
        match (mpeg4, *unit.get(at)?) {
            // Ten bits of temporal_reference, then the three of the type.
            (false, 0x00) => return Some((unit.get(at + 2)? >> 3) & 7 == 1),
            (true, 0xB6) => return Some(unit.get(at + 1)? >> 6 == 0),
            _ => {}
        }
    }
    None
}

/// Whether a unit's sequence header is MPEG-1's, `None` without one or the start code behind it.
/// MPEG-2 follows it with a sequence extension (ISO/IEC 13818-2 6.2.2, Table 6-2 id 1), MPEG-1
/// never does. Stream type 0x02 carries either (H.222.0 Table 2-34).
pub fn sequence_is_mpeg1(unit: &[u8]) -> Option<bool> {
    let codes = |from: usize| {
        unit.get(from..)?.windows(3).position(|w| w == [0, 0, 1]).map(|at| from + at + 3)
    };
    let mut at = 0usize;
    loop {
        at = codes(at)?;
        if *unit.get(at)? == 0xB3 {
            break;
        }
    }
    let next = codes(at + 1)?;
    Some(!(*unit.get(next)? == 0xB5 && unit.get(next + 1)? >> 4 == 1))
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // test fixtures
mod tests {
    use super::*;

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

    #[test]
    fn the_first_picture_header_says_whether_a_decoder_can_start() {
        // Sequence header, GOP header, then an I, a P and a B picture header.
        let i =
            [0, 0, 1, 0xB3, 8, 6, 0, 0x13, 0, 0, 1, 0xB8, 0, 8, 0, 0, 0, 0, 1, 0, 0, 0x0F, 0xFF];
        assert_eq!(starts_intra(&i, false), Some(true));
        assert_eq!(starts_intra(&[0, 0, 1, 0, 0x01, 0x10, 0xFF], false), Some(false));
        assert_eq!(starts_intra(&[0, 0, 1, 0, 0x01, 0x18, 0xFF], false), Some(false));
        assert_eq!(starts_intra(&[0, 0, 1, 0xB3, 8, 6, 0, 0x13], false), None);
        assert_eq!(starts_intra(&[0, 0, 1, 0, 0x01], false), None, "cut short");
        // VOL ahead of an I-VOP, then a P-VOP and a B-VOP.
        let vol_i = [0, 0, 1, 0x20, 0, 0xC4, 0, 0, 1, 0xB6, 0x10, 0x60];
        assert_eq!(starts_intra(&vol_i, true), Some(true));
        assert_eq!(starts_intra(&[0, 0, 1, 0xB6, 0x50], true), Some(false));
        assert_eq!(starts_intra(&[0, 0, 1, 0xB6, 0x90], true), Some(false));
        assert_eq!(starts_intra(&i, true), None, "no VOP");
    }

    #[test]
    fn a_sequence_extension_tells_mpeg2_from_mpeg1() {
        let seq = [0, 0, 1, 0xB3, 0x14, 0, 0xF0, 0x13, 0xFF, 0xFF, 0xE0, 0x18];
        let ext = [0, 0, 1, 0xB5, 0x14, 0x8A];
        let gop = [0, 0, 1, 0xB8, 0, 8];
        assert_eq!(sequence_is_mpeg1(&[&seq[..], &ext].concat()), Some(false));
        assert_eq!(sequence_is_mpeg1(&[&gop[..], &seq, &gop].concat()), Some(true));
        assert_eq!(sequence_is_mpeg1(&seq), None, "cut");
        assert_eq!(sequence_is_mpeg1(&gop), None, "no sequence header");
        assert_eq!(sequence_is_mpeg1(&[&seq[..], &ext[..4]].concat()), None, "cut in the code");
    }
}
