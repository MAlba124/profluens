#![allow(clippy::disallowed_methods)]

use super::*;
use crate::fixture::annexb;

fn joined(nals: &[Vec<u8>]) -> (Vec<u8>, Vec<(usize, usize)>) {
    let au = annexb(&nals.iter().map(Vec::as_slice).collect::<Vec<_>>());
    let ranges = crate::config::nal_ranges(&au).collect();
    (au, ranges)
}

#[test]
fn only_an_idr_or_a_bla_is_a_closed_key() {
    let (idr, idr_ranges) = joined(&[vec![0x09, 0x10], vec![0x65, 0x88]]);
    let (reference, reference_ranges) = joined(&[vec![0x41, 0x9a]]);

    assert!(closed_key(NalCodec::H264, &idr, &idr_ranges));
    assert!(!closed_key(NalCodec::H264, &reference, &reference_ranges));
    for (nal_type, closed) in
        [(1, false), (16, true), (17, true), (18, true), (19, true), (20, true), (21, false)]
    {
        let (unit, ranges) = joined(&[vec![35 << 1, 1], vec![nal_type << 1, 1, 0xaf]]);
        assert_eq!(closed_key(NalCodec::H265, &unit, &ranges), closed, "HEVC type {nal_type}");
    }
    assert!(!closed_key(NalCodec::H265, &[], &[]));
}

#[test]
fn the_leading_pictures_of_a_key_are_dropped_where_nothing_was_decoded_before_it() {
    const RASL: u8 = 8;
    const RADL: u8 = 6;
    const TRAIL: u8 = 1;
    const CRA: u8 = 21;
    const BLA: u8 = 16;
    const END: u8 = 36;
    type Case<'a> = (&'a str, &'a [&'a [u8]], &'a [bool]);
    let cases: [Case; 12] = [
        ("the first key", &[&[CRA], &[RASL], &[RADL], &[TRAIL]], &[false, true, false, false]),
        ("a later key", &[&[CRA], &[TRAIL], &[CRA], &[RASL]], &[false; 4]),
        ("a broken link", &[&[CRA], &[CRA], &[BLA], &[RASL]], &[false, false, false, true]),
        (
            "behind the end of a sequence",
            &[&[CRA], &[CRA, END], &[CRA], &[RASL]],
            &[false, false, false, true],
        ),
        (
            "the end of a sequence in a unit of its own",
            &[&[CRA], &[TRAIL], &[END], &[CRA], &[RASL]],
            &[false, false, false, false, true],
        ),
        (
            "the end of a sequence ahead of the key in its unit",
            &[&[CRA], &[TRAIL], &[END, CRA], &[RASL]],
            &[false, false, false, true],
        ),
        (
            "behind the end of the bitstream",
            &[&[CRA], &[TRAIL, 37], &[CRA], &[RASL]],
            &[false, false, false, true],
        ),
        (
            "an IDR behind another key",
            &[&[CRA], &[TRAIL], &[19], &[RASL]],
            &[false, false, false, true],
        ),
        ("a RASL picture others refer to", &[&[CRA], &[9]], &[false, true]),
        (
            "a broken link without RASL",
            &[&[CRA], &[TRAIL], &[17], &[RASL]],
            &[false, false, false, true],
        ),
        (
            "a broken link without leading",
            &[&[CRA], &[TRAIL], &[18], &[RASL]],
            &[false, false, false, true],
        ),
        ("no key yet", &[&[RASL], &[TRAIL]], &[false, false]),
    ];
    for (name, units, expected) in cases {
        let mut leading = Leading::default();
        let mut skips = |types: &&[u8]| {
            let nals: Vec<_> = types.iter().map(|kind| vec![kind << 1, 1, 0xaf]).collect();
            let (unit, ranges) = joined(&nals);
            leading.skips(&unit, &ranges)
        };
        let skipped: Vec<bool> = units.iter().map(&mut skips).collect();
        assert_eq!(skipped, expected, "{name}");
    }
}
