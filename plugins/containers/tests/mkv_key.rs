//! One key read alone at its cue, `mkv::key`.
#![cfg(all(feature = "mkv_demux", feature = "mkv_mux"))]
// Test fixtures allocate freely.
#![allow(clippy::disallowed_methods)]

use std::sync::Arc;

use profluens_containers::mkv::ebml::{self, id};
use profluens_containers::mkv::encoding::Step as Coded;
use profluens_containers::mkv::key::{KEY_MAX, KeyBuf, KeyError, KeyRead, WALK_READS};
use profluens_containers::mkv::{Coding, Cue, Cues, MatroskaWriter, Parsed, Refusal, TrackConfig};
use profluens_core::fetch::{Fetch as _, Need, Step, drive_slice_log};
use profluens_sim::prng::Prng;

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

fn element(kind: &[u8], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    ebml::write_binary(&mut out, kind, body);
    out
}

fn stamp(tick: u64) -> Vec<u8> {
    let mut out = Vec::new();
    ebml::write_uint(&mut out, id::TIMESTAMP, tick);
    out
}

/// The body of a video block.
fn video(rel: i16, flags: u8, data: &[u8]) -> Vec<u8> {
    let [high, low] = rel.to_be_bytes();
    [&[0x81, high, low, flags][..], data].concat()
}

fn simple(rel: i16, data: &[u8]) -> Vec<u8> {
    element(id::SIMPLE_BLOCK, &video(rel, 0x80, data))
}

fn group(children: &[Vec<u8>]) -> Vec<u8> {
    element(id::BLOCK_GROUP, &children.concat())
}

fn cue(at_ms: u64, relative: Option<usize>) -> Cue {
    let relative = relative.map(|relative| relative as u64);
    Cue { time_ns: at_ms * MS, track: VIDEO, byte: 100, duration_ns: None, relative }
}

/// One Cluster of the children, its Timestamp one of them.
fn cluster(children: &[Vec<u8>], cues: Vec<Cue>) -> Film {
    let bytes = [vec![0u8; 100], element(id::CLUSTER, &children.concat())].concat();
    Film { bytes, cues, coding: Coding::default() }
}

fn frame_of(film: &Film, at_ms: u64) -> Result<Vec<u8>, KeyError> {
    film.read(at_ms).map(|(frame, _)| frame)
}

/// What a read gives, how many reads it took and of how many octets.
fn cost(film: &Film, at_ms: u64) -> (Result<Vec<u8>, KeyError>, usize, usize) {
    let (parsed, mut buf, mut reads) = (film.parsed(), KeyBuf::default(), Vec::new());
    let mut read = KeyRead::new(&parsed, VIDEO, at_ms * MS, &mut buf).expect("cued");
    let got = drive_slice_log(&mut read, &film.bytes, &mut reads);
    let octets = reads.iter().map(|need| need.len).sum();
    (got.map(|()| buf.frame().to_vec()), reads.len(), octets)
}

/// A group that names another picture, so no key.
fn delta_group(rel: i16, data: &[u8]) -> Vec<u8> {
    let reference = element(id::REFERENCE_BLOCK, &[0xD8]);
    group(&[element(id::BLOCK, &video(rel, 0, data)), reference])
}

/// A Cluster of unknown size.
fn open(children: &[Vec<u8>]) -> Vec<u8> {
    let mut out = id::CLUSTER.to_vec();
    ebml::write_unknown_size(&mut out);
    [out, children.concat()].concat()
}

/// `data` as a zlib stream of one stored block.
fn zlib(data: &[u8]) -> Vec<u8> {
    let len = data.len() as u16;
    let sum = profluens_containers::inflate::adler32(data);
    let head = [&[0x78, 0x01, 0x01][..], &len.to_le_bytes(), &(!len).to_le_bytes()].concat();
    [&head[..], data, &sum.to_be_bytes()].concat()
}

/// At most `len` zeros as a zlib stream of one block of fixed codes, its checksum wrong.
fn zeros(len: usize) -> Vec<u8> {
    let (mut bits, mut count, mut out) = (0b011u32, 3, vec![0x78, 0x01]);
    let mut put = |code: u32, width: u32| {
        bits |= code << count;
        count += width;
        while count >= 8 {
            out.push(bits as u8);
            (bits, count) = (bits >> 8, count - 8);
        }
    };
    put(0b0000_1100, 8); // a zero, the code 0x30 from its top bit down
    for _ in 0..len / 258 {
        put(0b1010_0011, 8); // the length 258, the code 0xC5 from its top bit down
        put(0, 5); // one octet back
    }
    put(0, 7 + 7);
    out
}

#[test]
fn a_segment_size_too_small_hides_no_key() {
    let film = film(Kind::Simple);
    let mut parsed = film.parsed();
    let read = |parsed: &Parsed| {
        let got = read_track(parsed, &film.bytes, VIDEO, 4_000, &mut KeyBuf::default());
        got.map(|(frame, _)| frame)
    };
    for end in [0, film.cues[2].byte - 1, film.cues[2].byte, film.cues[2].byte + 30] {
        parsed.segment_end = Some(end);
        assert_eq!(read(&parsed), Ok(picture(3, 30)), "a Segment that ends at {end}");
    }
}

