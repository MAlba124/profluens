//! The parameter sets of an H.264 or H.265 stream by their ids, and the avcC or hvcC record they
//! make. Untrusted bytes, bounds checked.

// Cold path, once per track and per change of its sets.
#![allow(clippy::disallowed_methods)]

use crate::bits::{BitReader, de_emulate};
use crate::config::{self, ConfigError, NalCodec, NalKind};

pub(crate) const HEVC_SPS_PREFIX: usize = 192;
pub(crate) const HEVC_SUB_LAYERS_MAX: u32 = 7;
const H264_SPS_ID_MAX: u32 = 31;
const H264_PPS_ID_MAX: u32 = 255;
const HEVC_VPS_ID_MAX: u32 = 15;
const HEVC_SPS_ID_MAX: u32 = 15;
const HEVC_PPS_ID_MAX: u32 = 63;
const AVCC_SPS_MAX: usize = 31;
const AVCC_PPS_MAX: usize = 255;
const HEVC_PREFIX_SEI: u8 = 39;
const HEVC_SUFFIX_SEI: u8 = 40;
const HVCC_ARRAY_MAX: usize = HEVC_PPS_ID_MAX as usize + 1;
/// The parameter sets of one unit that are looked at, every id H.264 has.
pub(crate) const UNIT_SETS_MAX: usize = (H264_SPS_ID_MAX + 1 + H264_PPS_ID_MAX + 1) as usize;
const PUTS_MAX: usize = 2 * UNIT_SETS_MAX;

/// What a set does to one of its kind and id already held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Put {
    Replace,
    Keep,
}

#[derive(Clone, Copy, Debug)]
struct Span {
    kind: NalKind,
    id: Option<u16>,
    start: usize,
    end: usize,
}

/// The latest set of each id, in the order the ids came. The SEI messages of an hvcC are held as
/// [`NalKind::Other`].
#[derive(Clone, Debug)]
pub struct ParamSets {
    codec: NalCodec,
    bytes: Vec<u8>,
    spans: Vec<Span>,
    puts: usize,
}

impl ParamSets {
    pub fn new(codec: NalCodec) -> Self {
        Self { codec, bytes: Vec::new(), spans: Vec::new(), puts: 0 }
    }

    pub fn codec(&self) -> NalCodec {
        self.codec
    }

    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    /// Holds `nal` when it is a parameter set. One whose id does not parse goes by its bytes.
    pub(crate) fn put(&mut self, nal: &[u8], put: Put) -> Result<(), ConfigError> {
        let Some(&first) = nal.first() else {
            return Ok(());
        };
        let kind = self.codec.kind(first);
        if !kind.is_param_set() {
            return Ok(());
        }
        self.hold(kind, nal, put)
    }

    /// [`ParamSets::put`] for a unit of a codec head. An hvcC states the stream by SEI messages
    /// too (ISO/IEC 14496-15 section 8.3.3.1), those past what it holds are left out.
    pub(crate) fn put_of_head(&mut self, nal: &[u8], put: Put) -> Result<(), ConfigError> {
        if nal.first().is_some_and(|&first| is_sei(self.codec, first)) {
            if self.count(NalKind::Other) < HVCC_ARRAY_MAX {
                // no part of what bounds the parameter sets
                let puts = std::mem::take(&mut self.puts);
                let _ = self.hold(NalKind::Other, nal, put);
                self.puts = puts;
            }
            return Ok(());
        }
        self.put(nal, put)
    }

    pub(crate) fn has_sei(&self) -> bool {
        self.count(NalKind::Other) > 0
    }

    fn hold(&mut self, kind: NalKind, nal: &[u8], put: Put) -> Result<(), ConfigError> {
        if nal.len() > usize::from(u16::MAX) {
            return Err(ConfigError::SetTooLarge { len: nal.len() });
        }
        let id = set_id(self.codec, kind, nal);
        let found = self.spans.iter().position(|span| {
            span.kind == kind
                && span.id == id
                && (id.is_some() || &self.bytes[span.start..span.end] == nal)
        });
        if let Some(at) = found.filter(|_| id.is_some()) {
            let held = self.spans[at];
            if put == Put::Keep || &self.bytes[held.start..held.end] == nal {
                return Ok(());
            }
        }
        if self.puts == PUTS_MAX {
            return Err(ConfigError::TooManySets);
        }
        self.puts += 1;
        if found.is_some() && id.is_none() {
            return Ok(());
        }
        if found.is_none() && self.count(kind) >= count_max(self.codec, kind) {
            return Err(ConfigError::TooManySets);
        }
        let start = self.bytes.len();
        self.bytes.extend_from_slice(nal);
        let span = Span { kind, id, start, end: self.bytes.len() };
        match found {
            Some(at) => {
                self.spans[at] = span;
                self.compact();
            }
            None => self.spans.push(span),
        }
        Ok(())
    }

