//! The ADTS frame header (ISO/IEC 14496-3 1.A.2.2, same layout as ISO/IEC 13818-7 6.2).

use crate::asc::{AAC_RATES, config_channels};

/// The longest frame its 13 bit length states.
pub const ADTS_FRAME_MAX: usize = (1 << 13) - 1;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Adts {
    /// The audio object type, the profile field plus one.
    pub object: u8,
    pub rate_index: u8,
    /// channelConfiguration, 0 when a program config element states the channels.
    pub channel_config: u8,
    pub frame_len: usize,
    pub header_len: usize,
    pub blocks: u8,
}

impl Adts {
    pub fn parse(data: &[u8]) -> Option<Adts> {
        let h = data.get(..7)?;
        if h[0] != 0xFF || h[1] & 0xF6 != 0xF0 {
            return None;
        }
        let rate_index = (h[2] >> 2) & 0x0F;
        let frame_len =
            (usize::from(h[3] & 0x03) << 11) | (usize::from(h[4]) << 3) | usize::from(h[5] >> 5);
        let header_len = if h[1] & 0x01 != 0 { 7 } else { 9 };
        if usize::from(rate_index) >= AAC_RATES.len() || frame_len < header_len {
            return None;
        }
        Some(Adts {
            object: (h[2] >> 6) + 1,
            rate_index,
            channel_config: ((h[2] & 0x01) << 2) | (h[3] >> 6),
            frame_len,
            header_len,
            blocks: (h[6] & 0x03) + 1,
        })
    }

    pub fn rate(&self) -> u32 {
        AAC_RATES[usize::from(self.rate_index)]
    }

    /// 0 where a program config element states them.
    pub fn channels(&self) -> u32 {
        config_channels(self.channel_config).unwrap_or(0)
    }

    pub fn samples(&self) -> u32 {
        u32::from(self.blocks) * 1024
    }

    /// ISO/IEC 14496-3 1.6.2.1, object type, rate index, channels, a zero GASpecificConfig.
    pub fn config(&self) -> [u8; 2] {
        [
            (self.object << 3) | (self.rate_index >> 1),
            ((self.rate_index & 1) << 7) | (self.channel_config << 3),
        ]
    }

    /// What every frame of one stream shares.
    pub fn key(&self) -> (u8, u8, u8) {
        (self.object, self.rate_index, self.channel_config)
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn an_adts_header_says_what_a_decoder_is_configured_by() {
        let frame = [0xFF, 0xF1, 0x50, 0x80, 0x01, 0x3F, 0xFC, 0xDE, 0xAD];
        let h = Adts::parse(&frame).expect("a header");
        assert_eq!((h.object, h.rate(), h.channels()), (2, 44_100, 2));
        assert_eq!((h.frame_len, h.header_len, h.blocks), (9, 7, 1));
        assert_eq!(h.config(), [0x12, 0x10]);
        assert_eq!(Adts::parse(&[0xFF, 0xFB, 0x50, 0x80, 0x01, 0x3F, 0xFC]), None);
        assert_eq!(Adts::parse(&frame[..6]), None);
    }

    #[test]
    fn channel_configuration_seven_is_eight_channels() {
        let header = |config: u8| [0xFF, 0xF1, 0x4C | config >> 2, config << 6, 0x2E, 0x7F, 0xFC];
        let channels = |config| Adts::parse(&header(config)).expect("a header").channels();
        assert_eq!([0, 1, 2, 6, 7].map(channels), [0, 1, 2, 6, 8]);
        let asc = Adts::parse(&header(7)).expect("a header").config();
        assert_eq!(crate::asc::parse(&asc).and_then(|a| a.channels()), Some(8));
    }

    #[test]
    fn a_length_short_of_the_header_is_refused() {
        assert_eq!(Adts::parse(&[0xFF, 0xF1, 0x4C, 0x80, 0x00, 0xDF, 0xFC]), None, "6 bytes");
        assert!(Adts::parse(&[0xFF, 0xF1, 0x4C, 0x80, 0x00, 0xFF, 0xFC]).is_some(), "7 bytes");
        assert_eq!(Adts::parse(&[0xFF, 0xF0, 0x4C, 0x80, 0x00, 0xFF, 0xFC]), None, "a CRC is 2");
        assert_eq!(Adts::parse(&[0xFF, 0xF1, 0x7C, 0x80, 0x2E, 0x7F, 0xFC]), None, "rate index 15");
    }
}