#[test]
fn a_block_that_runs_past_its_cluster_is_no_key() {
    let body = video(500, 0x80, &picture(1, 9_000));
    for longer in [1, 720, KEY_MAX] {
        let mut block = id::SIMPLE_BLOCK.to_vec();
        ebml::write_size_fixed(&mut block, (body.len() + longer) as u64, 4);
        block.extend_from_slice(&body);
        for place in [None, Some(stamp(0).len())] {
            let mut film = cluster(&[stamp(0), block.clone()], vec![cue(500, place)]);
            film.bytes.resize(film.bytes.len() + KEY_MAX + 1, 6);
            let got = film.read(500).map(|(frame, _)| frame.len());
            assert_eq!(got, Err(KeyError::Missing), "{longer} octets longer, placed at {place:?}");
        }
    }
}

#[test]
fn a_zlib_key_is_inflated_and_a_damaged_one_leaves_no_picture() {
    let of = |stored: &[u8]| {
        let mut film = Film::of(&[(0, vec![key(0, stored)])]);
        film.coding.frames = vec![Coded::Zlib];
        film
    };
    assert_eq!(frame_of(&of(&zlib(&picture(4, 900))), 0), Ok(picture(4, 900)));
    let mut long = zlib(&picture(4, 900));
    let last = long.len() - 1;
    long[last] ^= 1;
    // the zeros are longer than what is stored, so stale offsets would show some of them
    for stored in [zeros(5_000), long] {
        let (film, mut buf) = (of(&stored), KeyBuf::default());
        let got = read_track(&film.parsed(), &film.bytes, VIDEO, 0, &mut buf);
        assert!(matches!(got, Err(KeyError::Undecoded(_))), "{got:?}");
        assert!(buf.frame().is_empty(), "{} octets of a failed read", buf.frame().len());
    }
}

#[test]
fn a_key_that_decodes_past_the_limit_is_too_large_with_no_size_told() {
    let mut film = Film::of(&[(0, vec![key(0, &vec![7; KEY_MAX - 1])])]);
    film.coding.frames = vec![Coded::Strip(vec![0; 3])];
    assert_eq!(film.read(0).map(|_| ()), Err(KeyError::TooLarge { len: None }), "a prefix");
    let mut film = Film::of(&[(0, vec![key(0, &zeros(KEY_MAX + 1_000))])]);
    film.coding.frames = vec![Coded::Zlib];
    assert_eq!(film.read(0).map(|_| ()), Err(KeyError::TooLarge { len: None }), "inflated");
}

#[test]
fn of_keys_a_tick_apart_each_is_found_by_its_time() {
    let blocks = || vec![key(0, &[1; 90]), key(1, &[2; 90]), key(2, &[3; 90])];
    for place in [(|_| None) as Placing, Some] {
        let film = Film::of(&[(0, blocks())]).placed(place);
        for at_ms in 0..3 {
            assert_eq!(frame_of(&film, at_ms), Ok(vec![at_ms as u8 + 1; 90]), "at {at_ms} ms");
        }
    }
}

#[test]
fn a_cue_rounded_a_tick_off_still_has_its_key() {
    let first = [stamp(0), simple(0, &[1; 90]), element(id::VOID, &[0; 9_000])].concat();
    for (rel, at_ms) in [(499, 500), (501, 500)] {
        for kind in [Kind::Simple, Kind::Group] {
            let block = match kind {
                Kind::Simple => simple(rel, &picture(2, 9_000)),
                Kind::Group => group(&[element(id::BLOCK, &video(rel, 0, &picture(2, 9_000)))]),
            };
            let of = |place| {
                let children = [first.clone(), block.clone(), simple(900, &[3; 90])];
                cluster(&children, vec![cue(at_ms, place)])
            };
            let (frame, reads) = of(Some(first.len())).read(at_ms).expect("the placed key");
            assert_eq!((frame, reads.len()), (picture(2, 9_000), 3), "{reads:?}");
            assert_eq!(frame_of(&of(None), at_ms), Ok(picture(2, 9_000)), "no place");
            assert_eq!(frame_of(&of(Some(3)), at_ms), Ok(picture(2, 9_000)), "a wrong place");
        }
    }
    let both = [stamp(0), simple(499, &[1; 90]), simple(501, &[2; 90])];
    assert_eq!(frame_of(&cluster(&both, vec![cue(500, None)]), 500), Ok(vec![1; 90]), "the first");
    let film = cluster(&[stamp(0), simple(498, &[1; 90])], vec![cue(500, None)]);
    assert_eq!(frame_of(&film, 500), Err(KeyError::Missing), "two ticks off");
}

