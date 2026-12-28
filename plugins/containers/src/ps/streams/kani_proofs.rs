use super::*;

fn expected_mapped_type(stream_type: u8) -> Option<Codec> {
    match stream_type {
        0x01 => Some(Codec::Mpeg1Video),
        0x02 => Some(Codec::Mpeg2Video),
        0x03 | 0x04 => Some(Codec::MpegAudio),
        0x10 => Some(Codec::Mpeg4Visual),
        0x1B => Some(Codec::H264),
        0x24 => Some(Codec::Hevc),
        0x81 => Some(Codec::Ac3),
        _ => None,
    }
}

fn private_result_is_supported(codec: Option<Codec>) -> bool {
    matches!(
        codec,
        None | Some(Codec::Subpicture | Codec::Ac3 | Codec::Dts | Codec::Lpcm)
    )
}

/// A nonzero PSM stream_type is authoritative for a non-private stream ID.
#[kani::proof]
#[kani::unwind(32)]
fn psm_type_overrides_non_private_id() {
    let stream_type: u8 = kani::any();
    kani::assume(stream_type != 0);

    let got = codec_of(VIDEO_0, stream_type, &[], false);
    assert_eq!(got, expected_mapped_type(stream_type));
}

/// A private stream ID keeps its DVD substream mapping regardless of PSM stream_type.
#[kani::proof]
#[kani::unwind(32)]
fn psm_type_keeps_private_dvd_substreams() {
    let substream: u8 = kani::any();
    let key = key_of(PRIVATE_1, substream);

    let mapped = codec_of(key, 0xFF, &[], false);
    let unmapped = codec_of(key, 0, &[], false);
    assert_eq!(mapped, unmapped);
    assert!(private_result_is_supported(mapped));
}

/// Without a PSM stream_type, non-private stream ID classes map to audio or video.
#[kani::proof]
#[kani::unwind(32)]
fn zero_psm_type_uses_non_private_id_classes() {
    let stream_id: u8 = kani::any();
    kani::assume(stream_id != PRIVATE_1);

    let got = codec_of(key_of(stream_id, 0), 0, &[], false);
    let expected = match stream_id {
        0xC0..=0xDF => Some(Codec::MpegAudio),
        0xE0..=0xEF => Some(Codec::Mpeg2Video),
        _ => None,
    };
    assert_eq!(got, expected);
}

/// A sequence extension selects MPEG-2 and a lone sequence header follows the pack flag.
#[kani::proof]
#[kani::unwind(32)]
fn sequence_extension_and_header_only_default() {
    let mpeg2: bool = kani::any();
    let extended = [0x00, 0x00, 0x01, 0xB3, 0x00, 0x00, 0x01, 0xB5, 0x10, 0x00];
    assert_eq!(sniff(&extended, mpeg2), Codec::Mpeg2Video);

    let header_only = [0x00, 0x00, 0x01, 0xB3];
    let expected = if mpeg2 { Codec::Mpeg2Video } else { Codec::Mpeg1Video };
    assert_eq!(sniff(&header_only, mpeg2), expected);
}

/// Rank preserves the key and orders video before audio and other stream IDs.
#[kani::proof]
#[kani::unwind(32)]
fn rank_preserves_key_and_classes() {
    let key: u16 = kani::any();
    let (class, original) = rank(key);
    assert_eq!(original, key);
    assert!(rank(VIDEO_0) < rank(key_of(0xC0, 0)));

    let stream_id = (key >> 8) as u8;
    if stream_id == PRIVATE_1 {
        assert!(class == 1 || class == 2);
    } else {
        let expected: u8 = match stream_id {
            0xE0..=0xEF => 0,
            0xC0..=0xDF => 1,
            _ => 3,
        };
        assert_eq!(class, expected);
    }
}
