//! Codec identification headers on an Ogg bos page, Opus, Vorbis, Speex and Theora.

/// The Opus identification header (RFC 7845 section 5.1), as much of it as a container needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpusHead {
    /// Channel count, never zero (RFC 7845 section 5.1).
    pub channels: u8,
    /// Samples to discard from the decoder output at start of playback, at 48 kHz (section 5.1).
    pub pre_skip: u16,
    /// The original input sample rate in Hz (RFC 7845 section 5.1). Informational, Opus decodes at
    /// 48 kHz.
    pub input_sample_rate: u32,
}

const OPUS_HEAD_MIN: usize = 19;

/// Parse an Opus identification header packet (RFC 7845 section 5.1).
pub fn parse_opus_head(packet: &[u8]) -> Option<OpusHead> {
    let rest = packet.strip_prefix(b"OpusHead")?;
    if rest.len() < OPUS_HEAD_MIN - 8 {
        return None;
    }
    if rest[0] >> 4 != 0 {
        return None; // incompatible major version
    }
    let channels = rest[1];
    if channels == 0 {
        return None;
    }
    Some(OpusHead {
        channels,
        pre_skip: u16::from_le_bytes([rest[2], rest[3]]),
        input_sample_rate: u32::from_le_bytes([rest[4], rest[5], rest[6], rest[7]]),
    })
}

/// The Vorbis identification header (Vorbis I section 4.2.2), as much of it as a container needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VorbisIdent {
    /// Channel count, never zero (Vorbis I section 4.2.2).
    pub channels: u8,
    /// Sample rate in Hz.
    pub sample_rate: u32,
}

const VORBIS_IDENT_LEN: usize = 30;

/// Parse a Vorbis identification header packet.
pub fn parse_vorbis_ident(packet: &[u8]) -> Option<VorbisIdent> {
    let rest = packet.strip_prefix(b"\x01vorbis")?;
    if packet.len() < VORBIS_IDENT_LEN {
        return None;
    }
    // Vorbis packs header integers LSB-first (Vorbis I section 1.2.2).
    if u32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]) != 0 {
        return None;
    }
    let channels = rest[4];
    let sample_rate = u32::from_le_bytes([rest[5], rest[6], rest[7], rest[8]]);
    if channels == 0 || sample_rate == 0 {
        return None;
    }
    Some(VorbisIdent { channels, sample_rate })
}

/// What the length of a Vorbis packet is read by, the two block sizes of the identification
/// header and which modes of the setup header use the long one (Vorbis I sections 4.2.2, 4.2.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VorbisBlocks {
    pub sample_rate: u32,
    short: u32,
    long: u32,
    /// The bits of a packet's mode number, `u8::MAX` while no setup header was read.
    mode_bits: u8,
    /// Bit `n` set for a mode `n` of long blocks.
    longs: u64,
}

/// A mode is a block flag, a window and a transform type, both 0, and a mapping number.
const MODE_BITS: usize = 1 + 16 + 16 + 8;
/// The mode count, 6 bits, is one less than there are.
const MODES_MAX: usize = 64;

impl VorbisBlocks {
    pub fn of_ident(packet: &[u8]) -> Option<VorbisBlocks> {
        let ident = parse_vorbis_ident(packet)?;
        let sizes = packet[28];
        let (short, long) = (sizes & 0x0F, sizes >> 4);
        (6 <= short && short <= long && long <= 13).then_some(VorbisBlocks {
            sample_rate: ident.sample_rate,
            short: 1 << short,
            long: 1 << long,
            mode_bits: u8::MAX,
            longs: 0,
        })
    }

    /// Reads the modes off the end of the setup header, where they stand ahead of the framing
    /// bit. Reading up to them from its start takes parsing every codebook.
    pub fn with_setup(self, packet: &[u8]) -> Option<VorbisBlocks> {
        let body = packet.strip_prefix(b"\x05vorbis")?;
        let bits = |at: usize, count: usize| {
            (0..count).fold(0u32, |value, bit| {
                let at = at + bit;
                value | u32::from(body[at / 8] >> (at % 8) & 1) << bit
            })
        };
        let last = body.iter().rposition(|byte| *byte != 0)?;
        let mut start = last * 8 + 7 - body[last].leading_zeros() as usize;
        let (mut longs, mut found) = (0u64, None);
        for modes in 1..=MODES_MAX {
            // a mode, and the count ahead of the first
            let Some(at) = start.checked_sub(MODE_BITS).filter(|at| *at >= 6) else {
                break;
            };
            if bits(at + 1, 32) != 0 || bits(at + 33, 8) >= MODES_MAX as u32 {
                break;
            }
            start = at;
            longs = longs << 1 | u64::from(bits(at, 1));
            if bits(at - 6, 6) as usize + 1 == modes {
                found = Some((modes, longs));
            }
        }
        let (modes, longs) = found?;
        let mode_bits = (usize::BITS - (modes - 1).leading_zeros()) as u8;
        Some(VorbisBlocks { mode_bits, longs, ..self })
    }

