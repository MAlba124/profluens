//! The little read of elementary streams, the first Annex B slice or MPEG picture header.

pub use profluens_codec_parsers::adts::{ADTS_FRAME_MAX, Adts};
pub use profluens_codec_parsers::annexb::starts_with_key;
pub use profluens_codec_parsers::mpeg::{sequence_is_mpeg1, starts_intra};

/// The most octets a display set joined of several PES packets has.
pub const DVB_SET_MAX: usize = 512 << 10;

/// Where the segments of a DVB subtitle PES data field end, ahead of its end marker, and whether
/// the last one ends the display set. None for one without a segment or with one cut short.
pub fn dvb_segments(field: &[u8]) -> Option<(usize, bool)> {
    let mut at = field.starts_with(&[0x20, 0x00]).then_some(2)?;
    let mut last = None;
    while let Some(&[0x0F, kind, _, _, high, low]) = field.get(at..).and_then(<[u8]>::first_chunk) {
        at += 6 + usize::from(u16::from_be_bytes([high, low]));
        last = Some(kind);
    }
    // a sync byte there starts a header cut short
    let ends = at <= field.len() && field.get(at) != Some(&0x0F);
    last.filter(|_| ends).map(|kind| (at, kind == 0x80))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_field_cut_inside_a_segment_or_its_header_is_none() {
        let field = [0x20, 0, 0x0F, 0x10, 0, 1, 0, 1, 7, 0x0F, 0x80, 0, 1, 0, 0, 0xFF];
        assert_eq!(dvb_segments(&field), Some((15, true)));
        assert_eq!(dvb_segments(&field[..15]), Some((15, true)), "without the end marker");
        assert_eq!(dvb_segments(&field[..9]), Some((9, false)));
        for cut in (3..9).chain(10..15) {
            assert_eq!(dvb_segments(&field[..cut]), None, "cut at {cut}");
        }
        let stuffed = [&field[..15], &[0, 0]].concat();
        assert_eq!(dvb_segments(&stuffed), Some((15, true)), "stuffing is no segment");
    }
}