#[test]
fn a_key_near_the_time_yields_to_one_of_a_later_cue_and_a_near_delta_to_a_near_key() {
    let mut film = Film::of(&[(0, vec![key(501, &[1; 90])]), (0, vec![key(500, &[2; 90])])]);
    film = film.placed(|_| None);
    film.cues[0].time_ns = 500 * MS;
    assert_eq!(frame_of(&film, 500), Ok(vec![2; 90]));

    let clusters = [vec![grouped(delta(501)), sound(501)], vec![key(501, &[2; 90])]];
    let mut film = Film::of(&clusters.map(|blocks| (0, blocks)));
    let second = Cue { time_ns: 500 * MS, relative: None, ..film.cues[0] };
    film.cues = vec![Cue { byte: 100, ..second }, second];
    assert_eq!(frame_of(&film, 500), Ok(vec![2; 90]), "the second pass goes on at the next cue");
}

#[test]
fn a_timestamp_far_into_its_cluster_is_found_ahead_of_the_place() {
    let void = element(id::VOID, &[0; 5_000]);
    let first = void.len() + stamp(0).len();
    let children = [void, stamp(0), simple(0, &[1; 90]), simple(2_000, &[2; 90])];
    let film = cluster(&children, vec![cue(0, Some(first)), cue(2_000, Some(first))]);
    assert_eq!(frame_of(&film, 0), Ok(vec![1; 90]));
    assert_eq!(frame_of(&film, 2_000), Ok(vec![2; 90]), "the place is that of another key");
}

#[test]
fn a_cluster_without_a_timestamp_ahead_of_its_blocks_has_its_placed_key() {
    let (other, own) = (simple(0, &[1; 90]), simple(40, &[2; 90]));
    let place = Some(other.len());
    let none = [other.clone(), own.clone()];
    let late = [other, own, stamp(4_000)];
    for children in [&none[..], &late] {
        assert_eq!(frame_of(&cluster(children, vec![cue(4_040, place)]), 4_040), Ok(vec![2; 90]));
        let unplaced = cluster(children, vec![cue(4_040, None)]);
        assert_eq!(frame_of(&unplaced, 4_040), Err(KeyError::Missing), "no time to tell it by");
    }
}

#[test]
fn a_key_before_zero_is_that_of_a_cue_at_zero_unless_one_lies_there() {
    let (before, own) = (simple(-40, &[1; 90]), simple(0, &[2; 90]));
    let place = Some(stamp(0).len());
    for place in [None, place] {
        let both = cluster(&[stamp(0), before.clone(), own.clone()], vec![cue(0, place)]);
        assert_eq!(frame_of(&both, 0), Ok(vec![2; 90]), "placed at {place:?}");
        let alone = cluster(&[stamp(0), before.clone(), simple(80, &[3; 90])], vec![cue(0, place)]);
        assert_eq!(frame_of(&alone, 0), Ok(vec![1; 90]), "placed at {place:?}");
    }
}

#[test]
fn additions_count_for_nothing_and_a_large_picture_is_told_by_its_own_size() {
    let of = |len: usize, more: &[Vec<u8>]| {
        let block = element(id::BLOCK, &video(0, 0, &vec![7; len]));
        let children = [&[block][..], more].concat();
        let blocks = [stamp(0), group(&children), simple(0, &[8; 90])];
        cluster(&blocks, vec![cue(0, None)])
    };
    let additions = element(id::BLOCK_ADDITIONS, &vec![0; 400_000]);
    let reference = element(id::REFERENCE_BLOCK, &[0xD8]);
    let read = |film: &Film| {
        film.read(0).map(|(frame, reads)| (frame.len(), reads.iter().map(|need| need.len).sum()))
    };
    let (len, asked): (usize, usize) =
        read(&of(3_900_000, std::slice::from_ref(&additions))).expect("a key");
    assert_eq!(len, 3_900_000);
    assert!(asked < 3_900_000 + 5 * 4_096, "{asked} octets, the additions are not read");
    let large = KEY_MAX + 1;
    let told = Err(KeyError::TooLarge { len: Some(large as u64) });
    assert_eq!(read(&of(large, std::slice::from_ref(&additions))), told);
    let delta = of(large, &[additions, reference]);
    assert_eq!(read(&delta).map(|(len, _)| len), Ok(90), "a large delta is passed over");
}

#[test]
fn a_block_far_into_its_group_is_found() {
    let additions = element(id::BLOCK_ADDITIONS, &[0; 10_000]);
    let block = |rel: i16, fill: u8| element(id::BLOCK, &video(rel, 0, &[fill; 90]));
    let other = group(&[additions.clone(), block(0, 1)]);
    let own = group(&[additions.clone(), block(500, 2), additions]);
    let place = stamp(0).len() + other.len();
    for place in [None, Some(place)] {
        let film = cluster(&[stamp(0), other.clone(), own.clone()], vec![cue(500, place)]);
        assert_eq!(frame_of(&film, 500), Ok(vec![2; 90]), "placed at {place:?}");
    }
}

#[test]
fn a_delta_group_at_the_time_of_the_key_is_passed_over() {
    let mut film = Film::of(&[(
        0,
        vec![
            grouped(delta(500)),
            grouped(Block { key: false, ..key(500, &picture(1, 9_000)) }),
            grouped(key(500, &picture(2, 9_000))),
        ],
    )]);
    let ahead = Some(stamp(0).len() as u64);
    for place in [film.cues[0].relative, ahead, None] {
        film.cues[0].relative = place;
        assert_eq!(frame_of(&film, 500), Ok(picture(2, 9_000)), "placed at {place:?}");
    }
}