    /// The most samples a packet gives.
    pub fn packet_max(&self) -> u32 {
        self.long / 2
    }

    /// The block size of an audio packet (section 4.3.1), `None` for what is no audio.
    pub fn block(&self, packet: &[u8]) -> Option<u32> {
        let first = *packet.first()?;
        if first & 1 != 0 || self.mode_bits > 6 {
            return None;
        }
        let mode = first >> 1 & ((1 << self.mode_bits) - 1);
        Some(if self.longs >> mode & 1 == 1 { self.long } else { self.short })
    }
}

/// The Speex identification header (Speex manual section 7.3, Table 7.1), as much of it as a
/// container needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpeexHead {
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Channel count (`nb_channels`).
    pub channels: u8,
}

/// `Speex` with three trailing spaces (Speex manual section 7.3).
pub const SPEEX_MAGIC: &[u8; 8] = b"Speex   ";

const SPEEX_HEAD_LEN: usize = 80;

const SPEEX_RATE_AT: usize = 36;

const SPEEX_CHANNELS_AT: usize = 48;

/// Parse a Speex identification header packet (Speex manual section 7.3, Table 7.1).
pub fn parse_speex_head(packet: &[u8]) -> Option<SpeexHead> {
    if !packet.starts_with(SPEEX_MAGIC) || packet.len() < SPEEX_HEAD_LEN {
        return None;
    }
    let le32 = |at: usize| -> i32 {
        let b = &packet[at..at + 4];
        i32::from_le_bytes([b[0], b[1], b[2], b[3]])
    };
    let sample_rate = u32::try_from(le32(SPEEX_RATE_AT)).ok().filter(|&r| r > 0)?;
    let channels = u8::try_from(le32(SPEEX_CHANNELS_AT)).ok().filter(|&c| c > 0)?;
    Some(SpeexHead { sample_rate, channels })
}

const SPEEX_FRAME_SIZE_AT: usize = 56;

const SPEEX_FRAMES_PER_PACKET_AT: usize = 64;

/// The samples in each packet of the Speex stream whose identification header is `packet`,
/// `frames_per_packet` frames of `frame_size` (Speex manual section 7.3, Table 7.1).
pub fn speex_packet_samples(packet: &[u8]) -> Option<u32> {
    parse_speex_head(packet)?;
    let le32 = |at: usize| {
        let b = &packet[at..at + 4];
        u32::try_from(i32::from_le_bytes([b[0], b[1], b[2], b[3]])).ok()
    };
    let samples = le32(SPEEX_FRAME_SIZE_AT)?.checked_mul(le32(SPEEX_FRAMES_PER_PACKET_AT)?)?;
    (samples > 0).then_some(samples)
}

/// The Theora identification header (Theora I spec section 6.2), as much of it as a container
/// needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TheoraIdent {
    /// The picture region, the visible part of the coded frame.
    pub width: u32,
    pub height: u32,
    /// Frames `fps_num` over `fps_den` seconds, neither zero.
    pub fps_num: u32,
    pub fps_den: u32,
    /// KFGSHIFT, the bits of a granule position counting frames since the last keyframe.
    pub shift: u8,
    /// 1 where a granule counts from frame 0 (bitstream versions before 3.2.1), 0 where it
    /// counts frames through its own (Theora I section A.2.3).
    pub lag: u64,
}

const THEORA_IDENT_LEN: usize = 42;

