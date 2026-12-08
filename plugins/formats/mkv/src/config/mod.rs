//! Annex B access units and AV1 temporal units as the samples a muxer stores. The parameter
//! set and NAL code moved to `pf_nal::config`, the items the daemon reads stay here as
//! deprecated aliases for one release.

use std::fmt;

use pf_nal::config as nal;
use profluens_core::memory::Memory;

/// Why an Annex B access unit gave no sample. Outside semver, for pf-mp4.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleError {
    /// No picture in it, parameter sets or other units alone. Nothing to store.
    NoPicture,
    /// A picture whose start codes cannot be rewritten in place, and the copy of `len` bytes was
    /// refused.
    CopyRefused { len: usize },
}

impl fmt::Display for SampleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoPicture => f.write_str("an access unit with no picture"),
            Self::CopyRefused { len } => {
                write!(f, "the {len} byte length-prefixed copy of a picture was refused")
            }
        }
    }
}

impl std::error::Error for SampleError {}

/// An Annex B access unit as a length-prefixed sample, rewritten in place when every unit sits
/// behind a four byte start code, else copied into what `alloc` gives for the length. Outside
/// semver, for pf-mp4.
#[doc(hidden)]
pub fn annexb_sample(
    codec: nal::NalCodec,
    mut mem: Memory,
    alloc: impl FnOnce(usize) -> Option<Memory>,
) -> Result<Memory, SampleError> {
    let s = nal::scan(codec, mem.data());
    if !s.vcl {
        return Err(SampleError::NoPicture);
    }
    if s.in_place {
        let n = mem.len();
        nal::to_length_prefixed_in_place(&mut mem.as_mut_full()[..n]);
        return Ok(mem);
    }
    let mut out = alloc(s.out_len).ok_or(SampleError::CopyRefused { len: s.out_len })?;
    let n = nal::to_length_prefixed(mem.data(), out.as_mut_full());
    out.set_len(n);
    Ok(out)
}

/// Outside semver, for pf-mp4.
#[doc(hidden)]
pub fn av1_sample(mem: Memory) -> Option<Memory> {
    let td = nal::leading_temporal_delimiter(mem.data());
    match td {
        0 => Some(mem),
        n if n < mem.len() => mem.slice(n, mem.len() - n),
        _ => None,
    }
}

#[deprecated(note = "moved to pf_nal::config::ConfigError")]
pub type ConfigError = nal::ConfigError;
#[deprecated(note = "moved to pf_nal::config::NalCodec")]
pub type NalCodec = nal::NalCodec;
#[deprecated(note = "moved to pf_nal::config::NalKind")]
pub type NalKind = nal::NalKind;
#[deprecated(note = "moved to pf_nal::config::NalPrefix")]
pub type NalPrefix = nal::NalPrefix;
#[deprecated(note = "moved to pf_nal::config::ParamSets")]
pub type ParamSets = nal::ParamSets;
#[deprecated(note = "moved to pf_nal::config::UnitScan")]
pub type UnitScan = nal::UnitScan;

#[deprecated(note = "moved to pf_nal::config::nals")]
#[inline]
pub fn nals(data: &[u8]) -> nal::Nals<'_> {
    nal::nals(data)
}

#[deprecated(note = "moved to pf_nal::config::scan_unit")]
#[inline]
pub fn scan_unit(codec: nal::NalCodec, au: &[u8], kept: &mut Vec<(usize, usize)>) -> nal::UnitScan {
    nal::scan_unit(codec, au, kept)
}

#[deprecated(note = "moved to pf_nal::config::kept_bytes")]
#[inline]
pub fn kept_bytes(
    au: &[u8],
    kept: &[(usize, usize)],
    prefix: nal::NalPrefix,
    at: usize,
    out: &mut [u8],
) -> usize {
    nal::kept_bytes(au, kept, prefix, at, out)
}

#[deprecated(note = "moved to pf_nal::config::extend_kept")]
#[inline]
pub fn extend_kept(au: &[u8], kept: &[(usize, usize)], prefix: nal::NalPrefix, out: &mut Vec<u8>) {
    nal::extend_kept(au, kept, prefix, out)
}

#[deprecated(note = "moved to pf_nal::config::av1c")]
#[inline]
pub fn av1c(tu: &[u8]) -> Result<(Vec<u8>, nal::Av1Seq), nal::ConfigError> {
    nal::av1c(tu)
}

#[deprecated(note = "moved to pf_nal::config::leading_temporal_delimiter")]
#[inline]
pub fn leading_temporal_delimiter(data: &[u8]) -> usize {
    nal::leading_temporal_delimiter(data)
}

#[cfg(test)]
// Test fixtures allocate freely.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    /// ffmpeg 8.1's record for x264 Baseline at 128x96.
    const AVCC_BASELINE: &str =
        "0142c00affe100176742c00ad9020db0110000030001000003001e0f12264801000568cb83cb20";

    #[test]
    fn a_unit_with_no_picture_and_a_refused_copy_are_told_apart() {
        let pool = profluens_core::memory::Pool::new(4096);
        let memory_of = |bytes: &[u8]| {
            let mut mem = pool.acquire_exact(bytes.len()).unwrap();
            mem.as_mut_full()[..bytes.len()].copy_from_slice(bytes);
            mem.set_len(bytes.len());
            mem
        };
        let (head, _) = pf_nal::record::nal_head_from_config(&hex(AVCC_BASELINE), false).unwrap();
        let refuse = |_: usize| None;
        let lone_sets = annexb_sample(nal::NalCodec::H264, memory_of(&head), refuse);
        assert_eq!(lone_sets.err(), Some(SampleError::NoPicture));
        let short_code = [0u8, 0, 1, 0x41, 0x9A, 0x02];
        let refused = annexb_sample(nal::NalCodec::H264, memory_of(&short_code), refuse);
        assert_eq!(refused.err(), Some(SampleError::CopyRefused { len: 7 }));
        let copied = annexb_sample(nal::NalCodec::H264, memory_of(&short_code), |len| {
            pool.acquire_exact(len)
        });
        assert_eq!(copied.unwrap().data(), [0, 0, 0, 3, 0x41, 0x9A, 0x02]);
        let four_byte_code = [0u8, 0, 0, 1, 0x41, 0x9A, 0x02];
        let in_place = annexb_sample(nal::NalCodec::H264, memory_of(&four_byte_code), refuse);
        assert_eq!(in_place.unwrap().data(), [0, 0, 0, 3, 0x41, 0x9A, 0x02], "no copy needed");
    }

    #[test]
    fn a_sample_rewritten_in_place_reframes_to_its_unit() {
        let (head, _) = pf_nal::record::nal_head_from_config(&hex(AVCC_BASELINE), false).unwrap();
        let mut tight = head.clone();
        tight.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x21]);
        let mut in_place = tight.clone();
        nal::to_length_prefixed_in_place(&mut in_place);
        let mut annexb = Vec::new();
        crate::Reframer::Nal { length_size: 4 }.reframe_into(&in_place, &mut annexb).unwrap();
        assert_eq!(annexb, tight);
    }
}