#[test]
fn a_laced_key_is_its_first_frame() {
    let (one, two, three) = (picture(1, 800), picture(2, 500), picture(3, 1_000));
    let frames = [&one[..], &two, &three].concat();
    let laces: [(&str, u8, Vec<u8>, &[u8]); 5] = [
        ("one of Xiph", 0x02, vec![0], &one),
        ("one of fixed size", 0x04, vec![0], &one),
        ("Xiph", 0x02, vec![2, 0xFF, 0xFF, 0xFF, 35, 0xFF, 245], &frames),
        ("EBML", 0x06, vec![2, 0x43, 0x20, 0x5E, 0xD3], &frames),
        ("fixed size", 0x04, vec![1], &[&one[..], &picture(4, 800)].concat()),
    ];
    for (what, flags, sizes, frames) in laces {
        let data = [&sizes[..], frames].concat();
        let blocks = [
            element(id::SIMPLE_BLOCK, &video(0, 0x80 | flags, &data)),
            group(&[element(id::BLOCK, &video(0, flags, &data))]),
        ];
        for block in blocks {
            for place in [None, Some(stamp(0).len())] {
                let film = cluster(&[stamp(0), block.clone()], vec![cue(0, place)]);
                assert_eq!(frame_of(&film, 0), Ok(one.clone()), "{what} placed at {place:?}");
            }
        }
    }
    let broken = element(id::SIMPLE_BLOCK, &video(0, 0x82, &[1, 200, 7]));
    let film = cluster(&[stamp(0), broken, simple(0, &one)], vec![cue(0, None)]);
    assert_eq!(frame_of(&film, 0), Ok(one), "a lace past its block costs that block alone");
}

#[test]
fn each_cue_of_a_time_is_followed() {
    let mut film = film(Kind::Simple);
    let right = film.cues[1];
    let wrong = [film.cues[2].byte, right.byte + 1, 1 << 40];
    for (nth, byte) in wrong.into_iter().enumerate() {
        film.cues.insert(1 + nth, Cue { byte, ..right });
        assert_eq!(frame_of(&film, 2_000), Ok(picture(2, 20_000)), "behind {} others", nth + 1);
    }
    let small = cluster(&[stamp(0), simple(0, &[1; 90])], vec![cue(500, None); 10_000]);
    assert_eq!(cost(&small, 500).0, Err(KeyError::Exhausted), "each takes a read");
    let cues = vec![Cue { byte: film.cues[0].byte, time_ns: 70 * MS, ..right }; 10_000];
    let film = Film { cues, ..film };
    let (parsed, mut buf, mut reads) = (film.parsed(), KeyBuf::default(), Vec::new());
    let mut read = KeyRead::new(&parsed, VIDEO, 70 * MS, &mut buf).expect("cued");
    let got = drive_slice_log(&mut read, &film.bytes, &mut reads);
    assert_eq!(got, Err(KeyError::Exhausted));
    assert!(reads.len() <= WALK_READS as usize, "{} reads for all cues together", reads.len());
}

#[test]
fn a_cluster_of_unknown_size_ends_at_the_next() {
    let first = open(&[stamp(0), simple(0, &[1; 90]), simple(500, &[2; 90])]);
    let second = open(&[stamp(0), simple(700, &[3; 90])]);
    let bytes = [vec![0; 100], first, second].concat();
    let cues = [500, 700].map(|at_ms| cue(at_ms, None)).to_vec();
    let film = Film { bytes, cues, coding: Coding::default() };
    assert_eq!(frame_of(&film, 500), Ok(vec![2; 90]));
    assert_eq!(frame_of(&film, 700), Err(KeyError::Missing), "it lies in the next Cluster");
}

#[test]
fn a_walk_out_of_reads_says_so_and_falls_back_to_a_key_near_the_time() {
    let filler = element(id::VOID, &[0; 4_090]);
    let long = |head: &[Vec<u8>], last: &[u8]| {
        let mut children = head.to_vec();
        children.resize(WALK_READS as usize + 100, filler.clone());
        children.push(last.to_vec());
        cluster(&children, vec![cue(500, None)])
    };
    let run = |film: &Film| {
        let (parsed, mut buf, mut reads) = (film.parsed(), KeyBuf::default(), Vec::new());
        let mut read = KeyRead::new(&parsed, VIDEO, 500 * MS, &mut buf).expect("cued");
        let got = drive_slice_log(&mut read, &film.bytes, &mut reads);
        assert!(reads.len() <= WALK_READS as usize, "{} reads", reads.len());
        got.map(|()| buf.frame().to_vec())
    };
    let own = simple(500, &[2; 90]);
    assert_eq!(run(&long(&[stamp(0)], &own)), Err(KeyError::Exhausted));
    let near = [stamp(0), simple(501, &picture(1, 9_000))];
    assert_eq!(run(&long(&near, &own)), Ok(picture(1, 9_000)));
}

