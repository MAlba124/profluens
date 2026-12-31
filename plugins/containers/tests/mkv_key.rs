//! One key read alone at its cue, `mkv::key`.
#![cfg(all(feature = "mkv_demux", feature = "mkv_mux"))]
// Test fixtures allocate freely.
#![allow(clippy::disallowed_methods)]

use std::sync::Arc;

use profluens_containers::mkv::ebml::{self, id};
use profluens_containers::mkv::encoding::Step as Coded;
use profluens_containers::mkv::key::{KEY_MAX, KeyBuf, KeyError, KeyRead};
use profluens_containers::mkv::{Coding, Cue, Cues, MatroskaWriter, Parsed, Refusal, TrackConfig};
use profluens_core::fetch::{Need, drive_slice_log};

const MS: u64 = 1_000_000;
const VIDEO: u64 = 1;
const SOUND: u64 = 2;

/// What a cue says of the place of a block that lies at the given one.
type Placing = fn(u64) -> Option<u64>;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Simple,
    /// A BlockGroup with its duration ahead of the Block.
    Group,
}

struct Block {
    track: u64,
    rel: i16,
    key: bool,
    kind: Kind,
    data: Vec<u8>,
}

fn key(rel: i16, data: &[u8]) -> Block {
    Block { track: VIDEO, rel, key: true, kind: Kind::Simple, data: data.to_vec() }
}

fn delta(rel: i16) -> Block {
    Block { key: false, ..key(rel, &[9; 700]) }
}

fn sound(rel: i16) -> Block {
    Block { track: SOUND, ..key(rel, &[5; 300]) }
}

fn grouped(block: Block) -> Block {
    Block { kind: Kind::Group, ..block }
}

fn picture(fill: u8, len: usize) -> Vec<u8> {
    (0..len).map(|at| fill ^ (at % 251) as u8).collect()
}

/// A file of Clusters behind some octets of a head, and a cue for every video key in it.
struct Film {
    bytes: Vec<u8>,
    cues: Vec<Cue>,
    coding: Coding,
}

impl Film {
    fn of(clusters: &[(u64, Vec<Block>)]) -> Film {
        let (mut bytes, mut cues) = (vec![0u8; 100], Vec::new());
        for (at, blocks) in clusters {
            let mut body = Vec::new();
            ebml::write_uint(&mut body, id::TIMESTAMP, *at);
            for block in blocks {
                if block.key && block.track == VIDEO {
                    cues.push(Cue {
                        time_ns: (*at as i64 + i64::from(block.rel)) as u64 * MS,
                        track: VIDEO,
                        byte: bytes.len() as u64,
                        duration_ns: None,
                        relative: Some(body.len() as u64),
                    });
                }
                let mut own = vec![0x80 | block.track as u8];
                own.extend_from_slice(&block.rel.to_be_bytes());
                let simple = block.kind == Kind::Simple;
                own.push(if simple && block.key { 0x80 } else { 0 });
                own.extend_from_slice(&block.data);
                if simple {
                    ebml::write_binary(&mut body, id::SIMPLE_BLOCK, &own);
                    continue;
                }
                let mut group = Vec::new();
                ebml::write_uint(&mut group, id::BLOCK_DURATION, 40);
                ebml::write_binary(&mut group, id::BLOCK, &own);
                if !block.key {
                    ebml::write_binary(&mut group, id::REFERENCE_BLOCK, &[0xD8]);
                }
                ebml::write_binary(&mut body, id::BLOCK_GROUP, &group);
            }
            ebml::write_binary(&mut bytes, id::CLUSTER, &body);
        }
        Film { bytes, cues, coding: Coding::default() }
    }

    fn placed(mut self, place: Placing) -> Film {
        for cue in &mut self.cues {
            cue.relative = cue.relative.and_then(place);
        }
        self
    }

    fn parsed(&self) -> Parsed {
        let sound = TrackConfig::audio(SOUND, "S_TEXT/UTF8", Vec::new(), 0.0, 0, 0);
        let mut writer = MatroskaWriter::new(vec![TrackConfig::vp8(VIDEO, 320, 240), sound]);
        let mut head = Vec::new();
        writer.write_header(&mut head).expect("a head");
        let mut parsed = Parsed::of(&head).expect("its tracks");
        parsed.tracks[0].coding = self.coding.clone();
        parsed.cues = Arc::new(Cues::of(&self.cues));
        assert_eq!(parsed.tick, MS);
        parsed
    }

    fn read(&self, at_ms: u64) -> Result<(Vec<u8>, Vec<Need>), KeyError> {
        read_track(&self.parsed(), &self.bytes, VIDEO, at_ms, &mut KeyBuf::default())
    }
}

fn read_track(
    parsed: &Parsed,
    file: &[u8],
    track: u64,
    at_ms: u64,
    buf: &mut KeyBuf,
) -> Result<(Vec<u8>, Vec<Need>), KeyError> {
    let mut reads = Vec::new();
    drive_slice_log(&mut KeyRead::new(parsed, track, at_ms * MS, buf)?, file, &mut reads)?;
    Ok((buf.frame().to_vec(), reads))
}