/// Parse a Theora identification header packet (Theora I spec section 6.2, Figure 6.2).
pub fn parse_theora_ident(packet: &[u8]) -> Option<TheoraIdent> {
    let p = packet.strip_prefix(b"\x80theora").filter(|_| packet.len() >= THEORA_IDENT_LEN)?;
    // A major version other than 3 or a later minor is a stream this spec does not read.
    if p[0] != 3 || p[1] > 2 {
        return None;
    }
    let be24 = |at: usize| u32::from_be_bytes([0, p[at], p[at + 1], p[at + 2]]);
    let be32 = |at: usize| u32::from_be_bytes([p[at], p[at + 1], p[at + 2], p[at + 3]]);
    let id = TheoraIdent {
        width: be24(7),
        height: be24(10),
        fps_num: be32(15),
        fps_den: be32(19),
        shift: (p[33] & 0x03) << 3 | p[34] >> 5,
        lag: u64::from((p[1], p[2]) < (2, 1)),
    };
    (id.width > 0 && id.height > 0 && id.fps_num > 0 && id.fps_den > 0).then_some(id)
}

/// The frames through the one a Theora granule names, the keyframe's number plus the frames since
/// it plus `lag` (Theora I section A.2.3).
pub fn theora_frames(granule: u64, shift: u8, lag: u64) -> u64 {
    let since = granule & ((1u64 << shift) - 1);
    (granule >> shift).saturating_add(since).saturating_add(lag)
}

/// The frames before the keyframe a Theora granule's frame decodes from, `None` for a granule
/// naming no frame, a header page's 0 at version 3.2.1.
pub fn theora_keyframe(granule: u64, shift: u8, lag: u64) -> Option<u64> {
    (granule >> shift).saturating_add(lag).checked_sub(1)
}

/// Every family a stream goes out as, skeleton streams are skipped.
pub static EMITS: &[&str] = &["opus", "flac/ogg", "vorbis", "speex", "theora"];

/// The codec mapping of a logical bitstream, from the identification packet on its bos page (RFC
/// 3533 section 6 puts exactly that packet there).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mapping {
    Opus,
    Flac,
    Vorbis,
    Speex,
    Theora,
    Skeleton,
    Unknown,
}

const FLAC_MAGIC: [u8; 5] = [0x7F, b'F', b'L', b'A', b'C'];

impl Mapping {
    /// The mapping whose identification packet is `packet`.
    pub fn identify(packet: &[u8]) -> Mapping {
        match packet {
            p if p.starts_with(b"OpusHead") => Mapping::Opus,
            p if p.starts_with(&FLAC_MAGIC) => Mapping::Flac,
            p if p.starts_with(b"\x01vorbis") => Mapping::Vorbis,
            p if p.starts_with(SPEEX_MAGIC) => Mapping::Speex,
            p if p.starts_with(b"\x80theora") => Mapping::Theora,
            p if p.starts_with(b"fishead\0") => Mapping::Skeleton,
            _ => Mapping::Unknown,
        }
    }

    /// The family its packets go out as.
    pub fn family(self) -> &'static str {
        match self {
            Mapping::Opus => "opus",
            Mapping::Flac => "flac/ogg",
            Mapping::Vorbis => "vorbis",
            Mapping::Speex => "speex",
            Mapping::Theora => "theora",
            Mapping::Skeleton => "skeleton",
            Mapping::Unknown => "bytes",
        }
    }

    /// The header packets the stream opens with, the identification packet among them, as its
    /// identification packet `ident` says.
    pub fn header_packets(self, ident: &[u8]) -> u32 {
        match self {
            Mapping::Opus | Mapping::Skeleton => 2,
            Mapping::Vorbis | Mapping::Theora => 3,
            Mapping::Speex => {
                let extra =
                    ident.get(68..72).map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
                2 + extra.min(16)
            }
            Mapping::Flac => {
                1 + ident.get(7..9).map_or(0, |b| u32::from(u16::from_be_bytes([b[0], b[1]])))
            }
            Mapping::Unknown => 1,
        }
    }

    /// The Vorbis comment body of `packet` where it is this mapping's comment header, the bytes
    /// behind its prefix.
    pub fn comment_body(self, packet: &[u8]) -> Option<&[u8]> {
        match self {
            Mapping::Opus => packet.strip_prefix(b"OpusTags"),
            Mapping::Vorbis => packet.strip_prefix(b"\x03vorbis"),
            Mapping::Theora => packet.strip_prefix(b"\x81theora"),
            Mapping::Speex => Some(packet),
            Mapping::Flac => packet.get(4..).filter(|_| packet[0] & 0x7F == 4),
            Mapping::Skeleton | Mapping::Unknown => None,
        }
    }
}