#[test]
fn every_key_of_a_seeded_film_is_found_by_its_time() {
    let sizes = [0, 1, 40, 700, 4_000, 4_070, 4_085, 4_096, 9_000];
    let reference = element(id::REFERENCE_BLOCK, &[0xD8]);
    for seed in 0..300 {
        let mut prng = Prng::new(seed);
        let size = |prng: &mut Prng| sizes[prng.below(sizes.len() as u64) as usize];
        let (mut children, mut at, mut keys) = (vec![stamp(1_000)], stamp(1_000).len(), Vec::new());
        for nth in 0..prng.range(4, 40) as i16 {
            let (rel, len, key) = (nth * 10, size(&mut prng), prng.chance(30));
            let data = picture(nth as u8, len);
            let child = if prng.chance(50) {
                element(id::SIMPLE_BLOCK, &video(rel, if key { 0x80 } else { 0 }, &data))
            } else {
                let mut parts = vec![element(id::BLOCK, &video(rel, 0, &data))];
                for _ in 0..prng.below(3) {
                    let more = element(id::BLOCK_ADDITIONS, &vec![0; size(&mut prng)]);
                    parts.insert(prng.below(parts.len() as u64 + 1) as usize, more);
                }
                if !key {
                    let at = prng.below(parts.len() as u64 + 1) as usize;
                    parts.insert(at, reference.clone());
                }
                group(&parts)
            };
            if key {
                keys.push((1_000 + rel as u64, at, data));
            }
            at += child.len();
            children.push(child);
            if prng.chance(20) {
                children.push(element(id::VOID, &vec![0; size(&mut prng)]));
                at += children.last().map_or(0, Vec::len);
            }
        }
        let cues = keys.iter().map(|&(at_ms, place, _)| {
            let wrong = prng.below(at as u64) as usize;
            cue(at_ms, [None, Some(place), Some(keys[0].1), Some(wrong)][prng.below(4) as usize])
        });
        let film = cluster(&children, cues.collect());
        for (at_ms, _, data) in &keys {
            assert_eq!(frame_of(&film, *at_ms).as_ref(), Ok(data), "seed {seed} at {at_ms} ms");
        }
    }
}

#[test]
fn a_block_cut_by_the_end_of_the_file_is_not_read_for_each_cue_anew() {
    for place in [None, Some(stamp(0).len())] {
        let blocks = [stamp(0), simple(500, &vec![7; KEY_MAX - 100])];
        let mut film = cluster(&blocks, vec![cue(500, place); 10_000]);
        film.bytes.truncate(film.bytes.len() - 1);
        let (got, reads, octets) = cost(&film, 500);
        assert_eq!(got, Err(KeyError::Exhausted), "placed at {place:?}");
        assert!(reads < 20 && octets < 6 * KEY_MAX, "{reads} reads of {octets} octets");
        film.cues.truncate(1);
        assert_eq!(cost(&film, 500).0, Err(KeyError::Missing), "one cue placed at {place:?}");
    }
}

#[test]
fn blocks_read_in_vain_are_bounded_in_both_passes() {
    let of = |rels: &[i16], len: usize| {
        let deltas = rels.iter().map(|&rel| delta_group(rel, &vec![7; len]));
        let blocks: Vec<_> = std::iter::once(stamp(0)).chain(deltas).collect();
        cluster(&blocks, vec![cue(500, None); 10_000])
    };
    // the second pass has as much to spend as the first, a first one that only looks takes 16 MB
    for (rels, most) in [(&[500][..], 6), (&[501], 10), (&[501, 500], 12)] {
        let (got, reads, octets) = cost(&of(rels, KEY_MAX - 100), 500);
        assert_eq!(got, Err(KeyError::Exhausted), "deltas at {rels:?}");
        assert!(octets < most * KEY_MAX, "deltas at {rels:?} take {octets} octets");
        assert!(reads <= WALK_READS as usize, "deltas at {rels:?} take {reads} reads");
    }
    // each takes a read of its start and one of its rest
    let (got, reads, _) = cost(&of(&[500], 5_000), 500);
    assert_eq!(got, Err(KeyError::Exhausted));
    assert!(reads <= WALK_READS as usize, "{reads} reads");
}

