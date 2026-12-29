//! The CodecID a codec has of its own, for tracks that name it another way. Profiles behind a
//! CodecID, the `S_SSA` of old files, a WAVEFORMATEX (`A_MS/ACM`) and a BITMAPINFOHEADER
//! (`V_MS/VFW/FOURCC`) are all read here, so the rest sees one name and one kind of head.

#[cfg(feature = "mkv_demux")]
use std::borrow::Cow;

#[cfg(feature = "mkv_demux")]
use profluens_codec_parsers::asc::{self, AAC_RATES, config_channels};

#[cfg(feature = "mkv_demux")]
use crate::fourcc::{H264_TAGS, MPEG4_TAGS};
#[cfg(feature = "mkv_demux")]
use crate::mkv::codec::vfw_extradata;
#[cfg(feature = "mkv_demux")]
use crate::mkv::reader::Track;

/// CodecIDs with profiles behind a slash, one decoder takes them all (FFmpeg `matroskadec.c`
/// matches its table by prefix). BSID9 and BSID10 are AC-3 at a half and a quarter of the rate.
const PROFILED: [&str; 3] = ["A_AAC", "A_AC3", "A_DTS"];

/// The CodecID `codec_id` is another name of, itself for any other.
pub(crate) fn named(codec_id: &str) -> &str {
    match codec_id {
        "S_ASS" => return "S_TEXT/ASS",
        "S_SSA" => return "S_TEXT/SSA",
        "S_TEXT/ASCII" => return "S_TEXT/UTF8",
        _ => {}
    }
    let profile_of =
        |id: &&&str| codec_id.strip_prefix(**id).is_some_and(|rest| rest.starts_with('/'));
    PROFILED.iter().find(profile_of).map_or(codec_id, |id| *id)
}

/// `track` by the CodecID and head its codec has of its own, None where it has them already.
// Cold path, once per track.
#[cfg(feature = "mkv_demux")]
#[allow(clippy::disallowed_methods)]
pub(crate) fn settled(track: &Track) -> Option<Track> {
    // what a refused encoding covers, the head among it, is not to be read
    if track.coding.refused.is_some() {
        return None;
    }
    let with = |id: &str, head: Vec<u8>| {
        let (codec_id, codec_private) = (id.into(), head);
        Track { codec_id, codec_private, ..track.clone() }
    };
    match track.codec_id.as_str() {
        "V_MS/VFW/FOURCC" => {
            let id = vfw_id(&track.codec_private)?;
            let own = with(id, vfw_extradata(&track.codec_private).into());
            Some(Track { decode_timed: true, ..own })
        }
        "A_MS/ACM" => {
            let wave = Wave::parse(&track.codec_private)?;
            let (id, head) = wave.codec()?;
            let mut own = with(id, head.into_owned());
            if own.sampling_frequency <= 0.0 {
                own.sampling_frequency = f64::from(wave.rate);
            }
            // the samples of a block are laid out by the WAVEFORMATEX
            let pcm = id.starts_with("A_PCM");
            if wave.channels > 0 && (pcm || own.channels == 0) {
                own.channels = wave.channels.into();
            }
            if pcm || own.bit_depth == 0 {
                own.bit_depth = wave.bits.into();
            }
            if id == "A_AAC" && !wave.framed() {
                own.codec_private = aac_head(&own).unwrap_or(own.codec_private);
            }
            Some(own)
        }
        codec_id => {
            let id = named(codec_id);
            let head = if id == "A_AAC" { aac_head(track) } else { None };
            (id != codec_id || head.is_some())
                .then(|| with(id, head.unwrap_or_else(|| track.codec_private.clone())))
        }
    }
}

/// [`settled`], or the track as it is.
#[cfg(feature = "mkv_demux")]
pub(crate) fn own(track: &Track) -> Track {
    settled(track).unwrap_or_else(|| track.clone())
}

/// The AudioSpecificConfig of an AAC track whose CodecPrivate holds none, from the profile its
/// CodecID names and its rate and channels. None for a track that has one, or whose channels no
/// configuration names. A CodecID with no profile is LC.
// Cold path, once per track.
#[cfg(feature = "mkv_demux")]
#[allow(clippy::disallowed_methods)]
fn aac_head(track: &Track) -> Option<Vec<u8>> {
    if asc::parse(&track.codec_private).is_some() {
        return None;
    }
    let states = |profile: &str| track.codec_id.split('/').any(|part| part == profile);
    let object = match () {
        () if states("MAIN") => 1u8,
        () if states("SSR") => 3,
        () if states("LTP") => 4,
        () => 2,
    };
    let core = rate_index(track.sampling_frequency)?;
    let config = (1..=14).find(|&config| config_channels(config) == Some(track.channels))?;
    let mut head = vec![object << 3 | core >> 1, core << 7 | config << 3];
    if states("SBR") {
        // sync extension 0x2b7, object type 5 and sbrPresentFlag (ISO/IEC 14496-3 1.6.2.1)
        let stated = track.output_sampling_frequency;
        let out = if stated > 0.0 { stated } else { 2.0 * track.sampling_frequency };
        head.extend([0x56, 0xE5, 0x80 | rate_index(out)? << 3]);
    }
    Some(head)
}

