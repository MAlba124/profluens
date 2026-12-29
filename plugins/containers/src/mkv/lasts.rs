//! How long a frame of sound lasts by its own bytes. A `DiscardPadding` is taken off that, the
//! durations and stamps of Matroska are rounded to its ticks.

use profluens_codec_parsers::bits::BitReader;
use profluens_codec_parsers::mpeg_audio::Header;
use profluens_codec_parsers::{ac3, asc, dts, flac};

use crate::mkv::codec;
use crate::ogg::ident::VorbisBlocks;

/// What tells the length of a track's frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lasts {
    /// Nothing here does, its padding is heard.
    Unknown,
    Opus,
    Mpeg,
    Ac3,
    Dts,
    Flac {
        rate: u32,
    },
    Fixed {
        samples: u32,
        rate: u32,
    },
    /// As `Fixed` but for a frame that states a count of its own, the last as a rule.
    Alac {
        samples: u32,
        rate: u32,
    },
    /// `before` is the block size of the frame before, 0 where it is not known.
    Vorbis {
        blocks: VorbisBlocks,
        before: u32,
    },
}

fn ns(samples: u32, rate: u32) -> Option<u64> {
    (rate > 0).then(|| u64::from(samples) * 1_000_000_000 / u64::from(rate))
}

impl Lasts {
    // Cold path, once per track.
    pub(crate) fn of(family: &str, codec_private: &[u8], rate: f64) -> Lasts {
        let found = match family {
            "opus" => Some(Lasts::Opus),
            "mp3" => Some(Lasts::Mpeg),
            "ac3" | "eac3" => Some(Lasts::Ac3),
            "aac" => asc::parse(codec_private).map(|asc| Lasts::Fixed {
                samples: if asc.short_frame { 960 } else { 1024 },
                rate: asc.rate,
            }),
            "dts" => Some(Lasts::Dts),
            "flac" => {
                flac::StreamInfo::of_head(codec_private).map(|info| Lasts::Flac { rate: info.rate })
            }
            // an access unit is 40 samples at 48 or 44.1 kHz and as long at their multiples
            "truehd" | "mlp" if rate >= 1.0 => {
                let of_cd = (rate as u32).is_multiple_of(44_100);
                Some(Lasts::Fixed { samples: 40, rate: if of_cd { 44_100 } else { 48_000 } })
            }
            "alac" => alac(codec_private),
            "vorbis" => vorbis(codec_private).map(|blocks| Lasts::Vorbis { blocks, before: 0 }),
            _ => None,
        };
        found.unwrap_or(Lasts::Unknown)
    }

    /// Takes a frame of the track. How long it lasts, asked with `padded` or where it costs
    /// nothing.
    #[inline]
    pub(crate) fn frame(&mut self, frame: &[u8], padded: bool) -> Option<u64> {
        match self {
            Lasts::Opus => codec::opus_ns(frame),
            // a quarter of the block before and a quarter of its own (Vorbis I 4.3.8)
            Lasts::Vorbis { blocks, before } => {
                let own = blocks.block(frame)?;
                let before = std::mem::replace(before, own);
                (padded && before > 0).then(|| ns(before / 4 + own / 4, blocks.sample_rate))?
            }
            _ if !padded => None,
            Lasts::Mpeg => {
                Header::parse(frame).and_then(|h| ns(h.samples_per_frame(), h.sample_rate_hz))
            }
            Lasts::Ac3 => ac3::samples(frame).and_then(|(samples, rate)| ns(samples, rate)),
            Lasts::Dts => dts::samples(frame).and_then(|(samples, rate)| ns(samples, rate)),
            Lasts::Flac { rate } => {
                flac::frame_samples(frame).and_then(|samples| ns(samples, *rate))
            }
            Lasts::Fixed { samples, rate } => ns(*samples, *rate),
            Lasts::Alac { samples, rate } => ns(alac_samples(frame).unwrap_or(*samples), *rate),
            Lasts::Unknown => None,
        }
    }
}

/// The frame length and rate of an ALACSpecificConfig, in its `alac` atom or bare.
fn alac(cookie: &[u8]) -> Option<Lasts> {
    let config = match cookie.get(4..8) {
        Some(b"alac") => cookie.get(12..)?,
        _ => cookie,
    };
    let word = |at: usize| Some(u32::from_be_bytes(config.get(at..at + 4)?.try_into().ok()?));
    Some(Lasts::Alac { samples: word(0)?, rate: word(20)? })
}

/// The numSamples of an ALAC frame that has its own, behind the element's tag and instance, 12
/// unused bits, partialFrame, bytesShifted and escapeFlag.
fn alac_samples(frame: &[u8]) -> Option<u32> {
    let mut bits = BitReader::new(frame);
    bits.u(3 + 4 + 12);
    let partial = bits.flag();
    bits.u(3);
    partial.then(|| bits.u(32)).filter(|_| !bits.overran())
}

/// The blocks of the three Xiph laced headers of a Vorbis CodecPrivate (RFC 9559 12.2, `A_VORBIS`).
fn vorbis(head: &[u8]) -> Option<VorbisBlocks> {
    let mut at = 1;
    let mut size = || {
        let mut size = 0usize;
        loop {
            let octet = *head.get(at)?;
            (at, size) = (at + 1, size + usize::from(octet));
            if octet != 255 {
                return Some(size);
            }
        }
    };
    let (ident, comment) = (size()?, size()?);
    let blocks = VorbisBlocks::of_ident(head.get(at..at.checked_add(ident)?)?)?;
    blocks.with_setup(head.get(at + ident + comment..)?)
}