#[test]
fn a_near_key_is_read_whatever_the_first_pass_spent() {
    let near = simple(501, &picture(1, 9_000));
    let deltas = vec![delta_group(500, &vec![7; KEY_MAX - 100]); 6];
    let film = cluster(&[vec![stamp(0), near.clone()], deltas].concat(), vec![cue(500, None)]);
    let (got, _, octets) = cost(&film, 500);
    assert_eq!(got, Ok(picture(1, 9_000)), "behind large deltas");
    assert!(octets < 6 * KEY_MAX, "{octets} octets");

    // the reads end inside the group of a Block that lies in the buffer
    let mut parts = vec![element(id::BLOCK, &video(500, 0, &[7; 9_000]))];
    parts.resize(WALK_READS as usize + 100, element(id::VOID, &[0; 4_090]));
    let film = cluster(&[stamp(0), near.clone(), group(&parts)], vec![cue(500, None)]);
    let (got, reads, _) = cost(&film, 500);
    assert_eq!(got, Ok(picture(1, 9_000)), "behind an endless group");
    assert!(reads <= WALK_READS as usize, "{reads} reads");

    // met with the last reads there are, it has some left
    let filler = element(id::VOID, &[0; 4_090]);
    let most = WALK_READS as usize;
    let (mut met, mut unmet) = (0, 0);
    for ahead in (most - 70..most - 58).chain(most - 6..most + 2) {
        let mut blocks = vec![stamp(0)];
        blocks.resize(ahead, filler.clone());
        let place = 100 + 12 + blocks.iter().map(Vec::len).sum::<usize>() as u64;
        blocks.extend([near.clone(), filler.clone()]);
        let film = cluster(&blocks, vec![cue(500, None)]);
        let (parsed, mut buf, mut reads) = (film.parsed(), KeyBuf::default(), Vec::new());
        let mut read = KeyRead::new(&parsed, VIDEO, 500 * MS, &mut buf).expect("cued");
        let got = drive_slice_log(&mut read, &film.bytes, &mut reads);
        assert!(reads.len() <= most, "{} reads", reads.len());
        // the last octets of a window may show less of it than tells it apart
        let seen = reads.iter().any(|need| (need.at..need.at + 4_000).contains(&place));
        assert_eq!(got.is_ok(), seen, "{ahead} elements ahead");
        (met, unmet) = (met + usize::from(seen), unmet + usize::from(!seen));
    }
    assert!(met > 0 && unmet > 0, "{met} met, {unmet} not");
}

#[test]
fn a_block_that_is_no_key_at_the_time_of_one_is_passed_over() {
    let reference = element(id::REFERENCE_BLOCK, &[0xD8]);
    let block = |fill: u8| element(id::BLOCK, &video(500, 0, &[fill; 90]));
    // a child that runs past its group and not past the Cluster
    let mut broken = id::VOID.to_vec();
    ebml::write_size(&mut broken, 120);
    let others = [
        ("a delta SimpleBlock", element(id::SIMPLE_BLOCK, &video(500, 0, &[1; 90]))),
        ("a reference behind the Block", group(&[block(1), reference.clone()])),
        ("a reference ahead of the Block", group(&[reference, block(1)])),
        ("a damaged group", group(&[block(1), broken])),
    ];
    let place = Some(stamp(0).len());
    for (what, other) in others {
        for place in [None, place] {
            let blocks = [stamp(0), other.clone(), simple(500, &[2; 90]), simple(900, &[3; 90])];
            let film = cluster(&blocks, vec![cue(500, place)]);
            assert_eq!(frame_of(&film, 500), Ok(vec![2; 90]), "{what} placed at {place:?}");
        }
    }
}

#[test]
fn the_time_of_a_cluster_is_its_own() {
    // the first cue names a Cluster without the key, the second one without a Timestamp
    let first = element(id::CLUSTER, &[stamp(0), simple(0, &[1; 90])].concat());
    let second = element(id::CLUSTER, &simple(40, &[2; 90]));
    let of = |clusters: &[&[u8]], cues: Vec<Cue>| {
        let bytes = [&[0; 100][..], &clusters.concat()].concat();
        Film { bytes, cues, coding: Coding::default() }
    };
    let next = Cue { byte: 100 + first.len() as u64, ..cue(4_040, Some(0)) };
    let film = of(&[&first, &second], vec![cue(4_040, None), next]);
    assert_eq!(frame_of(&film, 4_040), Ok(vec![2; 90]), "placed where no time is known");

    // the first cue names the later Cluster, the second pass goes back there
    let early = element(id::CLUSTER, &[stamp(4_000), simple(0, &[1; 90])].concat());
    let late = [stamp(0), simple(501, &[2; 90])].concat();
    let late = element(id::CLUSTER, &late);
    let own = Cue { byte: 100 + early.len() as u64, ..cue(500, None) };
    let film = of(&[&early, &late], vec![own, cue(500, None)]);
    assert_eq!(frame_of(&film, 500), Ok(vec![2; 90]), "remembered with its Cluster");
}

#[test]
fn a_timestamp_behind_the_first_blocks_counts_for_the_later() {
    let blocks = [simple(40, &[1; 90]), stamp(4_000), simple(40, &[2; 90])];
    for place in [None, Some(1)] {
        let film = cluster(&blocks, vec![cue(4_040, place)]);
        assert_eq!(frame_of(&film, 4_040), Ok(vec![2; 90]), "placed at {place:?}");
    }
}

#[test]
fn a_cluster_of_unknown_size_ends_with_its_segment_and_at_a_sized_one() {
    let head = open(&[stamp(0), simple(0, &[1; 90])]);
    let of = |behind: &[u8]| {
        let bytes = [&[0; 100][..], &head, behind].concat();
        Film { bytes, cues: vec![cue(500, None)], coding: Coding::default() }
    };
    let film = of(&simple(500, &[2; 90]));
    let mut parsed = film.parsed();
    let read = |parsed: &Parsed| {
        let got = read_track(parsed, &film.bytes, VIDEO, 500, &mut KeyBuf::default());
        got.map(|(frame, _)| frame)
    };
    assert_eq!(read(&parsed), Ok(vec![2; 90]));
    parsed.segment_end = Some(100 + head.len() as u64);
    assert_eq!(read(&parsed), Err(KeyError::Missing), "it lies behind the Segment");
    let sized = element(id::CLUSTER, &[stamp(0), simple(0, &[3; 90])].concat());
    let film = of(&[sized, simple(500, &[2; 90])].concat());
    assert_eq!(frame_of(&film, 500), Err(KeyError::Missing), "it lies behind the next Cluster");
}

