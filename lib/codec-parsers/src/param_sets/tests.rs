#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use super::*;
use crate::fixture::*;

#[test]
fn a_set_changed_ahead_of_the_first_picture_takes_the_place_of_the_one_of_its_id() {
    let mut sut = ParamSets::new(NalCodec::H264);

    sut.absorb(&annexb(&[&SPS, &PPS])).unwrap();
    sut.absorb(&annexb(&[&PPS_NEXT, &IDR])).unwrap();

    assert_eq!(sut.record(), Ok(avcc(4, &[&SPS], &[&PPS_NEXT])));
}

#[test]
fn a_stream_of_17_picture_sets_makes_a_record_of_them_all() {
    let pps: Vec<_> = (0..17).map(h264_pps).collect();
    let pps: Vec<_> = pps.iter().map(Vec::as_slice).collect();
    let mut sut = ParamSets::new(NalCodec::H264);

    sut.absorb(&annexb(&[&[&SPS[..]], &pps[..]].concat())).unwrap();

    assert_eq!(sut.record(), Ok(avcc(4, &[&SPS], &pps)));
}

#[test]
fn the_same_set_ahead_of_every_unit_never_runs_out() {
    let mut sut = ParamSets::new(NalCodec::H264);

    let absorbed: Result<Vec<()>, _> = (0..1_000).map(|_| sut.absorb(&annexb(&[&PPS]))).collect();

    assert!(absorbed.is_ok());
}

#[test]
fn a_set_that_changes_ahead_of_every_unit_takes_a_bounded_room() {
    let long = h264_pps(200);
    let mut sut = ParamSets::new(NalCodec::H264);
    sut.absorb(&annexb(&[&SPS, &PPS, &long])).unwrap();
    let held = sut.bytes.len();

    for next in [SPS_FIELDS_ALLOWED.as_slice(), &X264_SPS, &SPS].repeat(500) {
        sut.absorb(&annexb(&[next])).unwrap();
    }

    assert!(sut.bytes.len() <= 2 * held + X264_SPS.len());
    assert_eq!(sut.record(), Ok(avcc(4, &[&SPS], &[&PPS, &long])));
}

#[test]
fn a_unit_that_repeats_its_sets_without_end_is_taken() {
    let repeated = [&[&SPS[..]][..], &[&PPS[..]; 600], &[&IDR[..]]].concat();
    let mut sut = ParamSets::new(NalCodec::H264);

    sut.absorb(&annexb(&repeated)).unwrap();

    assert_eq!(sut.record(), Ok(avcc(4, &[&SPS], &[&PPS])));
}
