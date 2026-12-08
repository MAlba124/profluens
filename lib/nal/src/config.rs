//! Codec configuration records (avcC, hvcC, av1C) built from the stream a decoder takes, for a
//! muxer. Untrusted bytes, bounds checked.

use std::fmt;
use std::sync::LazyLock;

use memchr::memmem::Finder;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigError {
    NoSps,
    NoPps,
    NoVps,
    ShortSps,
    SetTooLarge { len: usize },
    TooManySets,
    NoSequenceHeader,
    BadObu,
    ShortSequenceHeader,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSps => f.write_str("no sequence parameter set ahead of the first picture"),
            Self::NoPps => f.write_str("no picture parameter set ahead of the first picture"),
            Self::NoVps => f.write_str("no video parameter set ahead of the first picture"),
            Self::ShortSps => f.write_str("a sequence parameter set ends early"),
            Self::SetTooLarge { len } => write!(f, "a parameter set of {len} bytes, past 65535"),
            Self::TooManySets => write!(f, "more than {MAX_SETS} parameter sets of one kind"),
            Self::NoSequenceHeader => {
                f.write_str("the first temporal unit has no sequence header OBU")
            }
            Self::BadObu => f.write_str("an OBU runs past its temporal unit"),
            Self::ShortSequenceHeader => f.write_str("the sequence header OBU ends early"),
        }
    }
}

impl std::error::Error for ConfigError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NalCodec {
    H264,
    H265,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NalKind {
    Vps,
    Sps,
    Pps,
    Vcl,
    Other,
}

impl NalCodec {
    pub fn kind(self, b0: u8) -> NalKind {
        match self {
            Self::H264 => match b0 & 0x1F {
                1..=5 => NalKind::Vcl,
                7 => NalKind::Sps,
                8 => NalKind::Pps,
                _ => NalKind::Other,
            },
            Self::H265 => match (b0 >> 1) & 0x3F {
                0..=31 => NalKind::Vcl,
                32 => NalKind::Vps,
                33 => NalKind::Sps,
                34 => NalKind::Pps,
                _ => NalKind::Other,
            },
        }
    }
}

// Built once, `memmem::find` builds a searcher per call.
static START_CODE: LazyLock<Finder<'static>> = LazyLock::new(|| Finder::new(&[0, 0, 1]));

fn start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let i = from + START_CODE.find(data.get(from..)?)?;
    Some(if i > from && data[i - 1] == 0 { (i - 1, 4) } else { (i, 3) })
}

/// The ranges [`nal_ranges`] yields, in order.
pub struct NalRanges<'a> {
    data: &'a [u8],
    next: Option<usize>,
}

/// The NAL units of an Annex B `data` as `(begin, end)` byte offsets into it, each from a
/// `00 00 01` start code to the next one. Bytes ahead of the first start code are skipped. Every
/// trailing zero byte is stripped, the first zero of a four byte start code and any zero padding
/// alike. A unit left empty is skipped, so each range holds at least its header byte.
///
/// The other two splitters, on the same bytes
/// - [`crate::annexb::nals`] gives slices, keeps every trailing zero, yields empty units.
/// - [`crate::h264parse::for_each_nal`] drops the one zero ahead of a start code and keeps the
///   rest.
pub fn nal_ranges(data: &[u8]) -> NalRanges<'_> {
    NalRanges { data, next: start_code(data, 0).map(|(at, len)| at + len) }
}

