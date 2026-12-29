// Tests own their staging Vecs.
#![allow(clippy::disallowed_methods)]

use super::*;
use crate::mkv::codec::{EMITS, family_for, pcm_sample, track_family, track_offers};
use crate::mkv::reader::MatroskaReader;
use crate::mkv::writer::{MatroskaWriter, TrackConfig};

fn track(codec_id: &str, rate: f64, channels: u32, head: &[u8]) -> Track {
    let config = TrackConfig::audio(1, codec_id, head.to_vec(), rate, channels, 0);
    let mut stream = Vec::new();
    MatroskaWriter::new(vec![config]).write_header(&mut stream).unwrap();
    let mut reader = MatroskaReader::new();
    reader.push(&stream).unwrap();
    reader.tracks()[0].clone()
}

/// A WAVEFORMATEX of `extra` behind its `cbSize`.
fn wave(tag: u16, channels: u16, bits: u16, extra: &[u8]) -> Vec<u8> {
    let mut out = [tag, channels].map(u16::to_le_bytes).concat();
    out.extend([48_000u32, 0].map(u32::to_le_bytes).concat());
    out.extend([4, bits, extra.len() as u16].map(u16::to_le_bytes).concat());
    out.extend(extra);
    out
}

fn bitmap(tag: &[u8; 4], extra: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; 40];
    out[0] = 40 + extra.len() as u8;
    out[16..20].copy_from_slice(tag);
    out.extend(extra);
    out
}

/// What a track of `codec_id` and `head` is settled as, its CodecID, its head and the family of
/// both, which its offers name too.
fn read(codec_id: &str, head: &[u8]) -> (String, Vec<u8>, &'static str) {
    let raw = track(codec_id, 48_000.0, 2, head);
    let own = own(&raw);
    assert_eq!(track_family(&raw), track_family(&own), "{codec_id} raw and settled");
    assert_eq!(track_offers(&raw)[0].family, track_family(&own), "{codec_id}");
    assert!(settled(&own).is_none(), "{codec_id} settles once");
    let family = track_family(&own);
    (own.codec_id, own.codec_private, family)
}

#[test]
fn a_profile_behind_a_codec_id_is_the_codec() {
    for (codec_id, family) in [
        ("A_AC3/BSID9", "ac3"),
        ("A_AC3/BSID10", "ac3"),
        ("A_DTS/LOSSLESS", "dts"),
        ("A_DTS/EXPRESS", "dts"),
        ("A_AAC/MPEG2/LC", "aac"),
        ("S_SSA", "subtitle/ass"),
        ("S_ASS", "subtitle/ass"),
        ("S_TEXT/ASCII", "subtitle/srt"),
        ("V_MPEG1", "mpeg1"),
    ] {
        assert_eq!(family_for(codec_id), family, "{codec_id}");
        let (_, head, read) = read(codec_id, b"");
        assert_eq!(read, family, "{codec_id}");
        assert_eq!(head.is_empty(), family != "aac", "{codec_id}");
    }
    for unknown in ["A_AACX", "A_DTSX/HD", "A_AC", "A_MS", "S_SSA/", "A_MPEG/L4"] {
        assert_eq!(family_for(unknown), "bytes", "{unknown}");
    }
    assert_eq!(read("S_SSA", b"[Script Info]").1, b"[Script Info]", "the head stays");
}