    /// Drops the bytes of replaced sets once they are more than those held.
    fn compact(&mut self) {
        let held: usize = self.spans.iter().map(|span| span.end - span.start).sum();
        if self.bytes.len() - held <= held {
            return;
        }
        let mut bytes = Vec::with_capacity(held);
        for span in &mut self.spans {
            let start = bytes.len();
            bytes.extend_from_slice(&self.bytes[span.start..span.end]);
            (span.start, span.end) = (start, bytes.len());
        }
        self.bytes = bytes;
    }

    /// The sets of an Annex B `data`, each in place of the one of its id.
    pub fn absorb(&mut self, data: &[u8]) -> Result<(), ConfigError> {
        self.puts = 0;
        for (start, end) in config::nal_ranges(data) {
            self.put(&data[start..end], Put::Replace)?;
        }
        Ok(())
    }

    /// The coded size from the first SPS. H.264's would take a full SPS parse, so it is `None`.
    pub fn size(&self) -> Option<(u32, u32)> {
        match self.codec {
            NalCodec::H265 => {
                let sps = config::hevc_sps(self.sets(NalKind::Sps).next()?).ok()?;
                Some((sps.width, sps.height))
            }
            NalCodec::H264 => None,
        }
    }

    fn sets(&self, kind: NalKind) -> impl Iterator<Item = &[u8]> {
        self.spans
            .iter()
            .filter(move |span| span.kind == kind)
            .map(|span| &self.bytes[span.start..span.end])
    }

    fn count(&self, kind: NalKind) -> usize {
        self.spans.iter().filter(|span| span.kind == kind).count()
    }

    /// The avcC or hvcC of the sets, with four byte lengths.
    pub fn record(&self) -> Result<Vec<u8>, ConfigError> {
        match self.codec {
            NalCodec::H264 => self.avcc(),
            NalCodec::H265 => self.hvcc(),
        }
    }

    fn avcc(&self) -> Result<Vec<u8>, ConfigError> {
        let sps = self.sets(NalKind::Sps).next().ok_or(ConfigError::NoSps)?;
        if self.count(NalKind::Pps) == 0 {
            return Err(ConfigError::NoPps);
        }
        let info = config::avc_sps(sps)?;
        let mut out = Vec::with_capacity(16 + 2 * self.spans.len() + self.bytes.len());
        out.extend_from_slice(&[1, info.profile, info.compat, info.level, 0xFF]);
        out.push(0xE0 | self.count(NalKind::Sps) as u8);
        self.extend_sets(NalKind::Sps, &mut out);
        out.push(self.count(NalKind::Pps) as u8);
        self.extend_sets(NalKind::Pps, &mut out);
        if avcc_extended(info.profile) {
            out.push(0xFC | info.chroma);
            out.push(0xF8 | info.luma_bits);
            out.push(0xF8 | info.chroma_bits);
            out.push(self.count(NalKind::SpsExt) as u8);
            self.extend_sets(NalKind::SpsExt, &mut out);
        }
        Ok(out)
    }

    fn hvcc(&self) -> Result<Vec<u8>, ConfigError> {
        let sps = self.sets(NalKind::Sps).next().ok_or(ConfigError::NoSps)?;
        if self.count(NalKind::Vps) == 0 {
            return Err(ConfigError::NoVps);
        }
        if self.count(NalKind::Pps) == 0 {
            return Err(ConfigError::NoPps);
        }
        let info = config::hevc_sps(sps)?;
        let layer_zero = self
            .sets(NalKind::Sps)
            .filter_map(|set| set.get(2).filter(|_| hevc_layer(set) == Some(0)));
        let (top, nested) = layer_zero.fold((0, true), |(top, nested), &byte| {
            (top.max((byte >> 1) & 7), nested && byte & 1 == 1)
        });
        let layers = (top + 1).min(HEVC_SUB_LAYERS_MAX as u8);
        let mut out = Vec::with_capacity(32 + 2 * self.spans.len() + self.bytes.len());
        out.push(1);
        out.extend_from_slice(&info.ptl);
        out.extend_from_slice(&[0xF0, 0x00, 0xFC]);
        out.push(0xFC | info.chroma);
        out.push(0xF8 | info.luma_bits);
        out.push(0xF8 | info.chroma_bits);
        out.extend_from_slice(&[0, 0]);
        out.push((layers << 3) | (u8::from(nested) << 2) | 3);
        let arrays = out.len();
        out.push(3);
        for (kind, nal_type) in [(NalKind::Vps, 32u8), (NalKind::Sps, 33), (NalKind::Pps, 34)] {
            out.push(nal_type);
            out.extend_from_slice(&(self.count(kind) as u16).to_be_bytes());
            self.extend_sets(kind, &mut out);
        }
        for nal_type in [HEVC_PREFIX_SEI, HEVC_SUFFIX_SEI] {
            let sei = || self.sets(NalKind::Other).filter(move |nal| hevc_type(nal[0]) == nal_type);
            let count = sei().count();
            if count > 0 {
                out[arrays] += 1;
                out.push(nal_type);
                out.extend_from_slice(&(count as u16).to_be_bytes());
                sei().for_each(|nal| extend_prefixed(nal, &mut out));
            }
        }
        Ok(out)
    }