impl Iterator for NalRanges<'_> {
    type Item = (usize, usize);

    fn next(&mut self) -> Option<(usize, usize)> {
        loop {
            let begin = self.next?;
            let (mut end, after) = match start_code(self.data, begin) {
                Some((at, len)) => (at, Some(at + len)),
                None => (self.data.len(), None),
            };
            self.next = after;
            while end > begin && self.data[end - 1] == 0 {
                end -= 1;
            }
            if end > begin {
                return Some((begin, end));
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Scan {
    pub vcl: bool,
    pub out_len: usize,
    /// Every unit sits behind a four byte start code, so lengths overwrite them in place.
    pub in_place: bool,
}

pub fn scan(codec: NalCodec, data: &[u8]) -> Scan {
    let mut s = Scan { vcl: false, out_len: 0, in_place: true };
    let mut prev_end = 0usize;
    for (begin, end) in nal_ranges(data) {
        s.vcl |= codec.kind(data[begin]) == NalKind::Vcl;
        s.out_len += 4 + (end - begin);
        s.in_place &= begin == prev_end + 4;
        prev_end = end;
    }
    s.in_place &= prev_end == data.len() && s.out_len == data.len();
    s
}

pub fn to_length_prefixed_in_place(data: &mut [u8]) {
    let mut at = 0usize;
    while at + 4 <= data.len() {
        // Read before the write, the next start code is found from the unit's start.
        let next = start_code(data, at + 4).map_or(data.len(), |(n, _)| n);
        let len = (next - at - 4) as u32;
        data[at..at + 4].copy_from_slice(&len.to_be_bytes());
        at = next;
    }
}

pub fn to_length_prefixed(data: &[u8], out: &mut [u8]) -> usize {
    let mut w = 0usize;
    for (begin, end) in nal_ranges(data) {
        let n = end - begin;
        if w + 4 + n > out.len() {
            break;
        }
        out[w..w + 4].copy_from_slice(&(n as u32).to_be_bytes());
        out[w + 4..w + 4 + n].copy_from_slice(&data[begin..end]);
        w += 4 + n;
    }
    w
}

fn is_param_set(codec: NalCodec, b0: u8) -> bool {
    matches!(codec.kind(b0), NalKind::Vps | NalKind::Sps | NalKind::Pps)
}

/// The parameter sets of an Annex B access unit onto `out`, each behind a four byte start code,
/// the head a decoder opens with. Trailing zero bytes are left off, so the same sets give the
/// same head whatever start code followed them.
pub fn annexb_param_sets(codec: NalCodec, au: &[u8], out: &mut Vec<u8>) {
    for (a, b) in nal_ranges(au) {
        if is_param_set(codec, au[a]) {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&au[a..b]);
        }
    }
}

/// An Annex B access unit onto `out` without its parameter sets, each unit behind a four byte
/// start code. False with `out` untouched when it carries none.
pub fn strip_param_sets(codec: NalCodec, au: &[u8], out: &mut Vec<u8>) -> bool {
    if !nal_ranges(au).any(|(a, _)| is_param_set(codec, au[a])) {
        return false;
    }
    out.reserve(au.len());
    for (a, b) in nal_ranges(au) {
        if !is_param_set(codec, au[a]) {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&au[a..b]);
        }
    }
    true
}

/// What a sink needs of an Annex B access unit, from one pass over it (`scan_unit`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UnitScan {
    /// It carries a VPS, SPS or PPS.
    pub param_sets: bool,
    /// The TemporalId all its pictures share when each is one nothing at that sub-layer refers
    /// to, H.264 slices with nal_ref_idc 0 at 0, HEVC _N types (7.4.2.2). None without one.
    pub nonref: Option<u8>,
    /// Its length without the parameter sets, as `strip_param_sets` writes it.
    pub kept_len: usize,
}

/// One pass over an Annex B access unit. Its NALs other than parameter sets go onto `kept` as
/// ranges of `au` without trailing zero bytes, `kept_bytes` writes them out.
pub fn scan_unit(codec: NalCodec, au: &[u8], kept: &mut Vec<(usize, usize)>) -> UnitScan {
    kept.clear();
    let mut s = UnitScan::default();
    let mut vcl = false;
    for (a, b) in nal_ranges(au) {
        let h = au[a];
        match codec.kind(h) {
            NalKind::Vps | NalKind::Sps | NalKind::Pps => {
                s.param_sets = true;
                continue;
            }
            NalKind::Vcl => {
                let tid = match codec {
                    NalCodec::H264 => (h & 0x60 == 0).then_some(0),
                    NalCodec::H265 => {
                        let t = (h >> 1) & 0x3F;
                        let free = t <= 14 && t & 1 == 0 && a + 1 < b;
                        free.then(|| (au[a + 1] & 7).saturating_sub(1))
                    }
                };
                s.nonref = if vcl { s.nonref.filter(|&p| Some(p) == tid) } else { tid };
                vcl = true;
            }
            NalKind::Other => {}
        }
        kept.push((a, b));
        s.kept_len += 4 + (b - a);
    }
    s
}

