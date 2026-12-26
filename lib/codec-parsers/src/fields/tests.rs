#![allow(clippy::disallowed_methods)]

use super::*;
use crate::fixture::*;

fn joined(nals: &[Vec<u8>]) -> (Vec<u8>, Vec<(usize, usize)>) {
    let au = annexb(&nals.iter().map(Vec::as_slice).collect::<Vec<_>>());
    let ranges = crate::config::nal_ranges(&au).collect();
    (au, ranges)
}

fn coded(sets: &FieldSets, nals: &[Vec<u8>]) -> Coded {
    let (au, ranges) = joined(nals);
    sets.coded(&au, &ranges)
}

#[test]
fn a_slice_header_tells_a_frame_a_field_and_a_unit_that_holds_both_fields() {
    let with_pps = |ids: &[u32]| {
        let pps: Vec<_> = ids.iter().map(|&id| h264_pps(id)).collect();
        FieldSets::of(&avcc(
            4,
            &[&field_sps(None)],
            &pps.iter().map(Vec::as_slice).collect::<Vec<_>>(),
        ))
    };
    let top = Slice {
        field: true,
        bottom: false,
        reference: true,
        idr: true,
        resets: false,
        frame_num: 0,
    };
    let bottom = Slice { bottom: true, idr: false, frame_num: 3, ..top };
    let key = |picture| slice(FIELD_IDR, picture, 0, false);
    let next = |picture, frame_num| slice(FIELD_REFERENCE, picture, frame_num, false);
    let led = vec![vec![0x09, 0x30], vec![0x06, 0x01, 0x01, 0x80], key(Picture::Top)];
    let cases = [
        ("a frame", with_pps(&[0]), vec![key(Picture::Frame)], Coded::Frame),
        ("a top field", with_pps(&[0]), vec![key(Picture::Top)], Coded::Field(top)),
        ("behind a delimiter and an SEI", with_pps(&[0]), led, Coded::Field(top)),
        (
            "two top fields",
            with_pps(&[0]),
            vec![key(Picture::Top), next(Picture::Top, 0)],
            Coded::Field(top),
        ),
        (
            "both fields",
            with_pps(&[0]),
            vec![key(Picture::Top), next(Picture::Bottom, 0)],
            Coded::BothFields,
        ),
        (
            "a top field in data partitions",
            with_pps(&[0]),
            vec![
                key(Picture::Top),
                vec![0x43, 0x84, 0xa1, 0xd5, 0xaa, 0x80],
                vec![0x44, 0xa5, 0x5a],
            ],
            Coded::Field(top),
        ),
        (
            "the last of many picture sets",
            with_pps(&[1, 2, 3, 4, 5, 6, 7, 8, 0]),
            vec![next(Picture::Bottom, 3)],
            Coded::Field(bottom),
        ),
        ("a set not in the record", with_pps(&[1]), vec![key(Picture::Top)], Coded::Unknown),
        ("no record", FieldSets::default(), vec![key(Picture::Top)], Coded::Unknown),
    ];
    for (name, sets, nals, expected) in cases {
        assert_eq!(coded(&sets, &nals), expected, "{name}");
    }
}

#[test]
fn only_neighbouring_fields_of_opposite_parity_that_agree_in_reference_and_frame_number_pair() {
    use Picture::{Bottom, Frame, Top};
    const FIRST: (bool, bool) = (true, false);
    const SECOND: (bool, bool) = (false, true);
    const WHOLE: (bool, bool) = (false, false);
    let key = |picture| vec![slice(FIELD_IDR, picture, 0, false)];
    let next = |picture, frame_num| vec![slice(FIELD_REFERENCE, picture, frame_num, false)];
    let resetting = |picture, frame_num| vec![slice(FIELD_REFERENCE, picture, frame_num, true)];
    let unreferenced = vec![slice(FIELD_UNREFERENCED, Bottom, 3, false)];
    let both = [next(Top, 2), next(Bottom, 2)].concat();
    let cases = [
        ("a key pair", vec![key(Top), next(Bottom, 0)], vec![FIRST, SECOND]),
        (
            "a pair behind a lone field",
            vec![next(Top, 1), next(Top, 2), next(Bottom, 2)],
            vec![FIRST, FIRST, SECOND],
        ),
        ("one that is no reference", vec![next(Top, 3), unreferenced], vec![FIRST, FIRST]),
        ("another frame number", vec![next(Top, 3), next(Bottom, 4)], vec![FIRST, FIRST]),
        ("number 0 behind a reset", vec![resetting(Top, 5), next(Bottom, 0)], vec![FIRST, SECOND]),
        ("one parity", vec![next(Top, 3), next(Top, 3)], vec![FIRST, FIRST]),
        ("an idr second", vec![next(Top, 0), key(Bottom)], vec![FIRST, FIRST]),
        ("a reset second", vec![next(Top, 3), resetting(Bottom, 3)], vec![FIRST, FIRST]),
        (
            "a frame between",
            vec![next(Top, 1), next(Frame, 1), next(Bottom, 1)],
            vec![FIRST, WHOLE, FIRST],
        ),
        (
            "both fields in one unit between",
            vec![next(Top, 1), both, next(Bottom, 1)],
            vec![FIRST, WHOLE, FIRST],
        ),
    ];
    let sets = FieldSets::of(&avcc(4, &[&field_sps(None)], &[&h264_pps(0)]));
    for (name, units, expected) in cases {
        let mut pairing = Pairing::default();
        let facts = units.iter().map(|nals| pairing.next(coded(&sets, nals)));
        assert_eq!(
            facts.map(|facts| (facts.field, facts.second_field)).collect::<Vec<_>>(),
            expected,
            "{name}"
        );
    }
}
