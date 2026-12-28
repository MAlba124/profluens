//! The OBU framing of an AV1 temporal unit (AV1 5.3), the one walk every crate reads OBUs with,
//! and the HDR metadata OBUs in it (AV1 5.8).

#![deny(unsafe_code)]
#![warn(dead_code)]

use std::fmt;

use crate::color::{ContentLight, Mastering};
use crate::h26x::Scan;
use crate::side::Kind;
use crate::t35::{T35Kind, classify};

pub const OBU_SEQUENCE_HEADER: u8 = 1;
pub const OBU_TEMPORAL_DELIMITER: u8 = 2;
pub const OBU_FRAME_HEADER: u8 = 3;
pub const OBU_TILE_GROUP: u8 = 4;
pub const OBU_METADATA: u8 = 5;
pub const OBU_FRAME: u8 = 6;
pub const OBU_REDUNDANT_FRAME_HEADER: u8 = 7;
pub const OBU_TILE_LIST: u8 = 8;
pub const OBU_PADDING: u8 = 15;
pub const METADATA_HDR_CLL: u32 = 1;
pub const METADATA_HDR_MDCV: u32 = 2;
pub const METADATA_ITUT_T35: u32 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObuError {
    Truncated,
    Leb128,
    Size,
}

impl fmt::Display for ObuError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ObuError::Truncated => "data ends inside an OBU header",
            ObuError::Leb128 => "leb128 too long or too large",
            ObuError::Size => "obu_size past the end of the unit",
        })
    }
}

impl std::error::Error for ObuError {}

/// `leb128()` (AV1 4.10.5) at the front of `data`, the value and its length.
pub fn leb128(data: &[u8]) -> Result<(u32, usize), ObuError> {
    let mut value = 0u64;
    for index in 0..8 {
        let byte = *data.get(index).ok_or(ObuError::Truncated)?;
        value |= u64::from(byte & 0x7F) << (7 * index);
        if byte & 0x80 == 0 {
            let value = u32::try_from(value).map_err(|_| ObuError::Leb128)?;
            return Ok((value, index + 1));
        }
    }
    Err(ObuError::Leb128)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Obu<'a> {
    pub obu_type: u8,
    /// `obu_forbidden_bit`, dav1d reads such an OBU, other readers refuse it.
    pub forbidden: bool,
    pub extension: bool,
    pub has_size: bool,
    pub temporal_id: u8,
    pub spatial_id: u8,
    pub payload: &'a [u8],
}

/// The OBU at the front of `data` and its length, header included (AV1 5.3). One with no size
/// field runs to the end of `data`.
pub fn next_obu(data: &[u8]) -> Result<(Obu<'_>, usize), ObuError> {
    let header = *data.first().ok_or(ObuError::Truncated)?;
    let (extension, has_size) = (header & 0x04 != 0, header & 0x02 != 0);
    let mut at = 1;
    let (mut temporal_id, mut spatial_id) = (0, 0);
    if extension {
        let layers = *data.get(1).ok_or(ObuError::Truncated)?;
        (temporal_id, spatial_id) = (layers >> 5, layers >> 3 & 3);
        at = 2;
    }
    let mut end = data.len();
    if has_size {
        let (size, len) = leb128(&data[at..])?;
        at += len;
        end = at.checked_add(size as usize).filter(|&e| e <= end).ok_or(ObuError::Size)?;
    }
    let obu = Obu {
        obu_type: header >> 3 & 0x0F,
        forbidden: header & 0x80 != 0,
        extension,
        has_size,
        temporal_id,
        spatial_id,
        payload: &data[at..end],
    };
    Ok((obu, end))
}

/// The OBUs of a temporal unit, an error ends them.
pub fn obus(mut data: &[u8]) -> impl Iterator<Item = Result<Obu<'_>, ObuError>> {
    std::iter::from_fn(move || {
        if data.is_empty() {
            return None;
        }
        let next = next_obu(data);
        data = next.map_or(&[], |(_, len)| &data[len..]);
        Some(next.map(|(obu, _)| obu))
    })
}

