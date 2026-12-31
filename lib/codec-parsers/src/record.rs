//! The Annex B parameter sets of an avcC or hvcC record (ISO/IEC 14496-15). Record bytes are
//! untrusted, errors never panic.

use std::fmt;

use crate::config::{NalCodec, NalKind};
use crate::param_sets::avcc_extended;

const START_CODE: [u8; 4] = [0x00, 0x00, 0x00, 0x01];

/// An avcC or hvcC record that does not parse, with the field where it stops.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum RecordError {
    Truncated(&'static str),
    Malformed(&'static str),
}

impl fmt::Display for RecordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RecordError::Truncated(what) => write!(f, "truncated, {what}"),
            RecordError::Malformed(what) => write!(f, "malformed, {what}"),
        }
    }
}

impl std::error::Error for RecordError {}

/// The Annex B parameter-set head of an avcC or hvcC record and the NAL length size.
pub fn nal_head_from_config(
    codec_private: &[u8],
    is_hevc: bool,
) -> Result<(Vec<u8>, usize), RecordError> {
    if is_hevc { parse_hvcc(codec_private) } else { parse_avcc(codec_private) }
}

/// `AVCDecoderConfigurationRecord` (ISO/IEC 14496-15 section 5.3.3.1).
// Cold path, once per stream.
#[allow(clippy::disallowed_methods)]
fn parse_avcc(data: &[u8]) -> Result<(Vec<u8>, usize), RecordError> {
    let mut r = Cursor::new(data);
    let version = r.u8("avcC configurationVersion")?;
    if version != 1 {
        return Err(RecordError::Malformed("avcC configurationVersion != 1"));
    }
    r.skip(3, "avcC profile/compat/level")?; // profile, compatibility, level
    let length_size = (r.u8("avcC lengthSizeMinusOne")? & 0x03) as usize + 1;
    let num_sps = r.u8("avcC numOfSequenceParameterSets")? & 0x1F;
    let mut head = Vec::new();
    for _ in 0..num_sps {
        append_nal(&mut head, r.length_prefixed_u16("avcC SPS")?);
    }
    let num_pps = r.u8("avcC numOfPictureParameterSets")?;
    for _ in 0..num_pps {
        append_nal(&mut head, r.length_prefixed_u16("avcC PPS")?);
    }
    // muxers leave the fields behind the sets out or broken, so what does not parse is none
    let sets_len = head.len();
    let whole = !avcc_extended(data[1]) || append_extensions(&mut head, &mut r).is_ok();
    if !whole {
        head.truncate(sets_len);
    }
    Ok((head, length_size))
}

/// The SPS extensions of an avcC behind its chroma format and bit depths.
fn append_extensions(head: &mut Vec<u8>, r: &mut Cursor<'_>) -> Result<(), RecordError> {
    r.skip(3, "avcC chroma format and bit depths")?;
    for _ in 0..r.u8("avcC numOfSequenceParameterSetExt")? {
        let ext = r.length_prefixed_u16("avcC SPS extension")?;
        if ext.first().is_none_or(|&b0| NalCodec::H264.kind(b0) != NalKind::SpsExt) {
            return Err(RecordError::Malformed("avcC SPS extension type"));
        }
        append_nal(head, ext);
    }
    Ok(())
}

/// `HEVCDecoderConfigurationRecord` (ISO/IEC 14496-15 section 8.3.3.1).
// Cold path, once per stream.
#[allow(clippy::disallowed_methods)]
fn parse_hvcc(data: &[u8]) -> Result<(Vec<u8>, usize), RecordError> {
    let mut r = Cursor::new(data);
    let version = r.u8("hvcC configurationVersion")?;
    if version != 1 {
        return Err(RecordError::Malformed("hvcC configurationVersion != 1"));
    }
    // Octet 21's low 2 bits are lengthSizeMinusOne.
    let fixed = r.take(21, "hvcC fixed prefix")?;
    let length_size = (fixed[20] & 0x03) as usize + 1;
    let num_arrays = r.u8("hvcC numOfArrays")?;
    let mut head = Vec::new();
    for _ in 0..num_arrays {
        let _type_byte = r.u8("hvcC array type")?; // array_completeness | reserved | NAL type
        let num_nalus = r.u16("hvcC numNalus")?;
        for _ in 0..num_nalus {
            append_nal(&mut head, r.length_prefixed_u16("hvcC NAL")?);
        }
    }
    Ok((head, length_size))
}

/// `nal` onto `out` behind a four byte start code.
pub fn append_nal(out: &mut Vec<u8>, nal: &[u8]) {
    out.extend_from_slice(&START_CODE);
    out.extend_from_slice(nal);
}