/// The samples one Opus packet decodes to at 48 kHz, from its TOC byte and frame count (RFC 6716
/// section 3.1).
pub fn opus_packet_samples(packet: &[u8]) -> Option<u32> {
    let toc = *packet.first()?;
    let config = toc >> 3;
    // Table 2 of RFC 6716, frame sizes in 48 kHz samples.
    let frame = match config {
        0..=11 => [480, 960, 1920, 2880][usize::from(config & 3)],
        12..=15 => [480, 960][usize::from(config & 1)],
        _ => [120, 240, 480, 960][usize::from(config & 3)],
    };
    let frames = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => u32::from(*packet.get(1)? & 0x3F),
    };
    // A packet holds at most 120 ms (RFC 6716 section 3.2.5).
    let samples = frame * frames;
    (frames > 0 && samples <= 5760).then_some(samples)
}

/// The samples of one FLAC frame from its header (RFC 9639 section 9.1), the block size code in the
/// high nibble of byte 2, the uncommon sizes behind the coded number.
pub fn flac_frame_samples(frame: &[u8]) -> Option<u32> {
    if frame.len() < 5 || frame[0] != 0xFF || frame[1] & 0xFE != 0xF8 {
        return None;
    }
    let code = frame[2] >> 4;
    // The coded frame or sample number is UTF-8 shaped, its length in the leading ones.
    let lead = frame[4].leading_ones() as usize;
    let coded = match lead {
        0 => 1,
        2..=7 => lead,
        _ => return None,
    };
    let at = 4 + coded;
    match code {
        1 => Some(192),
        2..=5 => Some(576 << (code - 2)),
        6 => frame.get(at).map(|b| u32::from(*b) + 1),
        7 => frame.get(at..at + 2).map(|b| u32::from(u16::from_be_bytes([b[0], b[1]])) + 1),
        8..=15 => Some(256 << (code - 8)),
        _ => None,
    }
}

/// The coded number of a FLAC frame (RFC 9639 section 9.1.5) and how far on the next one's is
/// behind `samples`, a frame where the block size is fixed, its samples where it varies.
pub fn flac_frame_number(frame: &[u8], samples: u32) -> Option<(u64, u64)> {
    let lead = *frame.get(4)?;
    let coded = lead.leading_ones() as usize;
    let number = match coded {
        0 => u64::from(lead),
        2..=7 => {
            let rest = frame.get(5..4 + coded)?;
            let top = u64::from(lead & (0x7F >> coded));
            rest.iter().fold(top, |number, byte| number << 6 | u64::from(byte & 0x3F))
        }
        _ => return None,
    };
    Some((number, if frame[1] & 1 == 0 { 1 } else { u64::from(samples) }))
}

/// A setup header whose modes have the block flags `longs`, behind `lead` bits of codebooks.
#[cfg(test)]
#[allow(clippy::disallowed_methods)]
pub(crate) fn vorbis_setup(longs: &[bool], lead: usize) -> Vec<u8> {
    let mut bits: Vec<bool> = (0..lead).map(|bit| bit % 3 == 0).collect();
    let mut put = |value: usize, count: usize| {
        bits.extend((0..count).map(|bit| value >> bit & 1 == 1));
    };
    put(longs.len() - 1, 6);
    for long in longs {
        put(usize::from(*long), 1);
        put(0, 32);
        put(0, 8);
    }
    put(1, 1);
    let mut packet = b"\x05vorbis".to_vec();
    for byte in bits.chunks(8) {
        packet.push(byte.iter().enumerate().fold(0, |sum, (at, bit)| sum | u8::from(*bit) << at));
    }
    packet
}