/// The drop rule of AV1 6.2.1, whether `idc` decodes the layer of `obu`.
pub fn in_operating_point(obu: &Obu<'_>, idc: u16) -> bool {
    if obu.obu_type == OBU_SEQUENCE_HEADER
        || obu.obu_type == OBU_TEMPORAL_DELIMITER
        || idc == 0
        || !obu.extension
    {
        return true;
    }
    let temporal = idc >> obu.temporal_id & 1 == 1;
    let spatial = idc >> (u16::from(obu.spatial_id) + 8) & 1 == 1;
    temporal && spatial
}

pub fn metadata(payload: &[u8], scan: &mut Scan<'_>) {
    let Ok((kind, len)) = leb128(payload) else {
        return;
    };
    let body = &payload[len..];
    match kind {
        METADATA_HDR_CLL => {
            if let Some(l) = ContentLight::from_cta861(body) {
                scan.light = Some(l);
            }
        }
        METADATA_HDR_MDCV => {
            if let Some(p) = body.get(..24) {
                let u16at = |o: usize| u16::from_be_bytes([p[o], p[o + 1]]);
                let u32at = |o: usize| u32::from_be_bytes([p[o], p[o + 1], p[o + 2], p[o + 3]]);
                let xy = |o: usize| [u16at(o), u16at(o + 2)];
                scan.mastering =
                    Some(Mastering::from_av1([xy(0), xy(4), xy(8)], xy(12), u32at(16), u32at(20)));
            }
        }
        METADATA_ITUT_T35 => {
            let Some(last) = body.iter().rposition(|&b| b != 0) else {
                return;
            };
            if body[last] != 0x80 {
                return;
            }
            let msg = &body[..last];
            if !matches!(classify(msg), T35Kind::Other) {
                scan.side.push(Kind::T35, msg);
            }
        }
        _ => {}
    }
}