/// `unreferenced` from a scan, `head` read only for an HEVC unit that may be.
pub fn scan_unreferenced(codec: NalCodec, head: &[u8], s: &UnitScan) -> bool {
    s.nonref.is_some_and(|t| match codec {
        NalCodec::H264 => true,
        NalCodec::H265 => hevc_top_layer(head) == Some(t),
    })
}

const START4: [u8; 4] = [0, 0, 0, 1];

/// What leads each NAL `kept_bytes` writes, four bytes either way so `kept_len` holds for both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NalPrefix {
    /// A four byte start code, as `strip_param_sets` writes it.
    StartCode,
    /// Its length in four big endian bytes, as ISO/IEC 14496-15 samples carry it.
    Length,
}

impl NalPrefix {
    fn of(self, nal: &[u8]) -> [u8; 4] {
        match self {
            NalPrefix::StartCode => START4,
            NalPrefix::Length => (nal.len() as u32).to_be_bytes(),
        }
    }
}

/// Bytes `at..` of the unit `kept` of `scan_unit` describes onto `out`, each NAL behind
/// `prefix`. A fragment is cut without the whole copy. Gives how many it wrote, short of `out`
/// only at the end.
pub fn kept_bytes(
    au: &[u8],
    kept: &[(usize, usize)],
    prefix: NalPrefix,
    mut at: usize,
    out: &mut [u8],
) -> usize {
    let mut w = 0usize;
    for &(a, b) in kept {
        let Some(nal) = au.get(a..b) else { break };
        let lead = prefix.of(nal);
        for seg in [&lead[..], nal] {
            if at >= seg.len() {
                at -= seg.len();
                continue;
            }
            let k = (seg.len() - at).min(out.len() - w);
            out[w..w + k].copy_from_slice(&seg[at..at + k]);
            w += k;
            at = 0;
            if w == out.len() {
                return w;
            }
        }
    }
    w
}

/// The unit `kept` of `scan_unit` describes onto `out`, each NAL behind `prefix`.
pub fn extend_kept(au: &[u8], kept: &[(usize, usize)], prefix: NalPrefix, out: &mut Vec<u8>) {
    for &(a, b) in kept {
        let Some(nal) = au.get(a..b) else { break };
        out.extend_from_slice(&prefix.of(nal));
        out.extend_from_slice(nal);
    }
}

/// The highest TemporalId of an HEVC stream, sps_max_sub_layers_minus1 of the first SPS in the
/// Annex B `head` (7.3.2.2.1). The field sits ahead of any emulation prevention byte.
pub fn hevc_top_layer(head: &[u8]) -> Option<u8> {
    let (a, b) = nal_ranges(head).find(|&(a, _)| NalCodec::H265.kind(head[a]) == NalKind::Sps)?;
    head[a..b].get(2).map(|v| (v >> 1) & 7)
}

/// Whether every picture of an Annex B access unit is one nothing refers to, H.264 slices with
/// nal_ref_idc 0 and HEVC sub-layer non-reference pictures of the highest sub-layer. A decoder
/// seeking past such a picture may drop it undecoded. `head` holds the stream's parameter sets,
/// an HEVC unit is never judged so without an SPS there.
pub fn unreferenced(codec: NalCodec, head: &[u8], au: &[u8]) -> bool {
    let top = match codec {
        NalCodec::H264 => 0,
        NalCodec::H265 => match hevc_top_layer(head) {
            Some(t) => t,
            None => return false,
        },
    };
    let mut vcl = false;
    for (a, b) in nal_ranges(au) {
        let n = &au[a..b];
        if codec.kind(n[0]) != NalKind::Vcl {
            continue;
        }
        let free = match codec {
            NalCodec::H264 => n[0] & 0x60 == 0,
            // The _N types are the even ones up to RSV_VCL_N14 (7.4.2.2).
            NalCodec::H265 => {
                let t = (n[0] >> 1) & 0x3F;
                n.get(1).is_some_and(|h| t <= 14 && t & 1 == 0 && (h & 7).saturating_sub(1) == top)
            }
        };
        if !free {
            return false;
        }
        vcl = true;
    }
    vcl
}