#[test]
fn an_aac_track_with_no_config_gets_the_one_its_codec_id_rate_and_channels_state() {
    let head = |codec_id: &str, rate: f64, channels: u32, out: f64| {
        let mut raw = track(codec_id, rate, channels, b"");
        raw.output_sampling_frequency = out;
        own(&raw).codec_private
    };
    assert_eq!(head("A_AAC/MPEG4/LC", 48_000.0, 2, 0.0), [0x11, 0x90]);
    assert_eq!(head("A_AAC", 48_000.0, 2, 0.0), [0x11, 0x90], "no profile named");
    assert_eq!(head("A_AAC/MPEG2/MAIN", 44_100.0, 6, 0.0), [0x0A, 0x30]);
    for (profile, object) in [("MAIN", 1), ("LC", 2), ("SSR", 3), ("LTP", 4)] {
        let config = asc::parse(&head(&format!("A_AAC/MPEG4/{profile}"), 32_000.0, 8, 0.0));
        let config = config.expect("parses");
        assert_eq!((config.object, config.rate, config.channels()), (object, 32_000, Some(8)));
        assert!(!config.sbr);
    }
    for (stated, played) in [(0.0, 48_000), (48_000.0, 48_000), (24_000.0, 24_000)] {
        let config = asc::parse(&head("A_AAC/MPEG4/LC/SBR", 24_000.0, 2, stated)).expect("parses");
        assert_eq!((config.object, config.rate, config.out_rate), (2, 24_000, played), "{stated}");
        assert!(config.sbr);
    }
    assert_eq!(head("A_AAC/MPEG4/LC", 44_099.7, 1, 0.0), [0x12, 0x08], "a rounded rate");
    // the tables of a rate that has no index go by its range, 37.8 kHz has those of 44.1
    for (rate, coded) in [
        (37_800.0, 44_100),
        (37_565.0, 32_000),
        (50_000.0, 48_000),
        (192_000.0, 96_000),
        (9_390.0, 8_000),
        (7_350.0, 7_350),
        (7_000.0, 8_000),
    ] {
        let config = asc::parse(&head("A_AAC/MPEG4/LC", rate, 2, 0.0)).expect("parses");
        assert_eq!(config.rate, coded, "{rate}");
    }
    for (rate, channels) in [(48_000.0, 0), (48_000.0, 9), (0.0, 2), (f64::NAN, 2), (-1.0, 2)] {
        let mut raw = track("A_AAC/MPEG4/LC", 48_000.0, 2, b"");
        (raw.sampling_frequency, raw.channels) = (rate, channels);
        assert!(own(&raw).codec_private.is_empty(), "{rate} Hz of {channels}, nothing to state");
    }
}

#[test]
fn an_aac_config_stands_unless_it_is_cut_short() {
    let he = [0x2B, 0x11, 0x88, 0x00];
    assert_eq!(read("A_AAC/MPEG4/LC/SBR", &he), ("A_AAC".into(), he.to_vec(), "aac"));
    assert_eq!(read("A_AAC", &he).1, he);
    assert_eq!(read("A_AAC/MPEG4/LC", &[0x11]).1, [0x11, 0x90], "one octet of two");
}

#[test]
fn a_waveformatex_names_the_codec_and_its_head() {
    let asc = [0x12, 0x10];
    let info = [7u8; 34];
    let flac = [&b"fLaC\x80\0\0\x22"[..], &info].concat();
    let he_raw = [&[0u8; 12][..], &asc].concat();
    let adts = [&[1u8][..], &[0; 11]].concat();
    for (tag, extra, codec_id, head, family) in [
        (0x0050, &b"\x02\0"[..], "A_MPEG/L2", &b""[..], "mp3"),
        (0x0055, &[1, 0, 2, 0], "A_MPEG/L3", b"", "mp3"),
        (0x2000, b"", "A_AC3", b"", "ac3"),
        (0x2001, b"", "A_DTS", b"", "dts"),
        (0x00FF, &asc, "A_AAC", &asc, "aac"),
        (0x00FF, b"", "A_AAC", &[0x11, 0x90], "aac"),
        (0x706D, &asc, "A_AAC", &asc, "aac"),
        (0x1610, &he_raw, "A_AAC", &asc, "aac"),
        (0xF1AC, &info, "A_FLAC", &flac, "flac"),
        (0xF1AC, &flac, "A_FLAC", &flac, "flac"),
        (0x566F, b"\x02laced", "A_VORBIS", b"\x02laced", "vorbis"),
        (0x0001, b"", "A_PCM/INT/LIT", b"", "audio/raw"),
    ] {
        let want = (codec_id.to_owned(), head.to_vec(), family);
        assert_eq!(read("A_MS/ACM", &wave(tag, 2, 16, extra)), want, "{tag:#06x}");
    }
    let unread = |tag: u16, extra: &[u8]| {
        let raw = track("A_MS/ACM", 48_000.0, 2, &wave(tag, 2, 16, extra));
        assert_eq!(own(&raw), raw, "{tag:#06x} is left as it is");
        track_family(&raw)
    };
    assert_eq!(unread(0x0002, b""), "bytes", "ADPCM");
    assert_eq!(unread(0x0161, b""), "bytes", "WMA");
    assert_eq!(unread(0x1602, b""), "bytes", "LATM");
    assert_eq!(unread(0x1610, &[[3, 0], [0; 2]].concat()), "bytes", "LOAS in a HEAACWAVEINFO");
    // frames of ADTS state their config themselves, a decoder told one takes them for raw
    for head in [wave(0x1600, 2, 16, b""), wave(0x1610, 2, 16, &adts)] {
        let own = own(&track("A_MS/ACM", 48_000.0, 2, &head));
        assert_eq!((own.codec_id.as_str(), own.codec_private.len()), ("A_AAC", 0));
        assert_eq!(track_family(&own), "aac");
    }
}