/// Scans OBUs in order and stops at the first malformed one, later OBUs are not seen.
pub fn scan(tu: &[u8], scan: &mut Scan<'_>) {
    for obu in obus(tu).map_while(Result::ok) {
        if obu.obu_type == OBU_METADATA {
            metadata(obu.payload, scan);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]
    use super::*;
    use crate::side::{FrameMeta, Writer};

    fn obu(kind: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![kind << 3 | 0x02];
        let mut n = payload.len();
        loop {
            let b = (n & 0x7F) as u8;
            n >>= 7;
            out.push(if n > 0 { b | 0x80 } else { b });
            if n == 0 {
                break;
            }
        }
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn leb128_per_4_10_5() {
        assert_eq!(leb128(&[0xE5, 0x8E, 0x26]), Ok((624_485, 3)));
        assert_eq!(leb128(&[0x80, 0x80, 0x80, 0x80, 0x00]), Ok((0, 5)), "padded zero");
        assert_eq!(leb128(&[0x80]), Err(ObuError::Truncated));
        assert_eq!(leb128(&[0xFF; 9]), Err(ObuError::Leb128));
        assert_eq!(leb128(&[0xFF, 0xFF, 0xFF, 0xFF, 0x7F]), Err(ObuError::Leb128), "past 32 bits");
    }

    #[test]
    fn obus_split_a_temporal_unit() {
        let tu = [0x12, 0x00, 0x7E, 0b0100_1000, 0x02, 0xAA, 0xBB, 0xB0, 1, 2, 3];
        let got: Vec<_> = obus(&tu).collect();
        assert_eq!(got.len(), 3);
        let delimiter = got[0].unwrap();
        assert_eq!((delimiter.obu_type, delimiter.payload.len()), (OBU_TEMPORAL_DELIMITER, 0));
        assert!(delimiter.has_size && !delimiter.extension && !delimiter.forbidden);
        let pad = got[1].unwrap();
        assert_eq!(
            (pad.obu_type, pad.temporal_id, pad.spatial_id, pad.payload),
            (OBU_PADDING, 2, 1, &[0xAA, 0xBB][..])
        );
        let frame = got[2].unwrap();
        assert_eq!((frame.obu_type, frame.payload), (OBU_FRAME, &[1, 2, 3][..]));
        assert!(frame.forbidden && !frame.has_size, "the last one runs to the end");
        let cut = |tu: &[u8]| obus(tu).map(|o| o.map(|o| o.obu_type)).collect::<Vec<_>>();
        assert_eq!(cut(&[0x12, 0x05, 0]), [Err(ObuError::Size)], "an error is the last item");
        assert_eq!(cut(&[0x12, 0x00, 0x34]), [Ok(2), Err(ObuError::Truncated)], "no extension");
        assert_eq!(cut(&[0x32]), [Err(ObuError::Truncated)], "no size");
    }

    #[test]
    fn the_operating_point_drops_other_layers() {
        let layer = |temporal_id, spatial_id| Obu {
            obu_type: OBU_FRAME,
            forbidden: false,
            extension: true,
            has_size: true,
            temporal_id,
            spatial_id,
            payload: &[],
        };
        let idc = 0b1_0000_0011;
        assert!(in_operating_point(&layer(1, 0), idc));
        assert!(!in_operating_point(&layer(2, 0), idc));
        assert!(!in_operating_point(&layer(0, 1), idc));
        assert!(in_operating_point(&layer(5, 3), 0), "idc 0 takes all");
        let sequence = Obu { obu_type: OBU_SEQUENCE_HEADER, ..layer(2, 0) };
        assert!(in_operating_point(&sequence, idc), "a sequence header has no layer");
    }

    #[test]
    fn a_temporal_unit_gives_cll_mdcv_and_hdr10plus() {
        let mut t35 = vec![0xB5, 0x00, 0x3C, 0x00, 0x01, 0x04];
        t35.extend(crate::hdr10plus::sample_payload([70_000, 1, 1], 1000));
        let mut itut = vec![4];
        itut.extend_from_slice(&t35);
        itut.extend_from_slice(&[0x80, 0x00]);
        let mut mdcv = vec![2];
        for v in [46399u16, 19136, 11141, 52100, 8650, 3020, 20493, 21561] {
            mdcv.extend_from_slice(&v.to_be_bytes());
        }
        mdcv.extend_from_slice(&(1000u32 << 8).to_be_bytes());
        mdcv.extend_from_slice(&(50u32 << 10).to_be_bytes());
        let tu = [
            obu(2, &[]),
            obu(OBU_METADATA, &[1, 0x03, 0xE8, 0x01, 0x90]),
            obu(OBU_METADATA, &mdcv),
            obu(OBU_METADATA, &itut),
            obu(6, &[0x10, 0x20]),
        ]
        .concat();
        let mut side = [0u8; 256];
        let mut s = Scan::new(Writer::new(&mut side));
        scan(&tu, &mut s);
        assert_eq!(s.light, Some(ContentLight { max_cll: 1000, max_fall: 400 }));
        let m = s.mastering.unwrap();
        assert_eq!(
            (m.primaries[0][0], m.max_luminance, m.min_luminance),
            (35400, 10_000_000, 31_250)
        );
        let n = s.side.len();
        let meta = FrameMeta::read(&side[..n]).unwrap();
        assert_eq!(meta.hdr10plus().unwrap().unwrap().windows[0].maxscl[0], 70_000);
    }

    #[test]
    fn a_t35_without_its_trailing_bit_or_of_another_kind_is_dropped() {
        let mut side = [0u8; 64];
        let mut s = Scan::new(Writer::new(&mut side));
        metadata(&[4, 0xB5, 0x00, 0x3C, 0x00, 0x01, 0x04, 0x01, 0x40], &mut s);
        metadata(&[4, 0xB5, 0x00, 0x31, 0x47, 0x41, 0x39, 0x34, 0x80], &mut s);
        assert!(s.side.is_empty());
    }

    #[test]
    fn an_obu_with_an_extension_and_no_size_runs_to_the_end() {
        let tu = [OBU_METADATA << 3 | 0x04, 0x00, 1, 0x00, 0x10, 0x00, 0x08];
        let all: Vec<_> = obus(&tu).map(|o| o.map(|o| (o.obu_type, o.payload))).collect();
        assert_eq!(all, [Ok((OBU_METADATA, &[1, 0x00, 0x10, 0x00, 0x08][..]))]);
    }
}