pub const MAX_SETS: usize = 16;

#[derive(Clone, Debug)]
pub struct ParamSets {
    codec: NalCodec,
    bytes: Vec<u8>,
    spans: Vec<(NalKind, usize, usize)>,
}

impl ParamSets {
    // Cold path, once per track.
    #[allow(clippy::disallowed_methods)]
    pub fn new(codec: NalCodec) -> Self {
        Self { codec, bytes: Vec::new(), spans: Vec::new() }
    }

    pub fn codec(&self) -> NalCodec {
        self.codec
    }

    fn sets(&self, kind: NalKind) -> impl Iterator<Item = &[u8]> {
        self.spans.iter().filter(move |s| s.0 == kind).map(|&(_, a, b)| &self.bytes[a..b])
    }

    pub fn absorb(&mut self, data: &[u8]) -> Result<(), ConfigError> {
        for (begin, end) in nal_ranges(data) {
            let nal = &data[begin..end];
            let kind = self.codec.kind(nal[0]);
            if !matches!(kind, NalKind::Vps | NalKind::Sps | NalKind::Pps) {
                continue;
            }
            if nal.len() > u16::MAX as usize {
                return Err(ConfigError::SetTooLarge { len: nal.len() });
            }
            if self.sets(kind).any(|s| s == nal) {
                continue;
            }
            if self.sets(kind).count() >= MAX_SETS {
                return Err(ConfigError::TooManySets);
            }
            let at = self.bytes.len();
            self.bytes.extend_from_slice(nal);
            self.spans.push((kind, at, self.bytes.len()));
        }
        Ok(())
    }

    pub fn record(&self) -> Result<Vec<u8>, ConfigError> {
        match self.codec {
            NalCodec::H264 => self.avcc(),
            NalCodec::H265 => self.hvcc(),
        }
    }

    /// The coded size from the first SPS. H.264's would take a full SPS parse, so it is `None`.
    pub fn size(&self) -> Option<(u32, u32)> {
        match self.codec {
            NalCodec::H265 => {
                let sps = hevc_sps(self.sets(NalKind::Sps).next()?).ok()?;
                Some((sps.width, sps.height))
            }
            NalCodec::H264 => None,
        }
    }

    // Cold path, once per track.
    #[allow(clippy::disallowed_methods)]
    fn avcc(&self) -> Result<Vec<u8>, ConfigError> {
        let sps = self.sets(NalKind::Sps).next().ok_or(ConfigError::NoSps)?;
        if self.sets(NalKind::Pps).next().is_none() {
            return Err(ConfigError::NoPps);
        }
        let info = avc_sps(sps)?;
        let mut out = Vec::with_capacity(16 + self.bytes.len());
        out.extend_from_slice(&[1, info.profile, info.compat, info.level, 0xFF]);
        out.push(0xE0 | self.sets(NalKind::Sps).count() as u8);
        for s in self.sets(NalKind::Sps) {
            out.extend_from_slice(&(s.len() as u16).to_be_bytes());
            out.extend_from_slice(s);
        }
        out.push(self.sets(NalKind::Pps).count() as u8);
        for s in self.sets(NalKind::Pps) {
            out.extend_from_slice(&(s.len() as u16).to_be_bytes());
            out.extend_from_slice(s);
        }
        // Fields past the PPS for profiles other than Baseline, Main or Extended, as ffmpeg writes
        // them (section 5.3.3.1.2).
        if !matches!(info.profile, 66 | 77 | 88) {
            out.push(0xFC | info.chroma);
            out.push(0xF8 | info.luma_bits);
            out.push(0xF8 | info.chroma_bits);
            out.push(0);
        }
        Ok(out)
    }

