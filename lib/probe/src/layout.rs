//! The speakers an audio track's head states, as a WAVE `dwChannelMask`.

use profluens_audio::layout::{
    BC, BL, BR, FC, FL, FLC, FR, FRC, LFE, SL, SR, STEREO, TFL, TFR, default_layout,
};
use profluens_containers::ogg::flac_channel_mask;

/// The layout of a `family` track of `channels` whose codec head is `head`, 0 when the head
/// states none or one of another count. Vorbis and FLAC fix the order of each count (Vorbis I
/// 4.3.9, RFC 9639 9.1.3), a FLAC comment states another ([`of_comment`]), Opus by its mapping
/// family (RFC 7845 5.1.1.2), AAC by the AudioSpecificConfig's channelConfiguration (ISO/IEC
/// 14496-3 1.6.3.4), MPEG audio is mono or stereo. AC-3, DTS and TrueHD state theirs in the frames,
/// not the head.
pub(crate) fn of(family: &str, head: &[u8], channels: u32) -> u64 {
    let said = match family {
        "flac" => flac(head).unwrap_or(default_layout(channels)),
        "vorbis" | "flac/ogg" => default_layout(channels),
        "opus" => opus(head),
        "aac" => {
            profluens_codec_parsers::asc::parse(head).map_or(0, |a| match a.ps && a.config == 1 {
                true => STEREO,
                false => aac(a.config),
            })
        }
        "mp3" if channels <= 2 => default_layout(channels),
        _ => 0,
    };
    if said.count_ones() == channels { said } else { 0 }
}

/// The layout the comment of a FLAC track of `channels` states, `None` when it states none, 0 for
/// one of another count, whose channels are not all at speakers.
pub(crate) fn of_comment(comment: &[u8], channels: u32) -> Option<u64> {
    let mask = flac_channel_mask(comment)?;
    Some(if mask.count_ones() == channels { mask } else { 0 })
}

/// The channel mask in the comment block of a native FLAC head (RFC 9639 8.1).
fn flac(head: &[u8]) -> Option<u64> {
    let mut blocks = head.strip_prefix(b"fLaC")?;
    while let Some((&[kind, high, mid, low], rest)) = blocks.split_first_chunk() {
        let (body, next) =
            rest.split_at_checked(u32::from_be_bytes([0, high, mid, low]) as usize)?;
        if kind & 0x7F == 4 {
            return flac_channel_mask(body);
        }
        blocks = next;
    }
    None
}

/// An OpusHead's mapping family 0 is mono or stereo, 1 the Vorbis order, others unpositioned.
fn opus(head: &[u8]) -> u64 {
    let Some(h) = head.strip_prefix(b"OpusHead").and_then(|h| h.get(..11)) else { return 0 };
    match (h[10], u32::from(h[1])) {
        (0, n @ (1 | 2)) | (1, n) => default_layout(n),
        _ => 0,
    }
}

