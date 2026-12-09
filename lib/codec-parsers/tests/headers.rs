#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use profluens_codec_parsers::annexb;
use profluens_codec_parsers::config::{self, NalCodec, ParamSets};
use profluens_codec_parsers::h264parse;
use profluens_codec_parsers::prefixed;
use profluens_codec_parsers::rap::{self, NalSyntax};
use profluens_codec_parsers::record::nal_head_from_config;

fn hex(s: &str) -> Vec<u8> {
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}

/// ffmpeg 8.1 records for x264 High and x265 Main at 128x96.
const AVCC_HIGH: &str =
    "0164000affe100186764000aacd9420db0110000030001000003001e0f12259601000668ebe3cb22c0fdf8f800";
const HVCC_MAIN: &str = "0101600000009000000000001ef000fcfdf8f800000f03200001001840010c01ffff01600000030090000003000003001e959809210001002942010101600000030090000003000003001ea010206165959a4932bc05a020000003002000000301e122000100074401c172b42240";

#[test]
fn a_record_split_by_each_walker_gives_the_same_sets_and_builds_back() {
    for (text, codec, syntax) in
        [(AVCC_HIGH, NalCodec::H264, NalSyntax::Avc), (HVCC_MAIN, NalCodec::H265, NalSyntax::Hevc)]
    {
        let record = hex(text);
        let hevc = codec == NalCodec::H265;
        let (head, length_size) = nal_head_from_config(&record, hevc).unwrap();

        let mut walked = Vec::new();
        let walk = |start: usize, end: usize| walked.push(record[start..end].to_vec());
        let stated =
            if hevc { prefixed::hvcc(&record, walk) } else { prefixed::avcc(&record, walk) };
        assert_eq!(stated.map(usize::from), Some(length_size));
        assert_eq!(rap::length_size(syntax, &record), stated.unwrap());

        let ranged: Vec<_> = config::nal_ranges(&head).map(|(a, b)| head[a..b].to_vec()).collect();
        let trimmed: Vec<_> = annexb::nals(&head)
            .map(|nal| nal[..nal.iter().rposition(|&b| b != 0).map_or(0, |last| last + 1)].to_vec())
            .collect();
        assert_eq!(walked, ranged, "{text}");
        assert_eq!(
            trimmed, ranged,
            "annexb::nals keeps the zero a four byte start code leads with"
        );

        let mut sets = ParamSets::new(codec);
        sets.absorb(&head).unwrap();
        assert_eq!(sets.record().unwrap(), record, "{text}");
    }
}

#[test]
fn the_three_annex_b_splitters_cut_padded_and_empty_units_each_by_its_own_rule() {
    let unit = [0, 0, 1, 0x41, 0, 0, 0, 0, 1, 0, 0, 1, 0x65, 0x88, 0, 0];

    let sliced: Vec<Vec<u8>> = annexb::nals(&unit).map(<[u8]>::to_vec).collect();
    let ranged: Vec<Vec<u8>> =
        config::nal_ranges(&unit).map(|(begin, end)| unit[begin..end].to_vec()).collect();
    let mut parsed: Vec<Vec<u8>> = Vec::new();
    h264parse::for_each_nal(&unit, |nal| parsed.push(nal.raw(&unit).to_vec()));

    assert_eq!(
        sliced,
        [vec![0x41, 0, 0], vec![], vec![0x65, 0x88, 0, 0]],
        "annexb::nals keeps every trailing zero and yields the empty unit"
    );
    assert_eq!(
        ranged,
        [vec![0x41], vec![0x65, 0x88]],
        "config::nal_ranges strips every trailing zero and skips the empty unit"
    );
    assert_eq!(
        parsed,
        [vec![0x41, 0], vec![0x65, 0x88, 0, 0]],
        "h264parse::for_each_nal drops the one zero ahead of a start code and skips the empty unit"
    );
}

#[test]
fn a_unit_rewritten_behind_lengths_keeps_its_random_access() {
    let (head, _) = nal_head_from_config(&hex(AVCC_HIGH), false).unwrap();
    for (slice, key) in
        [([0x65u8, 0x88, 0x84, 0x00, 0x21], true), ([0x41, 0x9A, 0x02, 0x10, 0x21], false)]
    {
        let mut unit = head.clone();
        unit.extend_from_slice(&[0, 0, 0, 1]);
        unit.extend_from_slice(&slice);
        let scan = config::scan(NalCodec::H264, &unit);
        assert!(scan.vcl && scan.in_place);
        let mut sample = vec![0u8; scan.out_len];
        assert_eq!(config::to_length_prefixed(&unit, &mut sample), unit.len());
        assert_eq!(rap::random_access(NalSyntax::Avc, 4, &unit), Some(key));
        assert_eq!(rap::random_access(NalSyntax::Avc, 4, &sample), Some(key));
    }
}