    // Cold path, once per track.
    #[allow(clippy::disallowed_methods)]
    fn hvcc(&self) -> Result<Vec<u8>, ConfigError> {
        let sps = self.sets(NalKind::Sps).next().ok_or(ConfigError::NoSps)?;
        if self.sets(NalKind::Vps).next().is_none() {
            return Err(ConfigError::NoVps);
        }
        if self.sets(NalKind::Pps).next().is_none() {
            return Err(ConfigError::NoPps);
        }
        let h = hevc_sps(sps)?;
        let mut out = Vec::with_capacity(32 + self.bytes.len());
        out.push(1);
        out.push(h.ptl[0]);
        out.extend_from_slice(&h.ptl[1..12]);
        out.extend_from_slice(&[0xF0, 0x00, 0xFC]);
        out.push(0xFC | h.chroma);
        out.push(0xF8 | h.luma_bits);
        out.push(0xF8 | h.chroma_bits);
        out.extend_from_slice(&[0, 0]);
        out.push((h.layers << 3) | (u8::from(h.nested) << 2) | 3);
        out.push(3);
        for (kind, t) in [(NalKind::Vps, 32u8), (NalKind::Sps, 33), (NalKind::Pps, 34)] {
            // array_completeness 0, the sets may come in band too (`hev1`).
            out.push(t);
            out.extend_from_slice(&(self.sets(kind).count() as u16).to_be_bytes());
            for s in self.sets(kind) {
                out.extend_from_slice(&(s.len() as u16).to_be_bytes());
                out.extend_from_slice(s);
            }
        }
        Ok(out)
    }
}

/// Payload bytes with emulation prevention removed (H.264 section 7.4.1).
fn unescape(nal: &[u8], out: &mut [u8]) -> usize {
    let (mut w, mut zeros) = (0usize, 0u32);
    for &b in nal {
        if w == out.len() {
            break;
        }
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out[w] = b;
        w += 1;
    }
    w
}

struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, at: 0 }
    }

    fn bit(&mut self) -> Option<u32> {
        let b = *self.data.get(self.at / 8)?;
        let v = (b >> (7 - self.at % 8)) & 1;
        self.at += 1;
        Some(u32::from(v))
    }

    fn bits(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.bit()?;
        }
        Some(v)
    }

    fn skip(&mut self, n: usize) -> Option<()> {
        self.at = self.at.checked_add(n)?;
        (self.at <= self.data.len() * 8).then_some(())
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0u32;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1u32 << zeros) - 1 + self.bits(zeros)?)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AvcSps {
    pub profile: u8,
    pub compat: u8,
    pub level: u8,
    pub chroma: u8,
    pub luma_bits: u8,
    pub chroma_bits: u8,
}