/// The least rate of samplingFrequencyIndex 0 to 10, a lower one is 11 (ISO/IEC 14496-3 Table
/// 4.82).
#[cfg(feature = "mkv_demux")]
const LEAST_RATES: [u32; 11] =
    [92_017, 75_132, 55_426, 46_009, 37_566, 27_713, 23_004, 18_783, 13_856, 11_502, 9_391];

/// The samplingFrequencyIndex whose tables a stream of `rate` is coded by. The rate itself, index
/// 15 and 24 bits, is refused by libavcodec's decoder.
#[cfg(feature = "mkv_demux")]
fn rate_index(rate: f64) -> Option<u8> {
    if !(rate.is_finite() && rate > 0.0) {
        return None;
    }
    let hz = rate.round() as u32;
    let own = AAC_RATES.iter().position(|&own| own == hz);
    let by_range = || LEAST_RATES.iter().position(|&least| hz >= least);
    Some(own.or_else(by_range).unwrap_or(LEAST_RATES.len()) as u8)
}

/// FFmpeg `riff.c` `ff_codec_bmp_tags` of the MPEG-2 and MPEG-1 decoders, upper cased.
#[cfg(feature = "mkv_demux")]
#[rustfmt::skip]
const MPEG2_TAGS: [[u8; 4]; 16] = [
    *b"MPG2", *b"MPEG", *b"PIM2", *b"VCR2", [2, 0, 0, 16], *b"DVR ", *b"MMES", *b"LMP2", *b"SLIF",
    *b"EM2V", *b"M701", *b"M702", *b"M703", *b"M704", *b"M705", *b"MPGV",
];
#[cfg(feature = "mkv_demux")]
const MPEG1_TAGS: [[u8; 4]; 5] = [*b"MPG1", *b"PIM1", [1, 0, 0, 16], *b"BW10", *b"XMPG"];
#[cfg(feature = "mkv_demux")]
// HVC1 and HEV1 by FFmpeg's fallback to the QuickTime tags, the others are not in its tables
const HEVC_TAGS: [[u8; 4]; 5] = [*b"HEVC", *b"H265", *b"X265", *b"HVC1", *b"HEV1"];

/// The CodecID of the codec a BITMAPINFOHEADER's `biCompression` at offset 16 names.
#[cfg(feature = "mkv_demux")]
pub(crate) fn vfw_id(bitmapinfoheader: &[u8]) -> Option<&'static str> {
    let tag =
        bitmapinfoheader.get(16..)?.first_chunk::<4>()?.map(|octet| octet.to_ascii_uppercase());
    match &tag {
        b"VP80" => Some("V_VP8"),
        b"VP90" => Some("V_VP9"),
        b"AV01" => Some("V_AV1"),
        _ if MPEG4_TAGS.contains(&tag) => Some("V_MPEG4/ISO/ASP"),
        _ if H264_TAGS.contains(&tag) => Some("V_MPEG4/ISO/AVC"),
        _ if HEVC_TAGS.contains(&tag) => Some("V_MPEGH/ISO/HEVC"),
        _ if MPEG2_TAGS.contains(&tag) => Some("V_MPEG2"),
        _ if MPEG1_TAGS.contains(&tag) => Some("V_MPEG1"),
        _ => None,
    }
}

#[cfg(feature = "mkv_demux")]
const EXTENSIBLE: u16 = 0xFFFE;
/// AAC of ADTS frames, and of the payload a HEAACWAVEINFO names.
#[cfg(feature = "mkv_demux")]
const ADTS_AAC: u16 = 0x1600;
#[cfg(feature = "mkv_demux")]
const HEAAC: u16 = 0x1610;

/// Bytes 2 to 15 of the GUID that carries a wave tag in its first two.
#[cfg(feature = "mkv_demux")]
const TAG_GUID: [u8; 14] = [0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xAA, 0, 0x38, 0x9B, 0x71];
/// FFmpeg `riff.c` `ff_codec_wav_guids`.
#[cfg(feature = "mkv_demux")]
#[rustfmt::skip]
const GUIDS: [([u8; 16], &str); 3] = [
    ([0x2C, 0x80, 0x6D, 0xE0, 0x46, 0xDB, 0xCF, 0x11, 0xB4, 0xD1, 0, 0x80, 0x5F, 0x6C, 0xBB, 0xEA], "A_AC3"),
    ([0xAF, 0x87, 0xFB, 0xA7, 0x02, 0x2D, 0xFB, 0x42, 0xA4, 0xD4, 0x05, 0xCD, 0x93, 0x84, 0x3B, 0xDD], "A_EAC3"),
    ([0x2B, 0x80, 0x6D, 0xE0, 0x46, 0xDB, 0xCF, 0x11, 0xB4, 0xD1, 0, 0x80, 0x5F, 0x6C, 0xBB, 0xEA], "A_MPEG/L2"),
];

