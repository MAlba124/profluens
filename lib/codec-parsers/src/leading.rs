//! The keys no later picture reaches past, and the pictures behind an open one a decoder drops.

use crate::config::NalCodec;

const H264_SLICE: u8 = 1;
const H264_IDR: u8 = 5;
const HEVC_RASL_N: u8 = 8;
const HEVC_RASL_R: u8 = 9;
const HEVC_BLA_W_LP: u8 = 16;
const HEVC_IDR_N_LP: u8 = 20;
const HEVC_CRA: u8 = 21;
const HEVC_IRAP_LAST: u8 = 23;
const HEVC_VCL_LAST: u8 = 31;
const HEVC_END_OF_SEQUENCE: u8 = 36;
const HEVC_END_OF_BITSTREAM: u8 = 37;

/// Whether the unit `au` is a key no later picture reaches past, an IDR or a BLA. From the NALs
/// `kept` of [`crate::config::scan_unit`].
pub fn closed_key(codec: NalCodec, au: &[u8], kept: &[(usize, usize)]) -> bool {
    let first_vcl =
        kept.iter().filter_map(|&(start, _)| au.get(start)).find_map(|&header| match codec {
            NalCodec::H264 => {
                let nal_type = header & 0x1f;
                (H264_SLICE..=H264_IDR).contains(&nal_type).then_some(nal_type == H264_IDR)
            }
            NalCodec::H265 => {
                let nal_type = (header >> 1) & 0x3f;
                (nal_type <= HEVC_VCL_LAST)
                    .then_some((HEVC_BLA_W_LP..=HEVC_IDR_N_LP).contains(&nal_type))
            }
        });
    first_vcl.unwrap_or(false)
}

/// Whether the RASL pictures behind an HEVC key are decoded, they refer to pictures before it
/// (8.1.3). Behind an IDR, a BLA or the first key of a sequence they are not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Leading {
    #[default]
    BeforeKey,
    Skipped,
    Decoded,
}

impl Leading {
    /// Whether the unit `au` of NALs `kept` is one a decoder drops, in decode order.
    pub fn skips(&mut self, au: &[u8], kept: &[(usize, usize)]) -> bool {
        let mut picture_seen = false;
        let mut skipped = false;
        for nal_type in
            kept.iter().filter_map(|&(start, _)| au.get(start)).map(|&header| (header >> 1) & 0x3f)
        {
            match nal_type {
                HEVC_END_OF_SEQUENCE | HEVC_END_OF_BITSTREAM => *self = Leading::BeforeKey,
                0..=HEVC_VCL_LAST if !picture_seen => {
                    picture_seen = true;
                    skipped = self.skips_picture(nal_type);
                }
                _ => {}
            }
        }
        skipped
    }

    fn skips_picture(&mut self, nal_type: u8) -> bool {
        match nal_type {
            HEVC_RASL_N | HEVC_RASL_R => return *self == Leading::Skipped,
            HEVC_BLA_W_LP..=HEVC_IDR_N_LP => *self = Leading::Skipped,
            HEVC_CRA..=HEVC_IRAP_LAST if *self == Leading::BeforeKey => *self = Leading::Skipped,
            HEVC_CRA..=HEVC_IRAP_LAST => *self = Leading::Decoded,
            _ => {}
        }
        false
    }
}

#[cfg(test)]
mod tests;