/// Two keys in the first Cluster with sound and other pictures around them, one in the second.
fn film(kind: Kind) -> Film {
    let of = |block: Block| if kind == Kind::Group { grouped(block) } else { block };
    let first = vec![
        of(sound(0)),
        of(key(0, &picture(1, 9_000))),
        of(delta(40)),
        of(sound(60)),
        of(key(2_000, &picture(2, 20_000))),
        of(delta(2_040)),
    ];
    Film::of(&[(0, first), (4_000, vec![of(key(0, &picture(3, 30))), of(delta(40))])])
}

#[test]
fn each_key_is_read_whatever_its_cue_says_of_its_place() {
    let places: [(&str, Placing); 5] = [
        ("placed", Some),
        ("one octet off", |place| Some(place + 1)),
        ("the first block for all", |_| Some(3)),
        ("past the Cluster", |_| Some(1 << 30)),
        ("no place", |_| None),
    ];
    for kind in [Kind::Simple, Kind::Group] {
        for (what, place) in places {
            let film = film(kind).placed(place);
            for (at_ms, want) in
                [(0, picture(1, 9_000)), (2_000, picture(2, 20_000)), (4_000, picture(3, 30))]
            {
                let got = film.read(at_ms).map(|(frame, _)| frame);
                assert_eq!(got, Ok(want), "{what} at {at_ms} ms");
            }
        }
    }
}

#[test]
fn a_placed_key_costs_the_cluster_head_its_first_octets_and_the_rest_once() {
    let film = film(Kind::Simple);
    let (_, reads) = film.read(2_000).expect("the second key of the Cluster");
    let place = film.cues[1].byte + film.cues[1].relative.expect("placed");
    let lens: Vec<usize> = reads.iter().map(|need| need.len).collect();
    assert_eq!(reads.len(), 3, "{reads:?}");
    assert_eq!(lens[..2], [4_096, 4_096]);
    assert!(reads[1].at.abs_diff(place) < 16, "{reads:?}");
    assert_eq!(reads[2].at, reads[1].at + 4_096, "nothing is read twice");
    assert!((20_000 - 4_096..20_016 - 4_096).contains(&lens[2]), "{reads:?}");
}

#[test]
fn one_buffer_serves_one_key_after_another() {
    let film = film(Kind::Simple);
    let (parsed, mut buf) = (film.parsed(), KeyBuf::default());
    for (at_ms, want) in [(2_000, picture(2, 20_000)), (4_000, picture(3, 30))] {
        let got = read_track(&parsed, &film.bytes, VIDEO, at_ms, &mut buf);
        assert_eq!(got.map(|(frame, _)| frame), Ok(want));
    }
    assert!(read_track(&parsed, &film.bytes, VIDEO, 1, &mut buf).is_err());
    assert!(buf.frame().is_empty(), "a failed read leaves no picture of the one before");
}

#[test]
fn a_content_encoding_is_undone() {
    let mut film = film(Kind::Simple).placed(Some);
    film.coding.frames = vec![Coded::Strip(vec![0, 0, 1])];
    let (frame, _) = film.read(4_000).expect("the key");
    assert_eq!(frame, [&[0, 0, 1][..], &picture(3, 30)].concat());
    film.coding.refused = Some(Refusal::Encrypted);
    assert_eq!(film.read(4_000), Err(KeyError::Refused(Refusal::Encrypted)));
}

#[test]
fn a_picture_past_the_limit_is_told_of_and_one_of_the_limit_is_read() {
    let of = |len: usize| Film::of(&[(0, vec![key(0, &vec![7; len])])]);
    assert_eq!(of(KEY_MAX).read(0).map(|(frame, _)| frame.len()), Ok(KEY_MAX));
    for len in [KEY_MAX + 1, KEY_MAX + 10_000] {
        let read = of(len).read(0);
        assert!(matches!(read, Err(KeyError::TooLarge { .. })), "{len}: {:?}", read.map(|_| ()));
    }
}

#[test]
fn a_time_or_a_file_without_the_key_has_none() {
    let whole = film(Kind::Simple);
    let parsed = whole.parsed();
    let read = |file: &[u8], track: u64, at_ms: u64| {
        read_track(&parsed, file, track, at_ms, &mut KeyBuf::default()).map(|_| ())
    };
    assert_eq!(read(&whole.bytes, VIDEO, 1_000), Err(KeyError::NotCued), "between two cues");
    assert_eq!(read(&whole.bytes, SOUND, 0), Err(KeyError::NotCued), "a track without cues");
    assert_eq!(read(&whole.bytes, 9, 0), Err(KeyError::NotCued), "no such track");
    let second = whole.cues[1].byte as usize + whole.cues[1].relative.expect("placed") as usize;
    for cut in [0, 102, second, second + 40, second + 10_000] {
        assert_eq!(read(&whole.bytes[..cut], VIDEO, 2_000), Err(KeyError::Missing), "cut at {cut}");
    }
    let mut moved = film(Kind::Simple);
    moved.cues[1].time_ns += 500 * MS;
    assert_eq!(moved.read(2_500), Err(KeyError::Missing), "a cue no key has the time of");
    moved.cues[1].byte += 1;
    assert_eq!(moved.read(2_500), Err(KeyError::Missing), "a cue that names no Cluster");
}