/// The samples lie as the WAVEFORMATEX says whatever the track does, the rate is the track's
/// unless it has none.
#[test]
fn a_waveformatex_tells_the_depth_of_pcm_and_the_rate_of_a_track_without_one() {
    let mut raw = track("A_MS/ACM", 44_100.0, 2, &wave(1, 2, 24, b""));
    raw.bit_depth = 16;
    let told = own(&raw);
    assert_eq!((told.bit_depth, told.sampling_frequency), (24, 44_100.0));
    assert_eq!(pcm_sample(&told), Some("s24"));
    raw.sampling_frequency = 0.0;
    assert_eq!(own(&raw).sampling_frequency, 48_000.0);
    // a coded sound's depth is its own
    let mut coded = track("A_MS/ACM", 44_100.0, 2, &wave(0x2000, 2, 24, b""));
    coded.bit_depth = 16;
    assert_eq!(own(&coded).bit_depth, 16);
}

#[test]
fn a_waveformatextensible_names_the_codec_by_its_guid() {
    let of = |guid: &[u8], bits: u16, extra: &[u8]| {
        let fields = [&[16, 0, 3, 0, 0, 0][..], guid, extra].concat();
        own(&track("A_MS/ACM", 48_000.0, 6, &wave(EXTENSIBLE, 6, bits, &fields)))
    };
    let tagged = |tag: u16| [&tag.to_le_bytes()[..], &TAG_GUID].concat();
    let pcm = of(&tagged(1), 24, b"");
    assert_eq!(
        (pcm.codec_id.as_str(), pcm_sample(&pcm), pcm.channels),
        ("A_PCM/INT/LIT", Some("s24"), 6)
    );
    assert_eq!(pcm_sample(&of(&tagged(3), 32, b"")), Some("f32"));
    assert_eq!(of(&tagged(0xFF), 16, &[0x11, 0xB0]).codec_private, [0x11, 0xB0], "behind the GUID");
    assert!(of(&tagged(ADTS_AAC), 16, b"").codec_private.is_empty(), "ADTS states its own");
    for (guid, codec_id) in GUIDS {
        assert_eq!(of(&guid, 16, b"").codec_id, codec_id);
    }
    assert_eq!(of(&[9; 16], 16, b"").codec_id, "A_MS/ACM", "of no codec known");
    assert_eq!(of(&tagged(1)[..15], 16, b"").codec_id, "A_MS/ACM", "a GUID cut short");
}

#[test]
fn the_samples_of_an_acm_pcm_track_are_those_of_its_waveformatex() {
    let of = |head: &[u8]| {
        let own = own(&track("A_MS/ACM", 44_100.0, 1, head));
        (track_family(&own), pcm_sample(&own), own.channels, own.sampling_frequency)
    };
    for (bits, sample) in [(8, "u8"), (16, "s16"), (20, "s24"), (24, "s24"), (32, "s32")] {
        let read = of(&wave(1, 2, bits, b""));
        assert_eq!(read, ("audio/raw", Some(sample), 2, 44_100.0), "{bits} bits, stereo");
    }
    assert_eq!(of(&wave(3, 2, 32, b"")).1, Some("f32"));
    assert_eq!(of(&wave(1, 0, 16, b"")).2, 1, "no channels stated, the track's");
    assert_eq!(of(&wave(1, 2, 0, b"")).0, "pcm", "no width, no sample");
    // PCMWAVEFORMAT has no cbSize, WAVEFORMAT no width either, which reads as 8 (riffdec.c)
    assert_eq!(of(&wave(1, 2, 16, b"")[..16]).1, Some("s16"));
    assert_eq!(of(&wave(1, 2, 16, b"")[..14]).1, Some("u8"));
}