/// The speakers of a channelConfiguration, as FFmpeg's AAC decoder lays them out. 0, a program
/// config element, and 13, 22.2, state none here.
fn aac(config: u8) -> u64 {
    let back = FL | FR | FC | LFE | BL | BR;
    match config {
        1 => FC,
        2 => STEREO,
        3 => FL | FR | FC,
        4 => FL | FR | FC | BC,
        5 => FL | FR | FC | BL | BR,
        6 => back,
        7 => back | FLC | FRC,
        11 => back | BC,
        12 => back | SL | SR,
        14 => back | TFL | TFR,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opus_head(channels: u8, family: u8) -> [u8; 19] {
        let mut h = [0u8; 19];
        h[..8].copy_from_slice(b"OpusHead");
        (h[8], h[9], h[18]) = (1, channels, family);
        h
    }

    #[test]
    fn an_opus_head_states_its_mapping_familys_layout() {
        assert_eq!(of("opus", &opus_head(2, 0), 2), STEREO);
        assert_eq!(of("opus", &opus_head(1, 0), 1), FC);
        assert_eq!(of("opus", &opus_head(6, 1), 6), FL | FR | FC | LFE | BL | BR);
        assert_eq!(of("opus", &opus_head(8, 1), 8), default_layout(8));
        assert_eq!(of("opus", &opus_head(4, 255), 4), 0, "unpositioned");
        assert_eq!(of("opus", &opus_head(6, 1), 2), 0, "another count");
        assert_eq!(of("opus", b"OpusHea", 2), 0, "cut");
    }

    #[test]
    fn an_audio_specific_config_states_its_channel_configuration() {
        // AAC LC, 48 kHz, 2 channels
        assert_eq!(of("aac", &[0x11, 0x90], 2), STEREO);
        // AAC LC, 48 kHz, 6 channels
        assert_eq!(of("aac", &[0x11, 0xB0], 6), FL | FR | FC | LFE | BL | BR);
        // object type 31 escapes to 32 + 6 bits, frequency index 15 to 24 bits, config 1
        let esc = [0xF8, 0x1F, 0xFF, 0xFF, 0xFE, 0x20];
        assert_eq!(of("aac", &esc, 1), FC);
        // a program config element states the speakers elsewhere
        assert_eq!(of("aac", &[0x11, 0x80], 2), 0);
        // HE-AAC v2 says mono, its parametric stereo decodes to two
        assert_eq!(of("aac", &[0x11, 0x88], 2), 0);
        assert_eq!(of("aac", &[0xEB, 0x09, 0x88, 0x00], 2), STEREO, "signalled stereo");
        assert_eq!(of("aac", &[0x11], 2), 0, "cut");
        assert_eq!(aac(7), FL | FR | FC | LFE | BL | BR | FLC | FRC);
        assert_eq!(aac(12), FL | FR | FC | LFE | BL | BR | SL | SR);
        assert_eq!(aac(13), 0, "22.2");
        for c in [1, 2, 3, 4, 5, 6, 7, 11, 12, 14] {
            let n = [0, 1, 2, 3, 4, 5, 6, 8, 0, 0, 0, 7, 8, 0, 8][c as usize];
            assert_eq!(aac(c).count_ones(), n, "config {c}");
        }
    }

    /// A native FLAC head, a STREAMINFO and a comment block of `entries`.
    #[allow(clippy::disallowed_methods)]
    fn flac_head(entries: &[&[u8]]) -> Vec<u8> {
        let mut comment = 0u32.to_le_bytes().to_vec();
        comment.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        for entry in entries {
            comment.extend_from_slice(&(entry.len() as u32).to_le_bytes());
            comment.extend_from_slice(entry);
        }
        let mut head = b"fLaC\0\0\0\x22".to_vec();
        head.extend_from_slice(&[0; 34]);
        head.extend_from_slice(&[0x84, 0, 0, comment.len() as u8]);
        head.extend_from_slice(&comment);
        head
    }

    #[test]
    fn a_flac_heads_comment_states_other_speakers() {
        let stated =
            |entry: &[u8], channels| of("flac", &flac_head(&[b"TITLE=x", entry]), channels);
        // the examples of RFC 9639 8.6.2
        assert_eq!(stated(b"WAVEFORMATEXTENSIBLE_CHANNEL_MASK=0x8", 1), LFE);
        assert_eq!(stated(b"WAVEFORMATEXTENSIBLE_CHANNEL_MASK=0x5003", 4), FL | FR | TFL | TFR);
        assert_eq!(stated(b"WAVEFORMATEXTENSIBLE_CHANNEL_MASK=0x12104", 4), 0x12104);
        assert_eq!(stated(b"waveformatextensible_channel_mask=0X0000060F", 6), 0x60F);
        assert_eq!(stated(b"WAVEFORMATEXTENSIBLE_CHANNEL_MASK=0x0", 4), 0, "no speakers");
        assert_eq!(stated(b"WAVEFORMATEXTENSIBLE_CHANNEL_MASK=0x3", 4), 0, "two of four");
        for wrong in [&b"0x40003"[..], b"0x", b"", b"3", b"0xg", b"0x+3", b"0x10000000000000003"] {
            let entry = [b"WAVEFORMATEXTENSIBLE_CHANNEL_MASK=", wrong].concat();
            assert_eq!(stated(&entry, 2), STEREO, "{}", wrong.escape_ascii());
        }
        let head = flac_head(&[b"WAVEFORMATEXTENSIBLE_CHANNEL_MASK=0x8"]);
        for cut in 0..head.len() {
            assert_eq!(of("flac", &head[..cut], 1), FC, "cut at {cut}");
        }
    }

    #[test]
    fn vorbis_flac_and_mpeg_audio_take_the_order_of_their_count() {
        assert_eq!(of("vorbis", &[], 6), FL | FR | FC | LFE | BL | BR);
        assert_eq!(of("flac", &[], 2), STEREO);
        assert_eq!(of("flac/ogg", &[], 1), FC);
        assert_eq!(of("flac", &[], 9), 0, "unpositioned");
        assert_eq!(of("mp3", &[], 1), FC);
        assert_eq!(of("mp3", &[], 3), 0);
        assert_eq!(of("ac3", &[], 6), 0, "in the frames");
    }
}