/// A WAVEFORMATEX, or the WAVEFORMAT of 14 octets and the PCMWAVEFORMAT of 16 it grew from.
#[cfg(feature = "mkv_demux")]
struct Wave<'a> {
    codec: Coded,
    channels: u16,
    rate: u32,
    bits: u16,
    /// The `cbSize` octets behind it, those that are there, less what an extensible one takes.
    extra: &'a [u8],
}

/// What names the codec, a wave tag of its own or in a GUID, or a GUID of `GUIDS`.
#[cfg(feature = "mkv_demux")]
#[derive(Clone, Copy)]
enum Coded {
    Tag(u16),
    Id(&'static str),
}

#[cfg(feature = "mkv_demux")]
impl<'a> Wave<'a> {
    fn parse(private: &'a [u8]) -> Option<Wave<'a>> {
        let word =
            |at: usize| private.get(at..at + 2).map(|two| u16::from_le_bytes([two[0], two[1]]));
        let (tag, channels) = (word(0)?, word(2)?);
        let rate = u32::from(word(4)?) | u32::from(word(6)?) << 16;
        // nAvgBytesPerSec and nBlockAlign follow, a header cut in them is none
        word(12)?;
        let behind = private.get(18..).unwrap_or_default();
        let mut extra = &behind[..usize::from(word(16).unwrap_or(0)).min(behind.len())];
        let mut codec = Coded::Tag(tag);
        if tag == EXTENSIBLE {
            // wValidBitsPerSample and dwChannelMask, then the GUID
            let (guid, rest) = extra.get(6..)?.split_first_chunk::<16>()?;
            extra = rest;
            codec = match guid[2..] == TAG_GUID {
                true => Coded::Tag(u16::from_le_bytes([guid[0], guid[1]])),
                false => Coded::Id(GUIDS.iter().find(|known| known.0 == *guid)?.1),
            };
        }
        Some(Wave { codec, channels, rate, bits: word(14).unwrap_or(8), extra })
    }

    /// The CodecID of the codec it names and the head that goes with it, FFmpeg `riff.c`
    /// `ff_codec_wav_tags`.
    fn codec(&self) -> Option<(&'static str, Cow<'a, [u8]>)> {
        let tag = match self.codec {
            Coded::Tag(tag) => tag,
            Coded::Id(id) => return Some((id, Cow::default())),
        };
        let id = match tag {
            0x0001 => "A_PCM/INT/LIT",
            0x0003 => "A_PCM/FLOAT/IEEE",
            0x0050 => "A_MPEG/L2",
            0x0055 => "A_MPEG/L3",
            0x2000 => "A_AC3",
            0x2001 => "A_DTS",
            0x00FF | 0x706D | 0x4143 | 0xA106 => return Some(("A_AAC", self.extra.into())),
            ADTS_AAC => "A_AAC",
            HEAAC => return heaac(self.extra),
            0x566F => return Some(("A_VORBIS", self.extra.into())),
            0xF1AC => return Some(("A_FLAC", flac_head(self.extra))),
            _ => return None,
        };
        Some((id, Cow::default()))
    }

    /// Whether its AAC comes in frames that state their own configuration.
    fn framed(&self) -> bool {
        match self.codec {
            Coded::Tag(ADTS_AAC) => true,
            Coded::Tag(HEAAC) => self.extra.first() == Some(&1),
            _ => false,
        }
    }
}

/// HEAACWAVEINFO, `wPayloadType` 0 for raw frames, 1 for ADTS, 2 and 3 for ADIF and LOAS, which no
/// decoder here is told, then the AudioSpecificConfig behind 12 octets.
#[cfg(feature = "mkv_demux")]
fn heaac(extra: &[u8]) -> Option<(&'static str, Cow<'_, [u8]>)> {
    match extra {
        [1, 0, ..] => Some(("A_AAC", Cow::default())),
        [0, 0, ..] | [] => Some(("A_AAC", extra.get(12..).unwrap_or_default().into())),
        _ => None,
    }
}

/// `A_FLAC` holds the stream's own head, a wave tag the STREAMINFO alone (RFC 9639 section 8).
// Cold path, once per track.
#[cfg(feature = "mkv_demux")]
#[allow(clippy::disallowed_methods)]
fn flac_head(extra: &[u8]) -> Cow<'_, [u8]> {
    const STREAMINFO: usize = 34;
    match extra.get(..STREAMINFO) {
        Some(info) if !extra.starts_with(b"fLaC") => [b"fLaC\x80\0\0\x22", info].concat().into(),
        _ => extra.into(),
    }
}

#[cfg(all(test, feature = "mkv_demux", feature = "mkv_mux"))]
mod tests;
