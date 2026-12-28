use super::*;

/// Opus and Vorbis channel counts match their identification headers, and invalid or short headers
/// yield zero.
#[kani::proof]
fn opus_and_vorbis_channels_match_identification_headers() {
    let opus_version: u8 = kani::any();
    let opus_channels: u8 = kani::any();
    let mut opus = [0u8; 19];
    opus[..8].copy_from_slice(b"OpusHead");
    opus[8] = opus_version;
    opus[9] = opus_channels;
    let opus_got = channels_of(Mapping::Opus, &opus);
    if (opus_version >> 4) == 0 && opus_channels != 0 {
        assert_eq!(opus_got, u16::from(opus_channels));
    } else {
        assert_eq!(opus_got, 0);
    }
    assert_eq!(channels_of(Mapping::Opus, &opus[..18]), 0);

    let vorbis_version: u32 = kani::any();
    let vorbis_channels: u8 = kani::any();
    let vorbis_rate: u32 = kani::any();
    let mut vorbis = [0u8; 30];
    vorbis[..7].copy_from_slice(b"\x01vorbis");
    vorbis[7..11].copy_from_slice(&vorbis_version.to_le_bytes());
    vorbis[11] = vorbis_channels;
    vorbis[12..16].copy_from_slice(&vorbis_rate.to_le_bytes());
    vorbis[28] = 0x66;
    let vorbis_got = channels_of(Mapping::Vorbis, &vorbis);
    if vorbis_version == 0 && vorbis_channels != 0 && vorbis_rate != 0 {
        assert_eq!(vorbis_got, u16::from(vorbis_channels));
    } else {
        assert_eq!(vorbis_got, 0);
    }
    assert_eq!(channels_of(Mapping::Vorbis, &vorbis[..29]), 0);
}

/// FLAC STREAMINFO encodes channels minus one in three bits, decoding to 1 through 8.
#[kani::proof]
fn flac_streaminfo_channels_are_one_based() {
    let channels_minus_one: u8 = kani::any();
    kani::assume(channels_minus_one <= 7);
    let mut ident = [0u8; 51];
    ident[..5].copy_from_slice(b"\x7FFLAC");
    ident[5] = 1;
    ident[7..9].copy_from_slice(&1u16.to_be_bytes());
    ident[9..13].copy_from_slice(b"fLaC");
    ident[13] = 0x80;
    ident[17..19].copy_from_slice(&4096u16.to_be_bytes());
    ident[19..21].copy_from_slice(&4096u16.to_be_bytes());
    ident[27] = 0x0A;
    ident[28] = 0xC4;
    ident[29] = 0x40 | (channels_minus_one << 1);
    ident[30] = 0xF0;
    assert_eq!(Mapping::identify(&ident), Mapping::Flac);
    assert_eq!(channels_of(Mapping::Flac, &ident), u16::from(channels_minus_one) + 1);
    assert_eq!(channels_of(Mapping::Flac, &ident[..29]), 0);
}

/// Opus comment header stripping preserves the key and arbitrary value bytes intact.
#[kani::proof]
fn comment_body_preserves_title_key_and_value_bytes() {
    let value_byte: u8 = kani::any();
    let mut packet = [0u8; 27];
    packet[..8].copy_from_slice(b"OpusTags");
    packet[12..16].copy_from_slice(&1u32.to_le_bytes());
    packet[16..20].copy_from_slice(&7u32.to_le_bytes());
    packet[20..26].copy_from_slice(b"title=");
    packet[26] = value_byte;

    let body = Mapping::Opus.comment_body(&packet).unwrap();
    assert_eq!(body.len(), 19);
    assert_eq!(&body[12..18], b"title=");
    assert_eq!(body[18], value_byte);
    assert!(Mapping::Vorbis.comment_body(&packet).is_none());
}

/// A truncated UTF-8 coded frame number is rejected even for a fixed block size.
#[kani::proof]
#[kani::unwind(8)]
fn flac_incomplete_coded_number_is_rejected_by_number_parser() {
    let lead: u8 = kani::any();
    let coded = lead.leading_ones() as usize;
    kani::assume((2..=7).contains(&coded));
    let mut frame = [0u8; 5];
    frame[0] = 0xFF;
    frame[1] = 0xF8;
    frame[2] = 0x10;
    frame[4] = lead;
    assert_eq!(crate::ogg::ident::flac_frame_number(&frame, 192), None);
    frame[4] = 0;
    assert_eq!(crate::ogg::ident::flac_frame_samples(&frame), Some(192));
    assert_eq!(crate::ogg::ident::flac_frame_number(&frame, 192), Some((0, 1)));
}

/// With shift 0 and lag 1, every non-sentinel Theora granule names itself as its keyframe.
#[kani::proof]
fn theora_keyframe_shift_zero_lag_one_for_real_granules() {
    let granule: u64 = kani::any();
    kani::assume(granule != u64::MAX);
    assert_eq!(crate::ogg::ident::theora_keyframe(granule, 0, 1), Some(granule));
}
