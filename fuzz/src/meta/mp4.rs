//! Input is a knob octet then the file. The knob is how much of the file the first read holds.

use std::borrow::Cow;

use profluens_codec_parsers::config::{NalCodec, NalKind, nal_ranges};
use profluens_containers::mkv::Reframer;
use profluens_containers::mp4::chapters::{
    self, ChapterTrack, MAX_SAMPLE_READ, MAX_SAMPLES, TextAt,
};
use profluens_containers::mp4::es::{self, Vp9Meta};
use profluens_containers::mp4::{
    MAX_MOOV, MoovExtent, locate_moov, parse_moov_tags, plain_moov, props_from_moov,
};
use profluens_core::scratch::Arena;
use profluens_tags::item;

use super::{FILE_MAX, Sunk, chapters_hold, driven, found};

/// Reads the scanner's walk to the `moov` takes before it would be going in circles.
const LOCATE_READS: usize = 4096;

pub fn fuzz(input: &[u8]) {
    let Some((&knob, file)) = input.split_first() else { return };
    let file = &file[..file.len().min(FILE_MAX)];
    located(file, file.len() * usize::from(knob) / 255);
    moov(file, file);
    for at in found(file, b"moov").filter(|&at| at >= 4) {
        moov(&file[at - 4..], file);
    }
    streams(file, knob);
}

/// The `moov` of a file as its first `cut` octets and the reads they ask for find it.
fn located(file: &[u8], cut: usize) {
    let len = file.len() as u64;
    let whole = match locate_moov(file, len) {
        MoovExtent::InPrefix { offset, len } => {
            assert!(offset + len <= file.len());
            Some((offset, len))
        }
        MoovExtent::NotFound => None,
        beyond => panic!("{beyond:?} with the whole file held"),
    };
    let (mut base, mut held) = (0usize, cut);
    for _ in 0..LOCATE_READS {
        let window = &file[base..base + held];
        match locate_moov(window, len - base as u64) {
            MoovExtent::InPrefix { offset, len } => {
                assert_eq!(Some((base + offset, len)), whole, "read from {base}");
                return;
            }
            MoovExtent::NotFound => return assert_eq!(whole, None, "read from {base}"),
            MoovExtent::Beyond { offset, len } => {
                let (from, to) = (base as u64 + offset, base as u64 + offset + len);
                assert!(to <= file.len() as u64, "a read past the file");
                assert!(to > (base + held) as u64, "a read of what was held");
                (base, held) = (from as usize, len as usize);
            }
        }
    }
    panic!("the moov was not found in {LOCATE_READS} reads");
}

fn moov(element: &[u8], file: &[u8]) {
    let scratch = Arena::default();
    // a compressed movie is no larger than the bound of a plain one and gives what it holds
    let plain = plain_moov(element).unwrap_or(Cow::Borrowed(element));
    assert!(plain.len() as u64 <= MAX_MOOV || matches!(plain, Cow::Borrowed(_)));
    if let Cow::Owned(plain) = &plain {
        assert_eq!(props_from_moov(element), props_from_moov(plain));
        assert_eq!(chapters::chapter_track(element), chapters::chapter_track(plain));
    }
    let element = &plain[..];
    let mut sunk = Sunk::new(element);
    parse_moov_tags(element, &scratch, &mut sunk);
    sunk.bounded();
    let _ = props_from_moov(element);

    let nero = chapters::chpl(element);
    assert!(nero.len() <= usize::from(u8::MAX));
    let titled: usize = nero.iter().map(|entry| entry.title.len()).sum();
    assert!(titled <= element.len());

    let track = chapters::chapter_track(element).unwrap_or_default();
    samples_hold(&track);
    chapters_hold(&item::moov_chapters(element, &track, 0));
    let mut log = Vec::new();
    let Ok(read) = driven(&mut TextAt::new(track.clone()), file, &mut log);
    assert_eq!(read.samples, track.samples);
    let most = track.samples.iter().filter(|sample| sample.len > 0).count();
    assert!(log.len() <= most, "{} reads of {most} samples", log.len());
    for (sample, octets) in read.texts() {
        assert_eq!(octets.len(), sample.len as usize);
        let from = usize::try_from(sample.at).map_or(file.len(), |at| at.min(file.len()));
        let held = &file[from..file.len().min(from.saturating_add(octets.len()))];
        assert!(octets.starts_with(held), "a sample of other octets");
        assert!(octets[held.len()..].iter().all(|&b| b == 0), "octets past the file");
    }
    chapters_hold(&item::moov_chapters(element, &read, 1 << 40));
    let shown = item::moov(element, &scratch);
    assert!(shown.tags.len() <= item::MAX_TAGS && shown.pictures.len() <= item::MAX_PICTURES);
}

fn samples_hold(track: &ChapterTrack) {
    assert!(track.samples.len() <= MAX_SAMPLES && track.bytes.is_empty());
    let mut last = 0;
    for sample in &track.samples {
        assert!(sample.start_ns >= last && sample.end_ns >= sample.start_ns, "{sample:?}");
        assert!(sample.len <= MAX_SAMPLE_READ);
        last = sample.end_ns;
    }
}

/// Sample entries out of any bytes, and an Annex B unit through lengths and back.
fn streams(file: &[u8], knob: u8) {
    let head = &file[..file.len().min(4096)];
    let word = |at: usize| {
        head.get(at..at + 4).map_or(0, |b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    };
    let meta = Vp9Meta {
        width: word(0),
        height: word(4),
        fps_milli: word(8),
        colour: word(12).to_be_bytes(),
    };
    let entries = [
        es::nal_entry(NalCodec::H264, head),
        es::nal_entry(NalCodec::H265, head),
        es::vp9_entry(head, &meta),
        es::av1_entry(head, head),
        es::av1_entry(&[], head),
    ];
    for entry in entries.iter().flatten() {
        let _ = es::codecs(entry);
    }
    assert!(head.ends_with(es::av1_sample(head)));
    let codec = if knob & 1 == 0 { NalCodec::H264 } else { NalCodec::H265 };
    let mut lengths = Vec::new();
    es::length_prefixed(codec, head, &mut lengths);
    let mut back = Vec::new();
    let units = Reframer::Nal { length_size: 4 }.reframe_into(&lengths, &mut back);
    let units = units.expect("lengths just written");
    let kept: Vec<&[u8]> = nal_ranges(units).map(|(from, to)| &units[from..to]).collect();
    let stated: Vec<&[u8]> = nal_ranges(head)
        .map(|(from, to)| &head[from..to])
        .filter(|unit| !matches!(codec.kind(unit[0]), NalKind::Vps | NalKind::Sps | NalKind::Pps))
        .filter(|unit| match codec {
            NalCodec::H264 => unit[0] & 0x1F != 9,
            NalCodec::H265 => unit[0] >> 1 & 0x3F != 35,
        })
        .collect();
    assert_eq!(kept, stated);
    assert_eq!(es::has_picture(codec, head), es::has_picture(codec, units));
}