struct Cursor<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, at: 0 }
    }

    fn u8(&mut self, what: &'static str) -> Result<u8, RecordError> {
        let b = *self.data.get(self.at).ok_or(RecordError::Truncated(what))?;
        self.at += 1;
        Ok(b)
    }

    fn u16(&mut self, what: &'static str) -> Result<u16, RecordError> {
        let hi = self.u8(what)? as u16;
        let lo = self.u8(what)? as u16;
        Ok((hi << 8) | lo)
    }

    fn skip(&mut self, n: usize, what: &'static str) -> Result<(), RecordError> {
        let _ = self.take(n, what)?;
        Ok(())
    }

    fn take(&mut self, n: usize, what: &'static str) -> Result<&'a [u8], RecordError> {
        let end = self.at.checked_add(n).ok_or(RecordError::Malformed(what))?;
        let s = self.data.get(self.at..end).ok_or(RecordError::Truncated(what))?;
        self.at = end;
        Ok(s)
    }

    fn length_prefixed_u16(&mut self, what: &'static str) -> Result<&'a [u8], RecordError> {
        let len = self.u16(what)? as usize;
        self.take(len, what)
    }
}

#[cfg(test)]
// Test vectors, not an element hot path.
#[allow(clippy::disallowed_methods, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn avcc_parses_to_annex_b_head() {
        let sps = [0x67, 0x42, 0x00, 0x0A];
        let pps = [0x68, 0xCE, 0x3C, 0x80];
        let mut cfg = vec![
            1, // configurationVersion
            0x42, 0x00, 0x0A, // profile, compat, level
            0xFF, // 111111 | lengthSizeMinusOne=3, lengthSize 4
            0xE1, // 111 | numOfSPS=1
        ];
        cfg.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        cfg.extend_from_slice(&sps);
        cfg.push(1); // numOfPPS
        cfg.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        cfg.extend_from_slice(&pps);

        let (head, length_size) = parse_avcc(&cfg).expect("avcC parses");
        assert_eq!(length_size, 4);
        let mut want = Vec::new();
        want.extend_from_slice(&START_CODE);
        want.extend_from_slice(&sps);
        want.extend_from_slice(&START_CODE);
        want.extend_from_slice(&pps);
        assert_eq!(head, want, "SPS then PPS as 4-byte start-code NALs");
    }

    #[test]
    fn the_sps_extensions_of_an_avcc_follow_its_sets_where_they_are_whole() {
        let sets = [1, 100, 0, 10, 0xFF, 0xE1, 0, 2, 0x67, 1, 1, 0, 2, 0x68, 2];
        let tail = [0xFD, 0xF8, 0xF8, 1, 0, 2, 0x6D, 0xD0];
        let (head, _) = parse_avcc(&sets).expect("avcC parses");
        let (extended, _) = parse_avcc(&[&sets[..], &tail].concat()).expect("avcC parses");
        assert_eq!(extended, [&head[..], &START_CODE, &tail[6..]].concat());
        for cut in 0..tail.len() {
            assert_eq!(parse_avcc(&[&sets[..], &tail[..cut]].concat()), Ok((head.clone(), 4)));
        }
        let mut junk = tail;
        junk[6] = 0x67;
        assert_eq!(parse_avcc(&[&sets[..], &junk].concat()), Ok((head.clone(), 4)), "no type 13");
        let mut main = [&sets[..], &tail].concat();
        main[1] = 77;
        assert_eq!(parse_avcc(&main), Ok((head, 4)), "a profile without them");
    }

    #[test]
    fn hvcc_parses_to_annex_b_head() {
        let vps = [0x40, 0x01, 0x0C];
        let sps = [0x42, 0x01, 0x01];
        let pps = [0x44, 0x01, 0xC0];
        let mut cfg = vec![1u8]; // configurationVersion
        cfg.extend_from_slice(&[0u8; 20]); // 20 octets of profile/tier/level/format info
        cfg.push(0xFC | 0x03); // octet 21: lengthSizeMinusOne=3 in the low 2 bits
        cfg.push(3); // numOfArrays
        for (nal_type, nal) in [(32u8, &vps[..]), (33, &sps[..]), (34, &pps[..])] {
            cfg.push(nal_type); // array_completeness|reserved|NAL_unit_type
            cfg.extend_from_slice(&1u16.to_be_bytes()); // numNalus = 1
            cfg.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            cfg.extend_from_slice(nal);
        }
        let (head, length_size) = parse_hvcc(&cfg).expect("hvcC parses");
        assert_eq!(length_size, 4);
        let mut want = Vec::new();
        for nal in [&vps[..], &sps[..], &pps[..]] {
            want.extend_from_slice(&START_CODE);
            want.extend_from_slice(nal);
        }
        assert_eq!(head, want, "VPS, SPS, PPS as 4-byte start-code NALs");
    }

    #[test]
    fn malformed_records_error_not_panic() {
        let cases: &[(&str, Vec<u8>, bool)] = &[
            ("empty avcC", vec![], false),
            ("avcC wrong version", vec![2, 0, 0, 0, 0xFF, 0xE0], false),
            ("avcC truncated before SPS count", vec![1, 0x42, 0x00, 0x0A, 0xFF], false),
            (
                "avcC SPS length runs past end",
                vec![1, 0x42, 0x00, 0x0A, 0xFF, 0xE1, 0xFF, 0xFF, 0x00],
                false,
            ),
            ("empty hvcC", vec![], true),
            ("hvcC wrong version", vec![9], true),
            ("hvcC truncated prefix", vec![1, 0, 0, 0], true),
        ];
        for (name, bytes, is_hevc) in cases {
            let r = nal_head_from_config(bytes, *is_hevc);
            assert!(r.is_err(), "{name} must error, not parse");
        }
    }
}
