use super::*;
use crate::config::{ScannedUnit, scan_unit_prefixed};
use crate::fixture::*;

fn hex(text: &str) -> Vec<u8> {
    let digits: Vec<u8> = text.bytes().filter(u8::is_ascii_hexdigit).collect();
    digits
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap_or("00"), 16).unwrap_or(0))
        .collect()
}

const AV1_SEQUENCE: &str = "0a0a00000002afff9b5f2008";
/// metadata_hdr_cll, 1000 and 400 cd/m2 (AV1 5.8.3).
const AV1_LIGHT_LEVEL: &str = "2a06 01 03e8 0190 80";
const FLAC_STREAMINFO: &str =
    "1000 1000 000000 000000 0ac442f000000000 00000000000000000000000000000000";
const ALAC_COOKIE: &str = "00001000 00 10 28 0a 0e 02 00ff 00000000 00000000 0000ac44";
const XHE_AAC: &str = "f9464322 1cc05852 002000a0 4046d0b8 00";
const LIBVORBIS_8K_MONO: &[u8] = include_bytes!("fixtures/vorbis_8k_mono.head");
const LIBVORBIS_8K_MONO_LOOKUP2: &[u8] = include_bytes!("fixtures/vorbis_8k_mono_lookup2.head");
const VORBIS_ID: &str = "01766f72626973 00000000 01 401f0000 00000000 b0360000 00000000 99 01";
const VORBIS_COMMENT: &str = "03766f72626973 0c000000 4c61766636332e312e313032 01000000 1e000000 \
                              656e636f6465723d4c61766336332e312e313032206c6962766f7262697301";

fn vorbis_setup(head: &[u8]) -> String {
    head[3 + 30 + 62..].iter().map(|byte| format!("{byte:02x}")).collect()
}

fn laced(id: &str, setup: &str) -> String {
    let id_len = hex(id).len();
    format!("02 {id_len:02x} 3e {id} {VORBIS_COMMENT} {setup}")
}