#[cfg(test)]
// Tests build header fixtures.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    #[test]
    fn emits_names_every_stream_family() {
        // Exhaustive, so a new mapping does not build until it is placed here.
        let next = |m| match m {
            Mapping::Opus => Some(Mapping::Flac),
            Mapping::Flac => Some(Mapping::Vorbis),
            Mapping::Vorbis => Some(Mapping::Speex),
            Mapping::Speex => Some(Mapping::Theora),
            Mapping::Theora => Some(Mapping::Skeleton),
            Mapping::Skeleton => Some(Mapping::Unknown),
            Mapping::Unknown => None,
        };
        for m in std::iter::successors(Some(Mapping::Opus), |&m| next(m)) {
            let family = m.family();
            let skipped = m == Mapping::Skeleton || family == "bytes";
            assert_eq!(EMITS.contains(&family), !skipped, "{family}");
        }
    }

    fn opus_head(version: u8, channels: u8, pre_skip: u16, rate: u32) -> Vec<u8> {
        let mut p = b"OpusHead".to_vec();
        p.push(version);
        p.push(channels);
        p.extend_from_slice(&pre_skip.to_le_bytes());
        p.extend_from_slice(&rate.to_le_bytes());
        p.extend_from_slice(&0i16.to_le_bytes()); // output gain
        p.push(0); // channel mapping family
        p
    }

    fn vorbis_ident(version: u32, channels: u8, rate: u32) -> Vec<u8> {
        let mut p = b"\x01vorbis".to_vec();
        p.extend_from_slice(&version.to_le_bytes());
        p.push(channels);
        p.extend_from_slice(&rate.to_le_bytes());
        p.extend_from_slice(&0u32.to_le_bytes()); // bitrate maximum
        p.extend_from_slice(&192_000u32.to_le_bytes()); // bitrate nominal
        p.extend_from_slice(&0u32.to_le_bytes()); // bitrate minimum
        p.push(0xB8); // blocksize_0 = 2^8, blocksize_1 = 2^11
        p.push(0x01); // framing flag
        p
    }

    fn speex_head(rate: i32, channels: i32, extra_headers: i32) -> Vec<u8> {
        let mut p = SPEEX_MAGIC.to_vec();
        let mut version = [0u8; 20];
        version[..5].copy_from_slice(b"1.2rc");
        p.extend_from_slice(&version);
        for f in [
            1,             // speex_version_id
            80,            // header_size
            rate,          // rate
            1,             // mode: wideband
            4,             // mode_bitstream_version
            channels,      // nb_channels
            27_800,        // bitrate
            320,           // frame_size
            0,             // vbr
            1,             // frames_per_packet
            extra_headers, // extra_headers
            0,             // reserved1
            0,             // reserved2
        ] {
            p.extend_from_slice(&f.to_le_bytes());
        }
        p
    }

    #[test]
    fn identifies_every_mapping() {
        assert_eq!(Mapping::identify(&opus_head(1, 2, 312, 48_000)), Mapping::Opus);
        assert_eq!(Mapping::identify(&vorbis_ident(0, 2, 44_100)), Mapping::Vorbis);
        assert_eq!(Mapping::identify(&speex_head(16_000, 1, 0)), Mapping::Speex);
        assert_eq!(Mapping::identify(b"\x7FFLAC\x01\x00\x00\x03fLaC"), Mapping::Flac);
        assert_eq!(Mapping::identify(b"\x80theora\x03\x02"), Mapping::Theora);
        assert_eq!(Mapping::identify(b"fishead\0\x03\0"), Mapping::Skeleton);
        assert_eq!(Mapping::identify(b"BBCD\0"), Mapping::Unknown);
        assert_eq!(Mapping::identify(b""), Mapping::Unknown);
        assert_eq!(Mapping::Flac.header_packets(b"\x7FFLAC\x01\x00\x00\x03fLaC"), 4);
        assert_eq!(Mapping::Speex.header_packets(&speex_head(16_000, 1, 2)), 4);
        assert_eq!(Mapping::Opus.header_packets(b"OpusHead"), 2);
        assert_eq!(Mapping::Flac.comment_body(b"\x84\0\0\x02ab"), Some(&b"ab"[..]));
        assert_eq!(Mapping::Flac.comment_body(b"\x81\0\0\x02ab"), None);
        assert_eq!(Mapping::Opus.comment_body(b"OpusTagsxy"), Some(&b"xy"[..]));
    }

    #[test]
    fn opus_packet_durations() {
        assert_eq!(opus_packet_samples(&[31 << 3]), Some(960));
        assert_eq!(opus_packet_samples(&[(31 << 3) | 1]), Some(1920));
        assert_eq!(opus_packet_samples(&[(31 << 3) | 3, 3]), Some(2880));
        assert_eq!(opus_packet_samples(&[0]), Some(480));
        assert_eq!(opus_packet_samples(&[13 << 3]), Some(960));
        assert_eq!(opus_packet_samples(&[16 << 3]), Some(120));
        assert_eq!(opus_packet_samples(&[]), None);
        assert_eq!(opus_packet_samples(&[(31 << 3) | 3]), None);
        assert_eq!(opus_packet_samples(&[(31 << 3) | 3, 0]), None);
        assert_eq!(opus_packet_samples(&[(31 << 3) | 3, 7]), None);
    }

    #[test]
    fn flac_frame_durations() {
        assert_eq!(flac_frame_samples(&[0xFF, 0xF8, 0xC9, 0x18, 0x00, 0x00]), Some(4096));
        assert_eq!(
            flac_frame_samples(&[0xFF, 0xF9, 0x79, 0x18, 0xC2, 0x80, 0x01, 0x1F]),
            Some(288)
        );
        assert_eq!(flac_frame_samples(&[0xFF, 0xF8, 0x69, 0x18, 0x05, 0x0F]), Some(16));
        assert_eq!(flac_frame_samples(&[0xFF, 0xF8, 0x19, 0x18, 0x00]), Some(192));
        assert_eq!(flac_frame_samples(b"fLaC\0\0\0"), None);
        assert_eq!(flac_frame_samples(&[0xFF, 0xF8, 0x09, 0x18, 0x00]), None);
    }

    #[test]
    fn parses_speex_head() {
        let head = parse_speex_head(&speex_head(16_000, 1, 0)).expect("valid Speex header");
        assert_eq!(head, SpeexHead { sample_rate: 16_000, channels: 1 });
        assert_eq!(speex_head(16_000, 1, 0).len(), SPEEX_HEAD_LEN, "Table 7.1 is 80 octets");
        assert_eq!(
            parse_speex_head(&speex_head(8_000, 2, 3)),
            Some(SpeexHead { sample_rate: 8_000, channels: 2 })
        );
        let mut real = SPEEX_MAGIC.to_vec();
        real.extend_from_slice(b"speex-1.2rc1\0\0\0\0\0\0\0\0");
        real.extend_from_slice(&1i32.to_le_bytes());
        real.extend_from_slice(&80i32.to_le_bytes());
        real.extend_from_slice(&16_000i32.to_le_bytes());
        real.extend_from_slice(&[0u8; 44]);
        real[SPEEX_CHANNELS_AT..SPEEX_CHANNELS_AT + 4].copy_from_slice(&1i32.to_le_bytes());
        assert_eq!(parse_speex_head(&real), Some(SpeexHead { sample_rate: 16_000, channels: 1 }));
    }

    #[test]
    fn a_speex_packet_holds_frames_per_packet_frames() {
        let mut head = speex_head(16_000, 1, 0);
        assert_eq!(speex_packet_samples(&head), Some(320));
        head[SPEEX_FRAMES_PER_PACKET_AT] = 3;
        assert_eq!(speex_packet_samples(&head), Some(960));
        for bad in [0i32, -1] {
            head[SPEEX_FRAME_SIZE_AT..SPEEX_FRAME_SIZE_AT + 4].copy_from_slice(&bad.to_le_bytes());
            assert_eq!(speex_packet_samples(&head), None, "frame size {bad}");
        }
        assert_eq!(speex_packet_samples(b"OpusHead\x01\x02"), None);
    }

    #[test]
    fn rejects_bad_speex_head() {
        assert!(parse_speex_head(&speex_head(0, 1, 0)).is_none()); // zero rate
        assert!(parse_speex_head(&speex_head(16_000, 0, 0)).is_none()); // zero channels
        assert!(parse_speex_head(&speex_head(16_000, -2, 0)).is_none());
        assert!(parse_speex_head(&speex_head(16_000, 4096, 0)).is_none());
        assert!(parse_speex_head(&speex_head(-8_000, 1, 0)).is_none());
        let mut wrong = speex_head(16_000, 1, 0);
        wrong[7] = b'!';
        assert!(parse_speex_head(&wrong).is_none());
        assert!(parse_speex_head(b"OpusHead\x01\x02").is_none());
        let full = speex_head(16_000, 2, 0);
        for n in 0..full.len() {
            assert!(parse_speex_head(&full[..n]).is_none(), "truncated to {n} must not parse");
        }
    }

    /// 160x120 coded as 160x128 at 15/1, KFGSHIFT 6, as libtheora 1.1 writes it.
    fn theora_ident(minor: u8, rev: u8) -> Vec<u8> {
        let mut h = b"\x80theora".to_vec();
        h.extend_from_slice(&[3, minor, rev, 0, 10, 0, 8, 0, 0, 160, 0, 0, 120, 0, 0]);
        h.extend_from_slice(&15u32.to_be_bytes());
        h.extend_from_slice(&1u32.to_be_bytes());
        h.extend_from_slice(&[0, 0, 1, 0, 0, 1, 0, 0, 0, 0]);
        // QUAL 48 and the top two bits of KFGSHIFT, then its low three
        h.extend_from_slice(&[48 << 2, 6 << 5]);
        h
    }

    #[test]
    fn parses_theora_ident() {
        let id = parse_theora_ident(&theora_ident(2, 1)).expect("valid ident");
        let want =
            TheoraIdent { width: 160, height: 120, fps_num: 15, fps_den: 1, shift: 6, lag: 0 };
        assert_eq!(id, want);
        assert_eq!(parse_theora_ident(&theora_ident(2, 0)).map(|i| i.lag), Some(1));
        assert_eq!(parse_theora_ident(&theora_ident(1, 9)).map(|i| i.lag), Some(1));
        assert!(parse_theora_ident(&theora_ident(3, 0)).is_none(), "a later minor version");
        let full = theora_ident(2, 1);
        for n in 0..full.len() {
            assert!(parse_theora_ident(&full[..n]).is_none(), "truncated to {n} must not parse");
        }
        for at in [22, 26] {
            let mut zero = full.clone();
            zero[at..at + 4].fill(0);
            assert!(parse_theora_ident(&zero).is_none(), "a zero frame rate term at {at}");
        }
    }

    #[test]
    fn a_theora_granule_names_its_frame_and_its_keyframe() {
        // the keyframe at count 13 and the 11 frames behind it, through count 24
        assert_eq!(theora_frames(13 << 6 | 11, 6, 0), 24);
        assert_eq!(theora_keyframe(13 << 6 | 11, 6, 0), Some(12), "12 frames before it");
        assert_eq!(theora_frames(25 << 6, 6, 0), 25, "a keyframe's own page");
        assert_eq!(theora_keyframe(25 << 6, 6, 0), Some(24));
        // a 3.2.0 granule counts from frame 0, keyframe index 12 is the 13th frame
        assert_eq!(theora_frames(12 << 6 | 11, 6, 1), 24);
        assert_eq!(theora_keyframe(12 << 6 | 11, 6, 1), Some(12));
        assert_eq!(theora_keyframe(0, 6, 0), None, "a header page");
        assert_eq!(theora_keyframe(0, 6, 1), Some(0), "the first frame of a 3.2.0 stream");
        assert_eq!(theora_frames(7, 0, 0), 7, "no shift, every frame a keyframe");
        assert_eq!(theora_frames(u64::MAX, 0, 1), u64::MAX, "saturates");
    }

    #[test]
    fn parses_opus_head() {
        let head = parse_opus_head(&opus_head(1, 2, 312, 44_100)).expect("valid OpusHead");
        assert_eq!(head, OpusHead { channels: 2, pre_skip: 312, input_sample_rate: 44_100 });
        assert!(parse_opus_head(&opus_head(0, 1, 0, 0)).is_some());
        assert!(parse_opus_head(&opus_head(0x0F, 1, 0, 0)).is_some());
    }

    #[test]
    fn rejects_bad_opus_head() {
        assert!(parse_opus_head(&opus_head(0x10, 2, 0, 48_000)).is_none()); // major version 1
        assert!(parse_opus_head(&opus_head(1, 0, 0, 48_000)).is_none()); // zero channels
        assert!(parse_opus_head(b"OpusTags\x01\x02").is_none()); // wrong magic
        assert!(parse_opus_head(b"").is_none());
        let full = opus_head(1, 2, 312, 48_000);
        for n in 0..full.len() {
            assert!(parse_opus_head(&full[..n]).is_none(), "truncated to {n} must not parse");
        }
    }

    #[test]
    fn parses_vorbis_ident() {
        let id = parse_vorbis_ident(&vorbis_ident(0, 2, 44_100)).expect("valid ident");
        assert_eq!(id, VorbisIdent { channels: 2, sample_rate: 44_100 });
        const PAYLOAD: [u8; 30] = [
            0x01, 0x76, 0x6f, 0x72, 0x62, 0x69, 0x73, 0x00, 0x00, 0x00, 0x00, 0x02, 0x44, 0xac,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, 0xb5, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
            0xb8, 0x01,
        ];
        assert_eq!(
            parse_vorbis_ident(&PAYLOAD),
            Some(VorbisIdent { channels: 2, sample_rate: 44_100 })
        );
    }

    #[test]
    fn a_flac_frame_states_its_number() {
        let fixed = |number: &[u8]| [&[0xFF, 0xF8, 0xC9, 0x18], number, &[0; 4]].concat();
        assert_eq!(flac_frame_number(&fixed(&[0x7F]), 4096), Some((127, 1)));
        assert_eq!(flac_frame_number(&fixed(&[0xC2, 0x80]), 4096), Some((128, 1)));
        let long = [0xFE, 0xAF, 0x9F, 0xB5, 0xA3, 0xB8, 0x80];
        assert_eq!(flac_frame_number(&fixed(&long), 4096), Some((51_000_000_000, 1)));
        assert_eq!(flac_frame_number(&fixed(&[0x80]), 4096), None);
        assert_eq!(flac_frame_number(&[0xFF, 0xF8, 0xC9, 0x18, 0xC2], 4096), None, "cut short");
        assert_eq!(flac_frame_number(&[0xFF, 0xF9, 0xC9, 0x18, 9], 4096), Some((9, 4096)));
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_vorbis_packet_tells_its_block_size_by_its_mode() {
        let mut ident = vorbis_ident(0, 2, 44_100);
        ident[28] = 0xB8;
        let blocks = VorbisBlocks::of_ident(&ident).expect("ident");
        assert_eq!(blocks.block(&[0]), None, "no modes yet");
        for lead in 0..9 {
            let two = blocks.with_setup(&vorbis_setup(&[false, true], 50 + lead)).expect("setup");
            assert_eq!(
                [0b000, 0b010, 0b001].map(|b| two.block(&[b])),
                [Some(256), Some(2048), None]
            );
            let one = blocks.with_setup(&vorbis_setup(&[true], 50 + lead)).expect("setup");
            assert_eq!(one.block(&[0b10]), Some(2048), "one mode takes no bits");
            let five = [false, true, true, false, true];
            let five = blocks.with_setup(&vorbis_setup(&five, 50 + lead)).expect("setup");
            let got: Vec<_> = (0..5u8).map(|mode| five.block(&[mode << 1])).collect();
            assert_eq!(got, [256, 2048, 2048, 256, 2048].map(Some));
        }
        let all = blocks.with_setup(&vorbis_setup(&[true; 64], 80)).expect("setup");
        assert_eq!(all.block(&[63 << 1]), Some(2048));
        assert_eq!(blocks.block(&[]), None);
        ident[28] = 0x8B;
        assert_eq!(VorbisBlocks::of_ident(&ident), None, "the short block is the longer");
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_vorbis_setup_header_of_anything_is_read_to_an_end() {
        let mut ident = vorbis_ident(0, 2, 44_100);
        ident[28] = 0xB8;
        let blocks = VorbisBlocks::of_ident(&ident).expect("ident");
        let full = vorbis_setup(&[false, true], 90);
        for len in 0..full.len() {
            let _ = blocks.with_setup(&full[..len]);
        }
        for fill in [0u8, 1, 0x80, 0xFF] {
            for len in [0, 1, 5, 6, 7, 400, 4000] {
                let mut packet = b"\x05vorbis".to_vec();
                packet.resize(7 + len, fill);
                assert_eq!(blocks.with_setup(&packet), None, "{len} of {fill}");
            }
        }
        let mut zeros = b"\x05vorbis".to_vec();
        zeros.resize(4000, 0);
        zeros.push(1);
        assert!(blocks.with_setup(&zeros).is_some_and(|b| b.block(&[0]) == Some(256)));
    }

    #[test]
    fn rejects_bad_vorbis_ident() {
        assert!(parse_vorbis_ident(&vorbis_ident(1, 2, 44_100)).is_none()); // version != 0
        assert!(parse_vorbis_ident(&vorbis_ident(0, 0, 44_100)).is_none()); // zero channels
        assert!(parse_vorbis_ident(&vorbis_ident(0, 2, 0)).is_none()); // zero rate
        assert!(parse_vorbis_ident(b"\x03vorbis........................").is_none()); // comment hdr
        let full = vorbis_ident(0, 2, 48_000);
        for n in 0..full.len() {
            assert!(parse_vorbis_ident(&full[..n]).is_none(), "truncated to {n} must not parse");
        }
    }
}