#[test]
fn a_cue_that_names_another_element_has_no_key() {
    let mut film = cluster(&[stamp(0), simple(500, &[1; 90])], vec![cue(500, None)]);
    film.bytes[100..104].copy_from_slice(id::TRACKS);
    assert_eq!(frame_of(&film, 500), Err(KeyError::Missing));
}

#[test]
fn a_plain_key_is_read_into_the_buffer_of_a_coded_one() {
    let mut coded = Film::of(&[(0, vec![key(0, &zlib(&picture(4, 900)))])]);
    coded.coding.frames = vec![Coded::Zlib];
    let plain = Film::of(&[(0, vec![key(0, &picture(5, 900))])]);
    let mut buf = KeyBuf::default();
    for (film, want) in [(&coded, picture(4, 900)), (&plain, picture(5, 900))] {
        let got = read_track(&film.parsed(), &film.bytes, VIDEO, 0, &mut buf);
        assert_eq!(got.map(|(frame, _)| frame), Ok(want));
    }
}

#[test]
fn what_is_known_of_a_cluster_is_not_read_again() {
    let parts = [
        element(id::BLOCK, &video(500, 0, &picture(1, 20_000))),
        element(id::BLOCK_DURATION, &[40]),
        element(id::BLOCK_ADDITIONS, &[0; 5_000]),
    ];
    let ahead = [stamp(0), simple(0, &[7; 9_000])].concat();
    let film = cluster(&[ahead.clone(), group(&parts)], vec![cue(500, Some(ahead.len()))]);
    let (got, reads, _) = cost(&film, 500);
    assert_eq!((got, reads), (Ok(picture(1, 20_000)), 3), "a placed group, its end with its Block");

    let void = element(id::VOID, &[0; 5_000]);
    let film = cluster(&[void, stamp(0), simple(500, &[1; 90])], vec![cue(500, None)]);
    let (got, reads, _) = cost(&film, 500);
    assert_eq!((got, reads), (Ok(vec![1; 90]), 2), "the walk goes on behind the Timestamp");
}

/// An element whose size takes eight octets.
fn wide(kind: &[u8], body: &[u8]) -> Vec<u8> {
    let mut out = kind.to_vec();
    ebml::write_size_fixed(&mut out, body.len() as u64, 8);
    [&out[..], body].concat()
}

#[test]
fn heads_of_wide_sizes_are_read_across_the_edge_of_a_window() {
    let own = picture(2, 6_000);
    for gap in 4_000..4_110 {
        let filler = vec![0; gap];
        let additions = wide(id::BLOCK_ADDITIONS, &filler);
        let block = wide(id::BLOCK, &video(500, 0, &own));
        let parts = [block, additions, wide(id::BLOCK_DURATION, &[40])].concat();
        let keys = [
            ("simple", wide(id::SIMPLE_BLOCK, &video(500, 0x80, &own))),
            ("grouped", wide(id::BLOCK_GROUP, &parts)),
        ];
        let time = wide(id::TIMESTAMP, &0u64.to_be_bytes());
        let first = wide(id::SIMPLE_BLOCK, &video(0, 0x80, &filler));
        for (what, key) in keys {
            for void in [0, gap] {
                let lead = [wide(id::VOID, &filler[..void]), time.clone(), first.clone()].concat();
                for place in [None, Some(lead.len())] {
                    let film = cluster(&[lead.clone(), key.clone()], vec![cue(500, place)]);
                    let got = frame_of(&film, 500);
                    assert!(got.as_ref() == Ok(&own), "{what}, {gap} octets, placed at {place:?}");
                }
            }
        }
    }
}

#[test]
fn a_block_where_none_may_lie_is_no_key() {
    let others = [
        ("a Block in no group", element(id::BLOCK, &video(500, 0x80, &[1; 90]))),
        ("a SimpleBlock in a group", group(&[simple(500, &[1; 90])])),
    ];
    for (what, other) in others {
        for place in [None, Some(stamp(0).len())] {
            let blocks = [stamp(0), other.clone(), simple(500, &[2; 90])];
            let film = cluster(&blocks, vec![cue(500, place)]);
            assert_eq!(frame_of(&film, 500), Ok(vec![2; 90]), "{what} placed at {place:?}");
        }
    }
}

#[test]
fn a_tick_of_zero_still_tells_times_apart() {
    let film = cluster(&[stamp(0), simple(5, &[1; 90]), simple(0, &[2; 90])], vec![cue(0, None)]);
    let mut parsed = film.parsed();
    parsed.tick = 0;
    let got = read_track(&parsed, &film.bytes, VIDEO, 0, &mut KeyBuf::default());
    assert_eq!(got.map(|(frame, _)| frame), Ok(vec![2; 90]));
}