#[test]
fn a_vfw_fourcc_names_the_codec_and_its_head() {
    let avcc = [1, 0x42, 0, 0x0A, 0xFF, 0xE1, 0, 1, 0x67, 0];
    for (tag, extra, codec_id, family) in [
        (b"H264", &avcc[..], "V_MPEG4/ISO/AVC", "h264/annexb"),
        (b"h264", b"", "V_MPEG4/ISO/AVC", "h264/annexb"),
        (b"HEVC", b"", "V_MPEGH/ISO/HEVC", "h265/annexb"),
        (b"hvc1", b"", "V_MPEGH/ISO/HEVC", "h265/annexb"),
        (b"VP80", b"", "V_VP8", "vp8"),
        (b"VP90", b"", "V_VP9", "vp9"),
        (b"AV01", b"", "V_AV1", "av1"),
        (b"MPG2", b"seq!", "V_MPEG2", "mpeg2"),
        (b"mpg1", b"seq!", "V_MPEG1", "mpeg1"),
        (b"XVID", b"vol!", "V_MPEG4/ISO/ASP", "mpeg4/asp"),
        (b"M4S2", b"vol!", "V_MPEG4/ISO/ASP", "mpeg4/asp"),
        (b"\x04\0\0\0", b"", "V_MPEG4/ISO/ASP", "mpeg4/asp"),
    ] {
        let want = (codec_id.to_owned(), extra.to_vec(), family);
        assert_eq!(read("V_MS/VFW/FOURCC", &bitmap(tag, extra)), want, "{tag:?}");
    }
    // the family of these has no CodecID of its own, or no decoder
    for (tag, family) in [(b"VP62", "vp6"), (b"FLV1", "flv1"), (b"MJPG", "vfw"), (b"DIV3", "vfw")] {
        let head = bitmap(tag, b"head");
        assert_eq!(read("V_MS/VFW/FOURCC", &head), ("V_MS/VFW/FOURCC".into(), head, family));
    }
    let offered = |tag, extra: &[u8]| {
        let raw = track("V_MS/VFW/FOURCC", 0.0, 0, &bitmap(tag, extra));
        track_offers(&raw).iter().any(|offer| offer.family == "h264/avcc")
    };
    assert!(offered(b"H264", &avcc) && !offered(b"H264", b""), "as stored only with a record");
}

#[test]
fn a_track_with_its_own_codec_id_is_left_as_it_is() {
    for codec_id in ["A_OPUS", "A_AC3", "V_VP9", "S_TEXT/UTF8", "A_REAL/COOK", "", "A_PCM/INT/BIG"]
    {
        assert!(settled(&track(codec_id, 48_000.0, 2, b"head")).is_none(), "{codec_id}");
    }
    let mut refused = track("A_AAC/MPEG4/LC", 48_000.0, 2, b"");
    refused.coding.refused = Some(crate::mkv::Refusal::Encrypted);
    assert!(settled(&refused).is_none(), "nothing of it is to be read");
    assert_eq!(track_family(&refused), "encrypted");
}

/// Heads cut at every length, of every tag and with a `cbSize` that lies, all settle to a family
/// the demuxer names and hold no more than they were given.
#[test]
fn a_hostile_head_settles_to_a_known_family_within_its_own_size() {
    let guid = |tag: u16| [&[0; 6][..], &tag.to_le_bytes(), &TAG_GUID, &[5; 40]].concat();
    let check = |codec_id: &str, head: &[u8]| {
        let raw = track(codec_id, 48_000.0, 2, head);
        let own = own(&raw);
        let family = track_family(&own);
        assert!(EMITS.contains(&family) || family == "bytes", "{family}");
        assert!(track_offers(&raw).iter().any(|offer| offer.family == family), "{family}");
        // the 8 octets ahead of a STREAMINFO, the 5 of an AudioSpecificConfig
        assert!(own.codec_private.len() <= head.len() + 8, "{codec_id} {}", head.len());
    };
    for tag in [0x0001, 0x0055, 0x00FF, 0x1600, 0x1610, 0xF1AC, 0x566F, EXTENSIBLE] {
        for inner in [0x0001, 0x00FF, 0x1610, 0xF1AC, EXTENSIBLE] {
            let whole = wave(tag, 2, 16, &guid(inner));
            for cut in 0..=whole.len() {
                check("A_MS/ACM", &whole[..cut]);
            }
            for size in [0u16, 1, 21, 22, 23, u16::MAX] {
                let mut lies = whole.clone();
                lies[16..18].copy_from_slice(&size.to_le_bytes());
                check("A_MS/ACM", &lies);
            }
        }
    }
    let whole = bitmap(b"H264", &[1, 0x42, 0, 0x0A, 0xFF, 0xE1, 0xFF, 0xFF, 0x67]);
    for size in [0u32, 1, 39, 41, 48, 49, u32::MAX] {
        let mut lies = whole.clone();
        lies[..4].copy_from_slice(&size.to_le_bytes());
        for cut in 0..=lies.len() {
            check("V_MS/VFW/FOURCC", &lies[..cut]);
        }
    }
    for cut in 0..8 {
        check("A_AAC/MPEG4/LC/SBR", &[0xFF; 8][..cut]);
    }
}