fn with_byte(setup: &str, at: usize, byte: u8) -> String {
    let mut bytes = hex(setup);
    bytes[at] = byte;
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn opus_head(channels: u8, family: u8, table: &str) -> String {
    format!("4f70757348656164 01 {channels:02x} 3801 80bb0000 0000 {family:02x} {table}")
}

fn matrix(bytes: usize) -> String {
    (0..bytes).map(|index| format!("{index:02x}")).collect()
}

#[test]
fn each_family_s_head_takes_its_one_form() {
    let setup = vorbis_setup(LIBVORBIS_8K_MONO);
    let vorbis_head = format!(
        "02 1e 1c {VORBIS_ID} 03766f72626973 0c000000 4c61766636332e312e313032 00000000 01 {setup}"
    );
    let cases = [
        ("av1", format!("81000c00 {AV1_SEQUENCE}"), format!("81000c00 {AV1_SEQUENCE}")),
        ("av1", format!("81000c1a {AV1_SEQUENCE}"), format!("81000c00 {AV1_SEQUENCE}")),
        ("av1", "81000c1a".into(), "81000c00".into()),
        ("av1", "81000c1a 1200".into(), "81000c00".into()),
        (
            "av1",
            format!("81000c00 {AV1_SEQUENCE} {AV1_LIGHT_LEVEL} 1200 {AV1_LIGHT_LEVEL}"),
            format!("81000c00 {AV1_SEQUENCE} {AV1_LIGHT_LEVEL} {AV1_LIGHT_LEVEL}"),
        ),
        ("av1", format!("81000c1a {AV1_LIGHT_LEVEL}"), format!("81000c00 {AV1_LIGHT_LEVEL}")),
        ("opus", opus_head(2, 0, ""), opus_head(2, 0, "")),
        ("opus", opus_head(6, 1, "04 02 000401020305"), opus_head(6, 1, "04 02 000401020305")),
        ("opus", opus_head(3, 1, "02 01 0001ff"), opus_head(3, 1, "02 01 0001ff")),
        (
            "opus",
            opus_head(4, 3, &format!("02 02 {}", matrix(32))),
            opus_head(4, 3, &format!("02 02 {}", matrix(32))),
        ),
        ("opus", opus_head(4, 2, "04 00 00010203"), opus_head(4, 2, "04 00 00010203")),
        ("flac", FLAC_STREAMINFO.into(), format!("664c6143 80000022 {FLAC_STREAMINFO}")),
        (
            "flac",
            format!("7f464c4143 0100 0001 664c6143 00000022 {FLAC_STREAMINFO}"),
            format!("664c6143 80000022 {FLAC_STREAMINFO}"),
        ),
        ("vorbis", laced(VORBIS_ID, &setup), vorbis_head),
        ("aac", "1210".into(), "1210".into()),
        ("aac", "1190".into(), "1190".into()),
        ("aac", "2b118800".into(), "2b118800".into()),
        ("aac", "1200050400002000".into(), "1200050400002000".into()),
        ("aac", "899000".into(), "899000".into()),
        ("aac", XHE_AAC.into(), XHE_AAC.into()),
        ("alac", ALAC_COOKIE.into(), ALAC_COOKIE.into()),
        (
            "mpeg4/asp",
            "000001b0f5 00000120 0086 000001b6 10".into(),
            "000001b0f5 00000120 0086".into(),
        ),
        ("mpeg4/asp", "000001b0f5 000001b6 10".into(), String::new()),
        ("alac", format!("00000024 616c6163 00000000 {ALAC_COOKIE}"), ALAC_COOKIE.into()),
    ];
    for (family, source, want) in cases {
        assert_eq!(head(family, &hex(&source)), Ok(hex(&want)), "{family} {source}");
    }
}

#[test]
fn a_head_its_decoder_cannot_start_from_makes_no_copy() {
    let short_id = "01766f72626973 00";
    let setup = vorbis_setup(LIBVORBIS_8K_MONO);
    let setup_len = hex(&setup).len();
    let zero_frames = ALAC_COOKIE.replacen("00001000", "00000000", 1);
    let cases = [
        ("av1", "81000c00 0a0600".to_string(), HeadError::Av1),
        ("av1", "81000c00 08 00000002afff9b5f2008".into(), HeadError::Av1),
        ("av1", "81000c00 1205".into(), HeadError::Av1),
        ("av1", format!("81000c00 8a{}", &AV1_SEQUENCE[2..]), HeadError::Av1),
        ("av1", format!("81000c00 {AV1_SEQUENCE} 1205"), HeadError::Av1),
        ("av1", format!("81000c00 {AV1_SEQUENCE} 1000"), HeadError::Av1),
        ("av1", "81000c1a 1000".into(), HeadError::Av1),
        ("opus", opus_head(3, 0, ""), HeadError::Opus),
        ("opus", opus_head(3, 0, "02 01 000102"), HeadError::Opus),
        ("opus", opus_head(3, 1, "02 01 000103"), HeadError::Opus),
        ("opus", opus_head(2, 1, "01 02 0001"), HeadError::Opus),
        ("opus", opus_head(9, 1, "05 04 000102030405060708"), HeadError::Opus),
        ("opus", opus_head(4, 3, &format!("02 02 {}", matrix(31))), HeadError::Opus),
        ("opus", opus_head(4, 3, &format!("02 02 {}", matrix(4))), HeadError::Opus),
        ("flac", "00".repeat(34), HeadError::Flac),
        ("flac", FLAC_STREAMINFO.replacen("1000 1000", "1000 0800", 1), HeadError::Flac),
        ("flac", FLAC_STREAMINFO.replacen("1000 1000", "000f 1000", 1), HeadError::Flac),
        ("vorbis", laced(short_id, &setup), HeadError::Vorbis),
        ("vorbis", laced(VORBIS_ID, &vorbis_setup(LIBVORBIS_8K_MONO_LOOKUP2)), HeadError::Vorbis),
        ("vorbis", laced(&VORBIS_ID.replacen(" 01 ", " 00 ", 1), &setup), HeadError::Vorbis),
        (
            "vorbis",
            laced(&VORBIS_ID.replacen("401f0000", "00000000", 1), &setup),
            HeadError::Vorbis,
        ),
        ("vorbis", laced(&VORBIS_ID.replacen(" 99 ", " 8b ", 1), &setup), HeadError::Vorbis),
        ("vorbis", laced(&VORBIS_ID.replacen("99 01", "99 00", 1), &setup), HeadError::Vorbis),
        ("vorbis", laced(VORBIS_ID, "05766f72626973 0102030405"), HeadError::Vorbis),
        ("vorbis", laced(VORBIS_ID, &with_byte(&setup, 8, 0x43)), HeadError::Vorbis),
        ("vorbis", laced(VORBIS_ID, &with_byte(&setup, 11, 0x00)), HeadError::Vorbis),
        ("vorbis", laced(VORBIS_ID, &with_byte(&setup, setup_len - 1, 0x00)), HeadError::Vorbis),
        ("vorbis", laced(VORBIS_ID, &setup[..setup.len() - 2]), HeadError::Vorbis),
        ("vorbis", laced(VORBIS_ID, &with_byte(&setup, 2472, 0x4c)), HeadError::Vorbis),
        ("vorbis", laced(VORBIS_ID, &with_byte(&setup, 30, 0x66)), HeadError::Vorbis),
        ("aac", "1780".into(), HeadError::Aac),
        ("aac", "17805dc010".into(), HeadError::Aac),
        ("aac", "1690".into(), HeadError::Aac),
        ("aac", "1192".into(), HeadError::Aac),
        ("aac", "0010".into(), HeadError::Aac),
        ("aac", "12000504000020".into(), HeadError::Aac),
        ("aac", "f8e6400000".into(), HeadError::Aac),
        ("aac", "899040".into(), HeadError::Aac),
        ("aac", "1240".into(), HeadError::Aac),
        ("aac", "f9464322 1cc05852 002000a0 4046d0".into(), HeadError::Aac),
        ("aac", "f9464322 1cc05852 002000a0 4046".into(), HeadError::Aac),
        ("alac", zero_frames, HeadError::Alac),
        ("alac", ALAC_COOKIE.replacen("00001000", "01000001", 1), HeadError::Alac),
        ("alac", ALAC_COOKIE.replacen("0e 02", "0e 09", 1), HeadError::Alac),
    ];
    for (family, source, want) in cases {
        assert_eq!(head(family, &hex(&source)), Err(want), "{family} {source}");
    }
}

#[test]
fn a_usac_config_is_whole_only_as_ffmpeg_reads_it() {
    let cases = [
        ("sbr and mps212", "f9464362050b3aea93aeaa60".into(), true),
        ("custom layout", "f946032010020a".into(), true),
        ("5.1", "f946c326315580".into(), true),
        (
            "drc and loudness",
            "f94643221d3c080191000201040100000000880000041650585e060020008320472008a1b0008000004af80000".into(),
            true,
        ),
        ("unsupported drc read as fill", "f94643221d0c00100050".into(), true),
        ("fill element skips nothing", "f94643221c1450".into(), true),
        ("stream id", "f94643221cc058e02468".into(), true),
        ("stream id then fill", "f94643221cc05ae1fffe00".into(), true),
        ("reserved rate", "f9464d221cc050".into(), false),
        ("explicit rate of zero", "f9465f000000221cc050".into(), false),
        ("sbr ratio other than 2:1", "f94643421cc050".into(), false),
        ("outer channels unlike usac", "f94663221cc050".into(), false),
        ("pair in mono", "f94603211cc050".into(), false),
        ("missing element", "f94643220cc000".into(), false),
        ("elements out of order", "f94663231510".into(), false),
        ("reserved layout", "f94603281cc050".into(), false),
        ("time warped mdct", "f94643221cc070".into(), false),
        ("enhanced sbr", "f9464362058b3aea00".into(), false),
        ("mps212 reserved resolution", "f9464362050b3aea43aeaa60".into(), false),
        ("mps212 reserved resolution alone", "f9464362050b3aea432c".into(), false),
        ("mps212 phase bands", "f9464362050b3aea53af58".into(), false),
        ("mps212 residual bands", "f9464362050b3aea93aeaae0".into(), false),
        ("zero outputs", "f9460320006000".into(), false),
        ("one output", "f9460320088040".into(), true),
        ("65 outputs", format!("f9460320f910{}0140", "0".repeat(80)), false),
        ("elements over outputs", "f9460320088444".into(), false),
        ("65 elements", format!("f9464322f31c{}00500", "00c".repeat(63)), false),
        ("drc without a length", "f946432215d000000000".into(), false),
        ("drc over its length", "f94643221d04019100020104010000000088000004165050".into(), false),
        ("loudness eq over its size", "f94643221cc0585e060020008320472008a038008000004af80000".into(), false),
        ("extension past the end", "f94643221cfc8c50".into(), false),
    ];
    let wrong: Vec<_> = cases
        .iter()
        .filter(|(_, config, whole)| aac::config_whole(&hex(config)) != *whole)
        .map(|case| case.0)
        .collect();
    assert!(wrong.is_empty(), "{wrong:?}");
}

fn second_layer_sets(nal_type: u8, count: u16) -> Vec<Vec<u8>> {
    (0..count).map(|index| [&[nal_type << 1, 9][..], &index.to_be_bytes()].concat()).collect()
}

fn hvcc(sets: [&[Vec<u8>]; 3]) -> Vec<u8> {
    let mut record = vec![0u8; 23];
    (record[0], record[21], record[22]) = (1, 0xff, 3);
    for (nal_type, sets) in [32, 33, 34].into_iter().zip(sets) {
        record.push(nal_type);
        record.extend_from_slice(&(sets.len() as u16).to_be_bytes());
        for set in sets {
            record.extend_from_slice(&(set.len() as u16).to_be_bytes());
            record.extend_from_slice(set);
        }
    }
    record
}

fn hvcc_of(per_kind: u16) -> Vec<u8> {
    let sets =
        [(32, &HEVC_VPS[..]), (33, &HEVC_SPS[..]), (34, &HEVC_PPS[..])].map(|(nal_type, first)| {
            [vec![first.to_vec()], second_layer_sets(nal_type, per_kind - 1)].concat()
        });
    hvcc(sets.each_ref().map(Vec::as_slice))
}

#[test]
fn an_hvcc_holds_at_most_64_sets_a_kind_and_sets_without_an_id_are_counted() {
    let too_many = Err(HeadError::ParamSets(ConfigError::TooManySets));
    let repeated = |pps: &[u8], copies: usize| {
        hvcc([&[HEVC_VPS.to_vec()], &[HEVC_SPS.to_vec()], &vec![pps.to_vec(); copies]])
    };
    let mut upper_layer = HEVC_PPS;
    upper_layer[1] |= 1 << 3;
    let every_pps: Vec<Vec<u8>> = (0..64).map(hevc_pps).collect();
    let every_id = hvcc([&[HEVC_VPS.to_vec()], &[HEVC_SPS.to_vec()], &every_pps]);

    for whole in [hvcc_of(64), every_id] {
        assert!(head("h265/annexb", &whole).is_ok_and(|made| !made.is_empty()));
    }
    assert_eq!(head("h265/annexb", &hvcc_of(65)), too_many);
    for (pps, copies) in [(HEVC_PPS, 5000), (upper_layer, 500)] {
        assert_eq!(
            head("h265/annexb", &repeated(&pps, copies)),
            head("h265/annexb", &repeated(&pps, 1))
        );
    }
    assert_eq!(head("h265/annexb", &repeated(&upper_layer, 575)), too_many);
}

#[test]
fn a_unit_is_searched_for_new_sets_as_far_as_a_whole_h264_id_range_reaches() {
    let record = avcc(4, &[&SPS], &[&PPS]);
    for (same, seen) in [(287, true), (288, false)] {
        let mut nals = vec![&PPS[..]; same];
        nals.push(&PPS_NEXT);
        let split = nals.len() / 2;
        let (first, second) = (annexb(&nals[..split]), annexb(&nals[split..]));
        let unit = [&first[..], &annexb(&[&IDR]), &second].concat();
        let kept = [(first.len() + 4, first.len() + 4 + IDR.len())];

        assert_eq!(sets_differ(NalCodec::H264, &record, &annexb(&nals)), seen, "{same} sets ahead");
        assert_eq!(
            sets_differ_prefixed(NalCodec::H264, &record, &prefixed(4, &nals), 4),
            seen,
            "{same} sets ahead"
        );
        assert_eq!(
            sets_differ_around(NalCodec::H264, &record, &unit, &kept),
            seen,
            "{same} sets around a slice"
        );
    }
}

const H264: &str = "h264/annexb";
const HEVC: &str = "h265/annexb";
const SEI: [u8; 3] = [0x06, 0x05, 0x80];
const LONG: &[u8] = &[0, 0, 0, 1];
const SHORT: &[u8] = &[0, 0, 1];

fn sets_of(codec: NalCodec, rec: &[u8]) -> Option<Vec<Vec<u8>>> {
    let mut sets = Vec::new();
    each_set(codec, rec, |set| sets.push(set.to_vec()))?;
    Some(sets)
}

fn kept_wire(au: &[u8], kept: &[(usize, usize)]) -> Vec<u8> {
    let mut out = Vec::new();
    config::extend_kept(au, kept, config::NalPrefix::Length, &mut out);
    out
}

#[test]
fn the_sets_between_the_kept_nals_of_a_unit_differ_exactly_when_the_whole_unit_s_do() {
    let rec = avcc(4, &[&SPS], &[&PPS]);
    let cases = [
        (
            "the same sets ahead of the picture",
            [LONG, &SPS, LONG, &PPS, LONG, &IDR].concat(),
            false,
        ),
        (
            "a new PPS between two slices",
            [LONG, &IDR, SHORT, &PPS_NEXT, &[0, 0], LONG, &REFERENCE].concat(),
            true,
        ),
        (
            "a new SPS after the last slice",
            [LONG, &IDR, &[0], SHORT, &REFERENCE, LONG, &SPS_FIELDS_ALLOWED, &[0, 0, 0]].concat(),
            true,
        ),
        ("slices only", [LONG, &SEI, SHORT, &IDR, LONG, &REFERENCE, &[0, 0]].concat(), false),
        ("the same sets only", [SHORT, &SPS, LONG, &PPS, &[0]].concat(), false),
        ("a new PPS first on short start codes", [SHORT, &PPS_NEXT, SHORT, &IDR].concat(), true),
        ("bytes ahead of the first start code", [&[7, 7], LONG, &SPS, LONG, &IDR].concat(), false),
        (
            "the same SPS and a new PPS apart",
            [LONG, &SPS, LONG, &IDR, LONG, &PPS_NEXT].concat(),
            true,
        ),
    ];
    let mut kept = Vec::new();
    for (name, au, differs) in cases {
        config::scan_unit(NalCodec::H264, &au, &mut kept);

        let around = sets_differ_around(NalCodec::H264, &rec, &au, &kept);

        assert_eq!(sets_differ(NalCodec::H264, &rec, &au), differs, "{name}");
        assert_eq!(around, differs, "{name}");
    }
}

#[test]
fn a_frame_may_come_as_two_field_pictures_unless_every_sps_of_the_record_is_read_as_frames_only() {
    let of_poc_type_3 = [0x67, 0x4d, 0x00, 0x28, 0xc9, 0x80];
    let record_of = |sps: &[&[u8]]| avcc(4, sps, &[&PPS]);
    let cases = [
        ("an SPS with frame_mbs_only_flag 1", record_of(&[&SPS]), false),
        ("an SPS with frame_mbs_only_flag 0", record_of(&[&SPS_FIELDS_ALLOWED]), true),
        ("a first SPS with frame_mbs_only_flag 0", record_of(&[&SPS_FIELDS_ALLOWED, &SPS]), true),
        ("an SPS of pic_order_cnt_type 3, which none has", record_of(&[&of_poc_type_3]), true),
        ("a record that ends behind its SPS", record_of(&[&SPS])[..8 + SPS.len()].to_vec(), true),
        ("no record", Vec::new(), true),
    ];
    for (name, rec, expected) in cases {
        assert_eq!(field_pictures(NalCodec::H264, &rec), expected, "{name}");
    }
}

type Unit<'a> = (&'a str, &'a str, &'a [&'a [u8]], Option<&'a [&'a [u8]]>);

#[test]
fn a_unit_behind_lengths_of_any_size_reads_as_in_annex_b_and_its_sets_replace_those_of_their_id_in_the_head()
 {
    let (h264_pps_1, hevc_pps_1) = (h264_pps(1), hevc_pps(1));
    let h264: &[&[u8]] = &[&SPS, &PPS];
    let hevc: &[&[u8]] = &[&HEVC_VPS, &HEVC_SPS, &HEVC_PPS];
    let two_layers: &[&[u8]] = &[&HEVC_VPS, &HEVC_SPS_TWO_LAYERS, &HEVC_PPS];
    let cases: [Unit; 16] = [
        ("a key", H264, &[&SEI, &IDR], None),
        ("a picture nothing refers to", H264, &[&UNREFERENCED], None),
        ("a slice something refers to last", H264, &[&UNREFERENCED, &REFERENCE], None),
        ("a slice something refers to first", H264, &[&REFERENCE, &UNREFERENCED], None),
        ("the same sets", H264, &[&SPS, &PPS, &IDR], Some(h264)),
        ("sets only", H264, h264, Some(h264)),
        ("a new PPS 1", H264, &[&h264_pps_1, &IDR], Some(&[&SPS, &h264_pps_1, &PPS])),
        ("PPS 0 changed", H264, &[&PPS_NEXT, &IDR], Some(&[&SPS, &PPS_NEXT])),
        ("PPS 0 twice in one unit", H264, &[&PPS, &PPS_NEXT, &IDR], Some(&[&SPS, &PPS_NEXT])),
        ("SPS 0 changed", H264, &[&SPS_FIELDS_ALLOWED, &IDR], Some(&[&SPS_FIELDS_ALLOWED, &PPS])),
        ("a key", HEVC, &[&HEVC_IDR], None),
        ("a picture of layer 0", HEVC, &[&HEVC_TRAIL_N_LAYER_0], None),
        ("a picture of layer 1", HEVC, &[&HEVC_TRAIL_N_LAYER_1], None),
        ("the same sets", HEVC, &[&HEVC_VPS, &HEVC_SPS, &HEVC_PPS, &HEVC_IDR], Some(hevc)),
        (
            "a new PPS 1",
            HEVC,
            &[&hevc_pps_1, &HEVC_IDR],
            Some(&[&HEVC_VPS, &HEVC_SPS, &hevc_pps_1, &HEVC_PPS]),
        ),
        ("SPS 0 changed", HEVC, &[&HEVC_SPS_TWO_LAYERS, &HEVC_IDR], Some(two_layers)),
    ];
    let (mut annexb_kept, mut kept) = (Vec::new(), Vec::new());
    for (name, family, nals, sets) in cases {
        let (codec, of_the_head) =
            if family == H264 { (NalCodec::H264, h264) } else { (NalCodec::H265, hevc) };
        let (rec, unit) = (run_head(family, &annexb(of_the_head)), annexb(nals));
        let scan = config::scan_unit(codec, &unit, &mut annexb_kept);
        let wire = kept_wire(&unit, &annexb_kept);

        let head = run_head_over(family, &rec, &unit);

        let expected = sets.map(|sets| sets.iter().map(|set| set.to_vec()).collect());
        assert_eq!(sets_of(codec, &head), expected, "{family} {name}");
        for size in 1..=4u8 {
            let stored = prefixed(size, nals);
            let direct = size == 4 && sets.is_none();
            let differs = sets.is_some_and(|sets| sets != of_the_head);
            let scanned = scan_unit_prefixed(codec, &stored, size, &mut kept);
            assert_eq!(scanned, Some(ScannedUnit { scan, direct }), "{family} {name} {size}");
            assert_eq!(kept_wire(&stored, &kept), wire, "{family} {name} {size}");
            assert!(!direct || stored == wire, "{family} {name} goes as it is stored");
            assert_eq!(
                sets_differ_prefixed(codec, &rec, &stored, size),
                differs,
                "{family} {name} {size}"
            );
            assert_eq!(
                run_head_over_prefixed(family, &rec, &stored, size),
                head,
                "{family} {name} {size}"
            );
        }
    }
}

#[test]
fn a_stored_unit_that_ends_early_or_holds_nothing_is_malformed_and_an_empty_nal_is_left_out() {
    let clean = prefixed(4, &[&IDR]);
    let behind_an_empty_nal = [&[0; 4], &clean[..]].concat();
    let two = prefixed(4, &[&IDR, &REFERENCE]);
    let with_sets = prefixed(4, &[&SPS_FIELDS_ALLOWED, &PPS, &IDR]);
    let cut_with_sets = &with_sets[..with_sets.len() - 1];
    let mut kept = Vec::new();

    for (name, unit, size) in [
        ("bytes behind the last nal", &[&clean[..], &[0xde, 0xad]].concat()[..], 4),
        ("a cut second nal", &two[..two.len() - 1], 4),
        ("cut behind its sets", cut_with_sets, 4),
        ("an empty nal alone", &[0; 4], 4),
        ("two empty nals", &[0; 8], 4),
        ("an empty nal behind 2 byte lengths", &[0; 2], 2),
        ("no bytes", &[], 4),
        ("a length size of 0", &clean, 0),
        ("a length size of 5", &clean, 5),
    ] {
        assert_eq!(scan_unit_prefixed(NalCodec::H264, unit, size, &mut kept), None, "{name}");
        assert!(kept.is_empty(), "{name} clears kept");
    }
    let rec = avcc(4, &[&SPS], &[&PPS]);
    assert!(!sets_differ_prefixed(NalCodec::H264, &rec, cut_with_sets, 4));
    assert!(run_head_over_prefixed(H264, &rec, cut_with_sets, 4).is_empty());

    let scanned = scan_unit_prefixed(NalCodec::H264, &behind_an_empty_nal, 4, &mut kept);

    assert_eq!(scanned.map(|unit| (unit.direct, unit.scan.kept_len)), Some((false, clean.len())));
    assert_eq!(kept_wire(&behind_an_empty_nal, &kept), clean);
}

#[test]
fn a_head_out_of_a_record_of_2_byte_lengths_states_lengths_of_4() {
    assert_eq!(head(H264, &avcc(2, &[&SPS], &[&PPS])), Ok(avcc(4, &[&SPS], &[&PPS])));
}

const X265_SPS: [u8; 40] = [
    0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03,
    0x00, 0x1e, 0xa0, 0x20, 0x81, 0x05, 0x96, 0x56, 0x59, 0x24, 0xca, 0xf0, 0x16, 0x80, 0x80, 0x00,
    0x00, 0x03, 0x00, 0x80, 0x00, 0x00, 0x0c, 0x84,
];

fn hevc_record(sps: &[u8]) -> Vec<u8> {
    run_head(HEVC, &annexb(&[&HEVC_VPS, sps, &HEVC_PPS]))
}

fn cut(rec: &[u8], bytes: usize) -> Vec<u8> {
    rec[..rec.len() - bytes].to_vec()
}

#[test]
fn the_reorder_depth_of_a_head_is_what_its_sps_states_or_the_standard_infers() {
    let h264 = |sps: &[u8]| run_head(H264, &annexb(&[sps, &PPS]));
    let hevc = |sub_layers: &[(u32, u32)]| hevc_record(&hevc_sps(0, sub_layers));
    let cases = [
        ("two b frames", H264, h264(&X264_SPS), 2),
        ("none stated", H264, h264(&SPS), 4),
        ("one layer", HEVC, hevc(&[(4, 0)]), 0),
        ("the higher of two layers", HEVC, hevc(&[(1, 0), (4, 3)]), 3),
        ("over 16", HEVC, hevc(&[(20, 19)]), 16),
        ("over its buffer", HEVC, hevc(&[(2, 5)]), 5),
        ("no head", "av1", Vec::new(), 0),
        ("no head", "vp9", Vec::new(), 0),
        ("no head", "vp8", Vec::new(), 0),
        ("no head", "mpeg4/asp", Vec::new(), 1),
        ("no head", "mpeg2", Vec::new(), DEPTH_NOT_KNOWN),
        ("no head", H264, Vec::new(), DEPTH_NOT_KNOWN),
        ("no head", HEVC, Vec::new(), DEPTH_NOT_KNOWN),
    ];
    for (name, family, head, depth) in cases {
        assert_eq!(reorder_depth(family, &head), depth, "{family} {name}");
    }
}

#[test]
fn a_record_cut_behind_a_whole_sps_states_no_picture_no_depth_and_lends_no_sets() {
    let main = avcc(4, &[&X264_SPS_NO_B_FRAMES], &[&PPS]);
    let high = run_head(H264, &annexb(&[&X264_SPS_NO_B_FRAMES, &X264_PPS]));
    let high_ext_cut = [&high[..high.len() - 1], &[1, 0, 4, 0x6d, 0x00]].concat();
    let hvcc = hevc_record(&X265_SPS);
    let (h264_pps, hevc_pps) = (h264_pps(1), hevc_pps(1));
    let h264: (_, _, [&[u8]; 2]) = (H264, NalCodec::H264, [&h264_pps, &IDR]);
    let hevc: (_, _, [&[u8]; 2]) = (HEVC, NalCodec::H265, [&hevc_pps, &HEVC_IDR]);
    let cases = [
        ("a whole avcC", h264, main.clone(), Some(0)),
        ("an avcC without its PPS", h264, cut(&main, 3 + PPS.len()), None),
        ("a whole high avcC", h264, high.clone(), Some(0)),
        ("a high avcC without its count of SPS extensions", h264, cut(&high, 1), None),
        ("a high avcC with a cut SPS extension", h264, high_ext_cut, None),
        ("a whole hvcC", hevc, hvcc.clone(), Some(2)),
        ("an hvcC cut in its PPS", hevc, cut(&hvcc, 1), None),
    ];
    assert_eq!(high[1], 100);
    for (name, (family, codec, nals), rec, depth) in cases {
        assert_eq!(reorder_depth(family, &rec), depth.unwrap_or(DEPTH_NOT_KNOWN), "{name}");
        assert_eq!(picture(codec, &rec).is_some(), depth.is_some(), "{name}");
        let merged = run_head_over(family, &rec, &annexb(&nals));
        assert_eq!(merged.is_empty(), depth.is_none(), "{name}");
        for size in 1..=4u8 {
            assert_eq!(
                run_head_over_prefixed(family, &rec, &prefixed(size, &nals), size),
                merged,
                "{name} {size}"
            );
        }
    }
}

#[test]
fn an_hevc_top_layer_is_the_highest_any_sps_of_a_whole_record_states_in_either_order() {
    let (one, two) = (hevc_sps(0, &[(4, 2)]), hevc_sps(1, &[(1, 0), (4, 2)]));
    for (name, first, second) in [("one layer first", &one, &two), ("two layers first", &two, &one)]
    {
        let head = run_head(HEVC, &annexb(&[&HEVC_VPS, first, second, &HEVC_PPS]));

        assert_eq!(sets_of(NalCodec::H265, &head).map(|sets| sets.len()), Some(4), "{name}");
        assert_eq!(hvcc_top_layer(&head), Some(1), "{name}");
        assert_eq!(head.get(21).map(|byte| (byte >> 3) & 7), Some(2), "{name} numTemporalLayers");
    }
    assert_eq!(hvcc_top_layer(&cut(&hevc_record(&one), 1)), None, "cut in its PPS");
    assert_eq!(hvcc_top_layer(&run_head(HEVC, &annexb(&[&HEVC_VPS, &HEVC_PPS]))), None, "no SPS");
    assert_eq!(hvcc_top_layer(&[]), None, "no record");
}

#[test]
fn an_avcc_keeps_as_many_pps_as_its_count_field_holds() {
    let pps: Vec<_> = (0..256).map(h264_pps).collect();
    let pps: Vec<_> = pps.iter().map(Vec::as_slice).collect();
    let head_of = |count: usize| run_head(H264, &annexb(&[&[&SPS[..]], &pps[..count]].concat()));

    for count in [17, 255] {
        let record = avcc(4, &[&SPS], &pps[..count]);
        assert_eq!(head_of(count), record, "{count}");
        assert_eq!(run_head(H264, &record), record, "{count} out of a record");
    }
    assert!(head_of(256).is_empty());
}

#[test]
fn the_profile_and_level_a_codec_head_states_are_told() {
    let mut hevc_main_10_high_tier = [0; 13];
    (hevc_main_10_high_tier[0], hevc_main_10_high_tier[1], hevc_main_10_high_tier[12]) =
        (1, 0x22, 153);
    let cases: [(&str, &str, &[u8], [u8; 2]); 6] = [
        ("aac lc", "aac", &[0x11, 0x90], [2, 0]),
        ("he aac", "aac", &[0x2b, 0x11, 0x88, 0], [5, 0]),
        ("he aac of version 2", "aac", &[0xeb, 0x09, 0x88, 0], [29, 0]),
        ("av1 high at level 4.1", "av1", &[0x81, 0x29, 0, 0], [1, 9]),
        (
            "hevc main 10 at level 5.1 in the high tier",
            "h265/annexb",
            &hevc_main_10_high_tier,
            [2, 153],
        ),
        ("mpeg-4 advanced simple", "mpeg4/asp", &[0, 0, 1, 0xb0, 0xf5, 0, 0, 1, 0xb5], [0xf5, 0]),
    ];
    for (name, family, head, expected) in cases {
        assert_eq!(<[u8; 2]>::from(profile_level(family, head)), expected, "{name}");
    }
}

/// seq_parameter_set_extension_rbsp of SPS 0 (H.264 7.3.2.1.2), without an auxiliary picture and
/// with one of alpha.
const SPS_EXT: [u8; 2] = [0x6d, 0xd0];
const SPS_EXT_NEXT: [u8; 5] = [0x6d, 0xa9, 0xfe, 0x00, 0x40];

/// The avcC of `sps` and `pps` of a High profile, 4:2:0 of 8 bits, with its SPS extensions.
fn avcc_high(sps: &[u8], pps: &[u8], exts: &[&[u8]]) -> Vec<u8> {
    let tail = [&[0xfd, 0xf8, 0xf8, exts.len() as u8][..], &prefixed(2, exts)].concat();
    [avcc(4, &[sps], &[pps]), tail].concat()
}

#[test]
fn an_sps_extension_is_a_parameter_set_of_the_head() {
    let rec = avcc_high(&X264_SPS, &X264_PPS, &[&SPS_EXT]);
    let sets = annexb(&[&X264_SPS, &SPS_EXT, &X264_PPS]);
    let changed = annexb(&[&SPS_EXT_NEXT, &IDR]);
    let changed_rec = avcc_high(&X264_SPS, &X264_PPS, &[&SPS_EXT_NEXT]);

    for raw in [&rec, &sets, &annexb_sets(NalCodec::H264, &rec)] {
        assert_eq!(head(H264, raw).as_ref(), Ok(&rec));
    }
    assert!(!sets_differ(NalCodec::H264, &rec, &annexb(&[&SPS_EXT, &IDR])));
    assert!(sets_differ(NalCodec::H264, &rec, &changed));
    assert_eq!(run_head_over(H264, &rec, &changed), changed_rec);
    let stored = prefixed(4, &[&SPS_EXT_NEXT, &IDR]);
    assert!(sets_differ_prefixed(NalCodec::H264, &rec, &stored, 4));
    assert_eq!(run_head_over_prefixed(H264, &rec, &stored, 4), changed_rec);
    // a profile whose record has no room for one
    assert_eq!(head(H264, &annexb(&[&SPS, &SPS_EXT, &PPS])), Ok(avcc(4, &[&SPS], &[&PPS])));
}

/// The avcC of a Main profile has no place for an SPS extension, so one in every unit changes
/// nothing. A set it has a place for still does.
#[test]
fn an_sps_extension_the_record_cannot_hold_is_no_difference() {
    let rec = avcc(4, &[&SPS], &[&PPS]);
    for (nals, differs) in [
        (&[&SPS_EXT[..], &IDR][..], false),
        (&[&SPS, &SPS_EXT, &PPS, &IDR], false),
        (&[&SPS_EXT, &SPS_FIELDS_ALLOWED, &IDR], true),
        (&[&SPS_EXT, &X264_PPS, &IDR], true),
    ] {
        let au = annexb(nals);
        let mut kept = Vec::new();
        config::scan_unit(NalCodec::H264, &au, &mut kept);
        assert_eq!(sets_differ(NalCodec::H264, &rec, &au), differs, "{nals:x?}");
        assert_eq!(sets_differ_around(NalCodec::H264, &rec, &au, &kept), differs, "{nals:x?}");
        let stored = prefixed(4, nals);
        assert_eq!(sets_differ_prefixed(NalCodec::H264, &rec, &stored, 4), differs, "{nals:x?}");
    }
}

#[test]
fn an_sps_extension_does_not_stay_in_the_unit() {
    let au = annexb(&[&SPS_EXT, &IDR]);
    let mut kept = Vec::new();
    assert!(config::scan_unit(NalCodec::H264, &au, &mut kept).param_sets);
    assert_eq!(kept_wire(&au, &kept), prefixed(4, &[&IDR]));
    let mut sets = Vec::new();
    config::annexb_param_sets(NalCodec::H264, &au, &mut sets);
    assert_eq!(sets, annexb(&[&SPS_EXT]));
}

/// content_light_level_info of 1000 and 400 cd/m2 and of 600 and 200 (H.265 D.2.35).
const HEVC_LIGHT_LEVEL: [u8; 9] = [0x4e, 0x01, 0x90, 0x04, 0x03, 0xe8, 0x01, 0x90, 0x80];
const HEVC_LIGHT_LEVEL_NEXT: [u8; 9] = [0x4e, 0x01, 0x90, 0x04, 0x02, 0x58, 0x00, 0xc8, 0x80];
/// user_data_unregistered as a suffix SEI, cut short of its UUID.
const HEVC_SUFFIX_SEI: [u8; 6] = [0x50, 0x01, 0x05, 0x01, 0xaa, 0x80];

/// `rec` with the SEI messages of `arrays` behind its three arrays.
fn with_sei(mut rec: Vec<u8>, arrays: &[(u8, &[&[u8]])]) -> Vec<u8> {
    rec[22] += arrays.len() as u8;
    for (nal_type, nals) in arrays {
        rec.push(*nal_type);
        rec.extend_from_slice(&(nals.len() as u16).to_be_bytes());
        rec.extend(prefixed(2, nals));
    }
    rec
}

#[test]
fn the_sei_messages_of_an_hvcc_stay_in_the_head() {
    let bare = hevc_record(&HEVC_SPS);
    let light = with_sei(bare.clone(), &[(39, &[&HEVC_LIGHT_LEVEL])]);
    let both = with_sei(bare.clone(), &[(39, &[&HEVC_LIGHT_LEVEL]), (40, &[&HEVC_SUFFIX_SEI])]);
    let next = with_sei(bare.clone(), &[(39, &[&HEVC_LIGHT_LEVEL_NEXT])]);

    for rec in [&bare, &light, &both] {
        assert_eq!(head(HEVC, rec).as_ref(), Ok(rec));
        assert_eq!(head(HEVC, &annexb_sets(NalCodec::H265, rec)).as_ref(), Ok(rec));
    }
    let pps = hevc_pps(1);
    let unit = annexb(&[&pps, &HEVC_LIGHT_LEVEL_NEXT, &HEVC_IDR]);
    let sets = annexb(&[&HEVC_VPS, &HEVC_SPS, &pps, &HEVC_PPS]);
    let with_pps = head(HEVC, &sets).unwrap_or_default();
    assert_eq!(
        run_head_over(HEVC, &light, &unit),
        with_sei(with_pps, &[(39, &[&HEVC_LIGHT_LEVEL])]),
        "the head's own, not that of the unit"
    );
    let unit = [annexb(&[&HEVC_VPS, &HEVC_SPS, &HEVC_PPS]), unit].concat();
    assert!(!run_head(HEVC, &unit).windows(9).any(|at| at == HEVC_LIGHT_LEVEL_NEXT));
    assert_eq!(run_head_over_buffer(HEVC, &light, &next), next, "a new head has its own");
    assert_eq!(run_head_over_buffer(HEVC, &light, &bare), light, "or leaves those of the last");
}

#[test]
fn sei_messages_never_cost_the_head() {
    let bare = hevc_record(&HEVC_SPS);
    let sei: Vec<Vec<u8>> =
        (0..200u8).map(|level| [&HEVC_LIGHT_LEVEL[..7], &[level, 0x80]].concat()).collect();
    let sei: Vec<&[u8]> = sei.iter().map(Vec::as_slice).collect();
    let many = with_sei(bare.clone(), &[(39, &sei)]);
    let first = with_sei(bare.clone(), &[(39, &sei[..64])]);
    assert_eq!(head(HEVC, &many), Ok(first), "as many as of a parameter set");
    // as many sets as are taken, the repeats of one without an id
    let mut upper_layer = HEVC_PPS;
    upper_layer[1] |= 1 << 3;
    let sets = |copies| {
        hvcc([&[HEVC_VPS.to_vec()], &[HEVC_SPS.to_vec()], &vec![upper_layer.to_vec(); copies]])
    };
    let light = |rec| head(HEVC, &with_sei(rec, &[(39, &[&HEVC_LIGHT_LEVEL])]));
    assert_eq!(light(sets(574)), light(sets(1)), "nor do the sets cost a message");
    assert!(light(sets(1)).is_ok_and(|made| made.ends_with(&HEVC_LIGHT_LEVEL)));
    let ahead: Vec<Vec<u8>> =
        (0..600u16).map(|n| [&[0x4e, 0x01][..], &n.to_be_bytes(), &[0x80]].concat()).collect();
    let ahead: Vec<&[u8]> = ahead.iter().map(Vec::as_slice).collect();
    let raw = annexb(&[&ahead[..], &[&HEVC_VPS, &HEVC_SPS, &HEVC_PPS]].concat());
    assert_eq!(head(HEVC, &raw), Ok(with_sei(bare.clone(), &[(39, &ahead[..64])])));
    let long = [&[0x4e, 0x01, 0x05][..], &[0xaa; 70_000]].concat();
    let raw = [annexb(&[&HEVC_VPS, &HEVC_SPS, &HEVC_PPS]), annexb(&[&long])].concat();
    assert_eq!(head(HEVC, &raw), Ok(bare));
}