#[test]
fn a_cluster_without_a_timestamp_is_not_walked_ahead_of_its_place() {
    let mut blocks = vec![simple(0, &[1; 5_000]); 20];
    let place = blocks.iter().map(Vec::len).sum();
    blocks.push(simple(40, &[2; 90]));
    let (got, reads, _) = cost(&cluster(&blocks, vec![cue(4_040, Some(place))]), 4_040);
    assert_eq!((got, reads), (Ok(vec![2; 90]), 2), "its head and the key");
}

#[test]
fn a_few_large_blocks_read_in_vain_leave_the_key_behind_them() {
    let large = delta_group(500, &vec![7; KEY_MAX - 100]);
    let blocks = [stamp(0), large.clone(), large.clone(), large, simple(500, &[2; 90])];
    assert_eq!(frame_of(&cluster(&blocks, vec![cue(500, None)]), 500), Ok(vec![2; 90]));
}

/// Films of every shape read above, small so damage meets what tells their blocks apart.
fn shapes() -> Vec<Film> {
    let lace = [&[2, 0xFF, 45, 200][..], &picture(1, 900)].concat();
    let additions = element(id::BLOCK_ADDITIONS, &[0; 5_000]);
    let block = element(id::BLOCK, &video(500, 0, &picture(2, 600)));
    let children = [
        stamp(0),
        simple(-40, &[1; 40]),
        simple(499, &[2; 40]),
        element(id::SIMPLE_BLOCK, &video(500, 0x82, &lace)),
        group(&[additions.clone(), block.clone(), element(id::REFERENCE_BLOCK, &[0xD8])]),
        group(&[block, additions]),
        simple(501, &picture(3, 5_000)),
    ];
    let place = Some(children[..5].iter().map(Vec::len).sum());
    let cues = vec![cue(0, None), cue(500, place), cue(500, None), cue(501, Some(3))];
    let mut coded =
        Film::of(&[(0, vec![key(0, &zeros(5_000)), key(500, &zlib(&picture(4, 900)))])]);
    coded.coding.frames = vec![Coded::Zlib];
    let bytes = [vec![0; 100], open(&children), open(&children)].concat();
    let endless = Film { bytes, cues: cues.clone(), coding: Coding::default() };
    vec![film(Kind::Simple), film(Kind::Group), cluster(&children, cues), coded, endless]
}

#[test]
fn damage_ends_every_read_and_a_failed_one_leaves_no_picture() {
    let mut buf = KeyBuf::default();
    let (mut found, mut failed) = (0, 0);
    for (shape, film) in shapes().iter().enumerate() {
        let mut parsed = film.parsed();
        // the octets of an element's head as a rule, the pictures are most of a film
        let heads: Vec<usize> = (100..film.bytes.len())
            .filter(|&at| {
                let ids =
                    [id::CLUSTER, id::TIMESTAMP, id::SIMPLE_BLOCK, id::BLOCK_GROUP, id::BLOCK];
                ids.iter().any(|kind| film.bytes[at..].starts_with(kind))
            })
            .collect();
        for seed in 0..1_500 {
            let mut prng = Prng::new(seed);
            let mut bytes = film.bytes.clone();
            for _ in 0..prng.range(1, 4) {
                let head = heads[prng.below(heads.len() as u64) as usize];
                let near = head + prng.below(14) as usize;
                let any = prng.below(bytes.len() as u64) as usize;
                let at = if prng.chance(80) { near.min(bytes.len() - 1) } else { any };
                bytes[at] = if prng.chance(50) {
                    bytes[at] ^ 1 << prng.below(8)
                } else {
                    prng.next_u64() as u8
                };
            }
            if prng.chance(10) {
                bytes.truncate(prng.below(bytes.len() as u64) as usize);
            }
            let end = prng.below(2 * bytes.len() as u64);
            parsed.segment_end = prng.chance(30).then_some(end);
            for cue in &film.cues {
                let mut read =
                    KeyRead::new(&parsed, VIDEO, cue.time_ns, &mut buf).expect("a cued time");
                let mut reads = 0;
                let got = loop {
                    let need = match read.poll() {
                        Ok(Step::Done(())) => break Ok(()),
                        Ok(Step::Need(need)) => need,
                        Err(why) => break Err(why),
                    };
                    reads += 1;
                    assert!(reads <= WALK_READS, "shape {shape} seed {seed} reads on");
                    let into = read.buf();
                    assert_eq!(into.len(), need.len);
                    assert!((1..=KEY_MAX + 2 * 4_096).contains(&need.len), "{need:?}");
                    let from =
                        usize::try_from(need.at).map_or(bytes.len(), |at| at.min(bytes.len()));
                    let count = need.len.min(bytes.len() - from);
                    into[..count].copy_from_slice(&bytes[from..from + count]);
                    read.filled(count);
                };
                match got {
                    Ok(()) => found += 1,
                    Err(why) => {
                        failed += 1;
                        assert!(buf.frame().is_empty(), "shape {shape} seed {seed} {why}");
                    }
                }
            }
        }
    }
    assert!(found > 1_000 && failed > 1_000, "{found} found, {failed} failed");
}