/// The fields an avcC record copies from an H.264 SPS NAL, header byte included. Profile,
/// constraint flags and level, and for the high profiles the chroma format and the bit depths
/// less 8, clamped to 3 and 7 rather than refused. Reads nothing past the bit depths, from the
/// first 64 bytes with every `03` behind two zeros dropped. [`ConfigError::ShortSps`] when the
/// set ends before those fields, a set cut after them is taken.
///
/// [`crate::h264parse::parse_sps`] reads the whole set for a decoder. It refuses a value out of
/// range and a set that ends before its VUI flag. A muxer writing a record wants this one, a
/// decoder or anything that needs the picture size wants the parser.
pub fn avc_sps(nal: &[u8]) -> Result<AvcSps, ConfigError> {
    let mut raw = [0u8; 64];
    let n = unescape(nal, &mut raw);
    let f = || -> Option<AvcSps> {
        let mut r = Bits::new(&raw[..n]);
        r.skip(8)?;
        let profile = r.bits(8)? as u8;
        let compat = r.bits(8)? as u8;
        let level = r.bits(8)? as u8;
        r.ue()?;
        let (mut chroma, mut luma_bits, mut chroma_bits) = (1u8, 0u8, 0u8);
        if matches!(
            profile,
            100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
        ) {
            chroma = r.ue()?.min(3) as u8;
            if chroma == 3 {
                r.bit()?;
            }
            luma_bits = r.ue()?.min(7) as u8;
            chroma_bits = r.ue()?.min(7) as u8;
        }
        Some(AvcSps { profile, compat, level, chroma, luma_bits, chroma_bits })
    };
    f().ok_or(ConfigError::ShortSps)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HevcSps {
    pub ptl: [u8; 12],
    pub chroma: u8,
    pub luma_bits: u8,
    pub chroma_bits: u8,
    pub layers: u8,
    pub nested: bool,
    pub width: u32,
    pub height: u32,
}

/// The fields an hvcC record copies from an HEVC SPS NAL, two byte header included. The profile,
/// tier and level bytes, the sub-layer count and nesting flag, the chroma format and the bit
/// depths less 8, clamped to 3 and 7 rather than refused, and the coded size before the
/// conformance window crops it, unbounded. Reads nothing past the bit depths, from the first 256
/// bytes with every `03` behind two zeros dropped. [`ConfigError::ShortSps`] when the set ends
/// before those fields, a set cut after them is taken.
///
/// [`crate::h265parse::parse_sps`] reads the whole set for a decoder. It refuses a value out of
/// range, a size past 16384 and a set that ends before its VUI flag, and states the cropped size.
/// A muxer writing a record wants this one, a decoder or a display size wants the parser.
pub fn hevc_sps(nal: &[u8]) -> Result<HevcSps, ConfigError> {
    let mut raw = [0u8; 256];
    let n = unescape(nal, &mut raw);
    let f = || -> Option<HevcSps> {
        let mut r = Bits::new(&raw[..n]);
        r.skip(16)?;
        r.bits(4)?;
        let sub = r.bits(3)? as usize;
        let nested = r.bit()? == 1;
        let mut ptl = [0u8; 12];
        for b in ptl.iter_mut() {
            *b = r.bits(8)? as u8;
        }
        let mut present = [(false, false); 8];
        for p in present.iter_mut().take(sub) {
            *p = (r.bit()? == 1, r.bit()? == 1);
        }
        if sub > 0 {
            r.skip(2 * (8 - sub))?;
        }
        for &(profile, level) in present.iter().take(sub) {
            r.skip(if profile { 88 } else { 0 } + if level { 8 } else { 0 })?;
        }
        r.ue()?;
        let chroma = r.ue()?.min(3) as u8;
        if chroma == 3 {
            r.bit()?;
        }
        let width = r.ue()?;
        let height = r.ue()?;
        if r.bit()? == 1 {
            for _ in 0..4 {
                r.ue()?;
            }
        }
        let luma_bits = r.ue()?.min(7) as u8;
        let chroma_bits = r.ue()?.min(7) as u8;
        Some(HevcSps {
            ptl,
            chroma,
            luma_bits,
            chroma_bits,
            layers: (sub as u8 + 1).min(7), // numTemporalLayers is 3 bits
            nested,
            width,
            height,
        })
    };
    f().ok_or(ConfigError::ShortSps)
}

const OBU_SEQUENCE_HEADER: u8 = 1;
const OBU_TEMPORAL_DELIMITER: u8 = 2;

fn obu_at(data: &[u8], at: usize) -> Result<(u8, usize, usize, usize), ConfigError> {
    let h = *data.get(at).ok_or(ConfigError::BadObu)?;
    let kind = (h >> 3) & 0x0F;
    let ext = h & 0x04 != 0;
    let has_size = h & 0x02 != 0;
    let mut p = at + 1 + usize::from(ext);
    let size = if has_size {
        let mut v = 0u64;
        let mut i = 0;
        loop {
            let b = *data.get(p).ok_or(ConfigError::BadObu)?;
            p += 1;
            v |= u64::from(b & 0x7F) << (7 * i);
            i += 1;
            if b & 0x80 == 0 {
                break;
            }
            if i == 8 {
                return Err(ConfigError::BadObu);
            }
        }
        usize::try_from(v).map_err(|_| ConfigError::BadObu)?
    } else {
        data.len().checked_sub(p).ok_or(ConfigError::BadObu)?
    };
    let end = p.checked_add(size).filter(|&e| e <= data.len()).ok_or(ConfigError::BadObu)?;
    Ok((kind, at, p, end))
}

pub fn leading_temporal_delimiter(data: &[u8]) -> usize {
    match obu_at(data, 0) {
        Ok((OBU_TEMPORAL_DELIMITER, _, _, end)) => end,
        _ => 0,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Av1Seq {
    pub profile: u8,
    pub level: u8,
    pub tier: u8,
    pub high_bitdepth: bool,
    pub twelve_bit: bool,
    pub mono: bool,
    pub sub_x: bool,
    pub sub_y: bool,
    pub chroma_position: u8,
    pub width: u32,
    pub height: u32,
}

#[allow(clippy::too_many_lines)]
pub fn av1_sequence_header(p: &[u8]) -> Result<Av1Seq, ConfigError> {
    let f = || -> Option<Av1Seq> {
        let mut r = Bits::new(p);
        let profile = r.bits(3)? as u8;
        r.bit()?; // still_picture
        let reduced = r.bit()? == 1;
        let (mut level, mut tier) = (0u8, 0u8);
        let mut timing = false;
        let mut decoder_model = false;
        let mut delay_len = 0u32;
        if reduced {
            level = r.bits(5)? as u8;
        } else {
            timing = r.bit()? == 1;
            if timing {
                r.skip(64)?;
                if r.bit()? == 1 {
                    let mut zeros = 0u32;
                    while r.bit()? == 0 {
                        zeros += 1;
                        if zeros >= 32 {
                            return None;
                        }
                    }
                    r.skip(zeros as usize)?;
                }
                decoder_model = r.bit()? == 1;
                if decoder_model {
                    delay_len = r.bits(5)? + 1;
                    r.skip(32 + 5 + 5)?;
                }
            }
            let initial_display = r.bit()? == 1;
            let points = r.bits(5)? + 1;
            for i in 0..points {
                r.skip(12)?;
                let l = r.bits(5)? as u8;
                let t = if l > 7 { r.bit()? as u8 } else { 0 };
                if i == 0 {
                    (level, tier) = (l, t);
                }
                if decoder_model && r.bit()? == 1 {
                    r.skip(2 * delay_len as usize + 1)?;
                }
                if initial_display && r.bit()? == 1 {
                    r.skip(4)?;
                }
            }
        }
        let wbits = r.bits(4)? + 1;
        let hbits = r.bits(4)? + 1;
        let width = r.bits(wbits)? + 1;
        let height = r.bits(hbits)? + 1;
        if !reduced && r.bit()? == 1 {
            r.skip(4 + 3)?;
        }
        r.skip(3)?; // 128x128 superblock, filter intra, intra edge filter
        if !reduced {
            r.skip(4)?; // interintra, masked compound, warped motion, dual filter
            let order_hint = r.bit()? == 1;
            if order_hint {
                r.skip(2)?;
            }
            let force_screen = if r.bit()? == 1 { 2 } else { r.bit()? };
            if force_screen > 0 && r.bit()? == 0 {
                r.bit()?;
            }
            if order_hint {
                r.skip(3)?;
            }
        }
        r.skip(3)?; // superres, cdef, restoration
        let high_bitdepth = r.bit()? == 1;
        let twelve_bit = profile == 2 && high_bitdepth && r.bit()? == 1;
        let mono = profile != 1 && r.bit()? == 1;
        let (mut cp, mut tc, mut mc) = (2u32, 2u32, 2u32);
        if r.bit()? == 1 {
            cp = r.bits(8)?;
            tc = r.bits(8)?;
            mc = r.bits(8)?;
        }
        let (mut sub_x, mut sub_y, mut chroma_position) = (true, true, 0u8);
        if mono {
            r.bit()?;
        } else if cp == 1 && tc == 13 && mc == 0 {
            (sub_x, sub_y) = (false, false);
        } else {
            r.bit()?; // color_range
            match profile {
                0 => {}
                1 => (sub_x, sub_y) = (false, false),
                _ if twelve_bit => {
                    sub_x = r.bit()? == 1;
                    sub_y = sub_x && r.bit()? == 1;
                }
                _ => (sub_x, sub_y) = (true, false),
            }
            if sub_x && sub_y {
                chroma_position = r.bits(2)? as u8;
            }
        }
        let _ = timing;
        Some(Av1Seq {
            profile,
            level,
            tier,
            high_bitdepth,
            twelve_bit,
            mono,
            sub_x,
            sub_y,
            chroma_position,
            width,
            height,
        })
    };
    f().ok_or(ConfigError::ShortSequenceHeader)
}

// Cold path, once per track.
#[allow(clippy::disallowed_methods)]
pub fn av1c(tu: &[u8]) -> Result<(Vec<u8>, Av1Seq), ConfigError> {
    let mut at = 0usize;
    while at < tu.len() {
        let (kind, start, payload, end) = obu_at(tu, at)?;
        if kind == OBU_SEQUENCE_HEADER {
            let s = av1_sequence_header(&tu[payload..end])?;
            let mut out = Vec::with_capacity(4 + end - start);
            out.push(0x81);
            out.push((s.profile << 5) | (s.level & 0x1F));
            out.push(
                (s.tier << 7)
                    | (u8::from(s.high_bitdepth) << 6)
                    | (u8::from(s.twelve_bit) << 5)
                    | (u8::from(s.mono) << 4)
                    | (u8::from(s.sub_x) << 3)
                    | (u8::from(s.sub_y) << 2)
                    | s.chroma_position,
            );
            out.push(0);
            // The OBU with its size field (section 2.3.3).
            out.extend_from_slice(&tu[start..end]);
            return Ok((out, s));
        }
        at = end;
    }
    Err(ConfigError::NoSequenceHeader)
}

/// The bits of a luma sample a codec configuration states, 8 where it states none. An avcC or
/// hvcC states it by the SPS it carries, an hvcC also by bitDepthLumaMinus8 (ISO/IEC 14496-15
/// section 8.3.3.1), which some muxers leave at 8. An av1C the high_bitdepth and twelve_bit flags
/// (AV1 in ISOBMFF section 2.3.3), a Matroska VP9 CodecPrivate is a feature list whose id 3 is
/// the bit depth (WebM codec mapping).
pub fn config_depth(family: &str, codec_private: &[u8]) -> u8 {
    match family {
        "h264/annexb" => sps_depth(false, codec_private).unwrap_or(8),
        "h265/annexb" => sps_depth(true, codec_private)
            .unwrap_or_else(|| codec_private.get(17).map_or(8, |b| (b & 7) + 8)),
        "av1" => match codec_private.get(2) {
            Some(b) if b & 0x20 != 0 => 12,
            Some(b) if b & 0x40 != 0 => 10,
            _ => 8,
        },
        "vp9" => {
            let mut at = 0;
            while let (Some(&id), Some(&len)) = (codec_private.get(at), codec_private.get(at + 1)) {
                let value = codec_private.get(at + 2..at + 2 + usize::from(len));
                if id == 3
                    && let Some(&d) = value.and_then(|v| v.first())
                {
                    return d;
                }
                at += 2 + usize::from(len);
            }
            8
        }
        _ => 8,
    }
}

/// The luma depth the first SPS of an avcC or hvcC states.
fn sps_depth(hevc: bool, record: &[u8]) -> Option<u8> {
    let (head, _) = crate::record::nal_head_from_config(record, hevc).ok()?;
    for (from, to) in nal_ranges(&head) {
        let nal = head.get(from..to)?;
        match (hevc, nal.first()?) {
            (true, h) if (h >> 1) & 0x3F == 33 => {
                return crate::h265parse::parse_sps(nal).map(|s| s.depth());
            }
            (false, h) if h & 0x1F == 7 => {
                let sps = crate::h264parse::parse_sps(nal)?;
                return Some((sps.bit_depth_luma_minus8 + 8).min(16) as u8);
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests;
