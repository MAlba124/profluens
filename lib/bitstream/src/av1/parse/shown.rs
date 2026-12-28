//! How many frames a temporal unit shows, read from its OBU headers alone, for a decoder that
//! parses the rest itself.

use profluens_video::av1::{self, OBU_FRAME, OBU_FRAME_HEADER, OBU_SEQUENCE_HEADER};

use super::obu::{Bits, in_operating_point};
use super::seq::{SequenceHeader, parse_sequence_header};

/// What a unit's frame headers are read against, from the last sequence header.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Seq {
    /// `reduced_still_picture_header`, one shown key frame and no `show_existing_frame` bit.
    pub reduced: bool,
    /// `operating_point_idc[0]`, the layers of operating point 0.
    pub idc: u16,
}

impl Seq {
    pub fn of(header: &SequenceHeader) -> Seq {
        Seq { reduced: header.reduced_still_picture_header, idc: header.operating_point_idc() }
    }
}

/// Whether a frame header payload shows a frame (AV1 5.9.2). A frame OBU never shows an
/// existing frame, dav1d refuses one that says so.
fn shows(payload: &[u8], seq: Seq, frame_obu: bool) -> bool {
    if seq.reduced {
        return true;
    }
    let mut r = Bits::new(payload);
    match r.flag() {
        Ok(true) => !frame_obu,
        // frame_type, then show_frame
        Ok(false) => r.f(3).is_ok_and(|bits| bits & 1 == 1),
        Err(_) => false,
    }
}

/// Frames `unit` shows to operating point 0, as dav1d decodes them, so an OBU with the forbidden
/// bit counts. A sequence header in it updates `seq` for what follows, a broken one does not. A
/// frame header repeated between tile groups counts again. The count is short only where the
/// frame's own header is lost, dav1d takes a redundant one or the last unit's for it.
pub fn shown(unit: &[u8], seq: &mut Seq) -> u32 {
    let mut count = 0;
    for obu in av1::obus(unit).map_while(Result::ok) {
        if !in_operating_point(&obu, seq.idc) {
            continue;
        }
        match obu.obu_type {
            OBU_SEQUENCE_HEADER => {
                if let Ok(header) = parse_sequence_header(obu.payload) {
                    *seq = Seq::of(&header);
                }
            }
            OBU_FRAME | OBU_FRAME_HEADER => {
                count += u32::from(shows(obu.payload, *seq, obu.obu_type == OBU_FRAME));
            }
            _ => {}
        }
    }
    count
}

#[cfg(test)]
mod tests {
    // Test code, bit fields grouped by header field.
    #![allow(clippy::disallowed_methods, clippy::unusual_byte_groupings)]

    use super::*;

    /// One OBU with a size field, `ext` its extension byte.
    fn obu(out: &mut Vec<u8>, kind: u8, ext: Option<u8>, payload: &[u8]) {
        out.push(kind << 3 | 0x02 | if ext.is_some() { 0x04 } else { 0 });
        out.extend(ext);
        out.push(payload.len() as u8);
        out.extend_from_slice(payload);
    }

    #[test]
    fn shown_frames_count_shown_and_existing_frames_alone() {
        let mut seq = Seq::default();
        let mut tu = Vec::new();
        obu(&mut tu, 2, None, &[]);
        obu(&mut tu, OBU_FRAME, None, &[0b0_01_0_0000, 0xAA]); // hidden
        obu(&mut tu, OBU_FRAME, None, &[0b0_01_1_0000, 0xAA]); // shown
        obu(&mut tu, OBU_FRAME_HEADER, None, &[0b1_000_0000]); // shows an existing one
        obu(&mut tu, OBU_FRAME, None, &[0b1_000_0000]); // refused by dav1d
        obu(&mut tu, 7, None, &[0b0_00_1_0000]); // redundant
        assert_eq!(shown(&tu, &mut seq), 2);
        seq.reduced = true;
        assert_eq!(shown(&tu, &mut seq), 4, "every frame of a reduced still header shows");
    }

    #[test]
    fn layers_outside_operating_point_0_are_not_counted() {
        let mut seq = Seq::default();
        let mut tu = Vec::new();
        // level 0, 1x1, no tool on, operating point 0 is spatial 0, temporal 0
        let head = 0b000_0_0_0_0_00000_000100000001u32 << 8;
        let mut sequence = [0u8; 16];
        sequence[..4].copy_from_slice(&head.to_be_bytes());
        obu(&mut tu, OBU_SEQUENCE_HEADER, None, &sequence);
        obu(&mut tu, OBU_FRAME, Some(0), &[0b0_00_1_0000]);
        obu(&mut tu, OBU_FRAME, Some(1 << 3), &[0b0_01_1_0000]); // spatial 1
        obu(&mut tu, OBU_FRAME, Some(1 << 5), &[0b0_01_1_0000]); // temporal 1
        obu(&mut tu, OBU_FRAME, None, &[0b0_01_1_0000]);
        assert_eq!(shown(&tu, &mut seq), 2);
        assert_eq!(seq.idc, 0x101);
        assert_eq!(shown(&[0x32, 0x09, 1], &mut seq), 0, "a cut OBU ends the scan");
        obu(&mut tu, OBU_SEQUENCE_HEADER, None, &[0b0000_1000]);
        assert_eq!(shown(&tu, &mut seq), 2);
        assert_eq!(seq, Seq { reduced: false, idc: 0x101 }, "a cut header changes nothing");
        assert_eq!(shown(&[0xB2, 0x01, 0b0_01_1_0000], &mut seq), 1, "dav1d reads past the bit");
    }
}