#[cfg(test)]
// Tests build codec heads.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use crate::ogg::ident::vorbis_setup;

    #[test]
    fn a_frame_lasts_what_its_header_or_its_config_says() {
        // MPEG-1 layer III at 48 kHz, MPEG-2 at 24 kHz, both 24 ms
        for mp3 in [[0xFF, 0xFB, 0x94, 0], [0xFF, 0xF3, 0x84, 0]] {
            assert_eq!(Lasts::of("mp3", &[], 48e3).frame(&mp3, true), Some(24_000_000));
        }
        assert_eq!(Lasts::of("mp3", &[], 48e3).frame(&[0; 4], true), None, "no header");
        // LC at 48 kHz with frames of 1024 and of 960
        assert_eq!(Lasts::of("aac", &[0x11, 0x90], 48e3).frame(&[], true), Some(21_333_333));
        assert_eq!(Lasts::of("aac", &[0x11, 0x94], 48e3).frame(&[], true), Some(20_000_000));
        let ac3 = [0x0B, 0x77, 0, 0, 30, 8 << 3];
        assert_eq!(Lasts::of("ac3", &[], 48e3).frame(&ac3, true), Some(32_000_000));
        assert_eq!(Lasts::of("speex", &[], 48e3).frame(&ac3, true), None);
        let dts = [0x7F, 0xFE, 0x80, 0x01, 0xFC, 0x3C, 0x7D, 0xB2, 0x74, 0];
        assert_eq!(Lasts::of("dts", &[], 48e3).frame(&dts, true), Some(10_666_666));
        for (rate, unit) in
            [(48e3, 833_333), (192e3, 833_333), (44.1e3, 907_029), (88.2e3, 907_029)]
        {
            for family in ["truehd", "mlp"] {
                assert_eq!(Lasts::of(family, &[], rate).frame(&[], true), Some(unit), "{rate}");
            }
        }
        // read for a padded frame alone, an Opus one is always timed by its bytes
        assert_eq!(Lasts::of("ac3", &[], 48e3).frame(&ac3, false), None);
        assert_eq!(Lasts::of("opus", &[], 48e3).frame(&[0xF8], false), Some(20_000_000));
    }

    #[test]
    fn a_lossless_frame_lasts_the_samples_it_states() {
        // a block of 4096 at 48 kHz and one of 16 bits more less one
        let info = [16, 0, 16, 0, 0, 0, 0, 0, 0, 0, 0x0B, 0xB8, 0x02, 0xF0, 0, 0, 0, 0];
        let head = flac::codec_head(&[&info[..], &[0; 16]].concat().try_into().unwrap());
        let whole = [0xFF, 0xF8, 0xC0, 0x18, 0, 0, 0, 0];
        let last = [0xFF, 0xF8, 0x70, 0x18, 1, 0x01, 0xDF, 0];
        assert_eq!(Lasts::of("flac", &head, 48e3).frame(&whole, true), Some(85_333_333));
        assert_eq!(Lasts::of("flac", &head, 48e3).frame(&last, true), Some(10_000_000));
        assert_eq!(Lasts::of("flac", &[], 48e3).frame(&whole, true), None, "no STREAMINFO");
        let mut cookie = [0u8; 24];
        (cookie[2], cookie[22], cookie[23]) = (16, 0xBB, 0x80);
        let atom = [b"\0\0\0\x24alac\0\0\0\0", &cookie[..]].concat();
        // 480 samples of its own, partialFrame the 20th bit
        let own = [0x20, 0, 0x10, 0, 0, 0x03, 0xC0, 0];
        for config in [&cookie[..], &atom] {
            assert_eq!(
                Lasts::of("alac", config, 48e3).frame(&[0x20, 0, 0], true),
                Some(85_333_333)
            );
            assert_eq!(Lasts::of("alac", config, 48e3).frame(&own, true), Some(10_000_000));
        }
        assert_eq!(Lasts::of("alac", &cookie[..23], 48e3).frame(&own, true), None);
    }

    #[test]
    fn a_vorbis_frame_lasts_a_quarter_of_its_block_and_of_the_one_before() {
        let mut ident = b"\x01vorbis\0\0\0\0\x01\x80\xBB\0\0".to_vec();
        // blocks of 256 and 2048
        ident.extend_from_slice(&[[0; 6], [0; 6]].concat());
        ident.extend_from_slice(&[0xB8, 1]);
        let comment = vec![3; 300];
        let mut head = vec![2, ident.len() as u8, 255, 45];
        head.extend([&ident[..], &comment, &vorbis_setup(&[false, true], 90)].concat());
        let mut lasts = Lasts::of("vorbis", &head, 48e3);
        let (short, long) = ([0b00], [0b10]);
        assert_eq!(lasts.frame(&short, true), None, "nothing before it");
        assert_eq!(lasts.frame(&long, true), Some(12_000_000));
        assert_eq!(lasts.frame(&long, false), None);
        assert_eq!(lasts.frame(&short, true), Some(12_000_000));
        for len in 0..head.len() {
            let _ = Lasts::of("vorbis", &head[..len], 48e3);
        }
    }
}