    fn extend_sets(&self, kind: NalKind, out: &mut Vec<u8>) {
        self.sets(kind).for_each(|set| extend_prefixed(set, out));
    }
}

fn extend_prefixed(nal: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(&(nal.len() as u16).to_be_bytes());
    out.extend_from_slice(nal);
}

fn hevc_type(first: u8) -> u8 {
    (first >> 1) & 0x3F
}

fn is_sei(codec: NalCodec, first: u8) -> bool {
    codec == NalCodec::H265 && matches!(hevc_type(first), HEVC_PREFIX_SEI | HEVC_SUFFIX_SEI)
}

pub(crate) fn avcc_extended(profile: u8) -> bool {
    !matches!(profile, 66 | 77 | 88)
}

fn count_max(codec: NalCodec, kind: NalKind) -> usize {
    match (codec, kind) {
        (NalCodec::H264, NalKind::Sps) => AVCC_SPS_MAX,
        (NalCodec::H264, _) => AVCC_PPS_MAX,
        (NalCodec::H265, _) => HVCC_ARRAY_MAX,
    }
}

pub(crate) fn hevc_layer(nal: &[u8]) -> Option<u8> {
    match nal {
        [first, second, ..] => Some(((first & 1) << 5) | (second >> 3)),
        _ => None,
    }
}

pub(crate) fn hevc_sps_to_id(reader: &mut BitReader) -> Option<u32> {
    reader.u(4);
    let sub_layers_minus1 = reader.u(3);
    if sub_layers_minus1 >= HEVC_SUB_LAYERS_MAX {
        return None;
    }
    reader.u(1);
    reader.u(32);
    reader.u(32);
    reader.u(32);
    let mut present = [(false, false); HEVC_SUB_LAYERS_MAX as usize];
    for flags in present.iter_mut().take(sub_layers_minus1 as usize) {
        *flags = (reader.flag(), reader.flag());
    }
    if sub_layers_minus1 > 0 {
        reader.u(2 * (8 - sub_layers_minus1));
    }
    for (profile, level) in present.iter().take(sub_layers_minus1 as usize) {
        if *profile {
            reader.u(32);
            reader.u(32);
            reader.u(24);
        }
        if *level {
            reader.u(8);
        }
    }
    Some(sub_layers_minus1)
}

fn set_id(codec: NalCodec, kind: NalKind, nal: &[u8]) -> Option<u16> {
    let header = match codec {
        NalCodec::H264 => 1,
        NalCodec::H265 if hevc_layer(nal) == Some(0) => 2,
        NalCodec::H265 => return None,
    };
    let mut rbsp = [0u8; HEVC_SPS_PREFIX];
    let len = de_emulate(nal.get(header..)?, &mut rbsp);
    let mut reader = BitReader::new(&rbsp[..len]);
    let (id, id_max) = match (codec, kind) {
        (NalCodec::H264, NalKind::Sps) => {
            reader.u(24);
            (reader.ue(), H264_SPS_ID_MAX)
        }
        (NalCodec::H264, NalKind::SpsExt) => (reader.ue(), H264_SPS_ID_MAX),
        (NalCodec::H264, NalKind::Pps) => (reader.ue(), H264_PPS_ID_MAX),
        (NalCodec::H265, NalKind::Vps) => (reader.u(4), HEVC_VPS_ID_MAX),
        (NalCodec::H265, NalKind::Sps) => {
            hevc_sps_to_id(&mut reader)?;
            (reader.ue(), HEVC_SPS_ID_MAX)
        }
        (NalCodec::H265, NalKind::Pps) => (reader.ue(), HEVC_PPS_ID_MAX),
        _ => return None,
    };
    (!reader.overran() && id <= id_max).then_some(id as u16)
}

#[cfg(test)]
mod tests;
