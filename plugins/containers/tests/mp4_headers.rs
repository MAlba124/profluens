//! The shape, the turn and the language the headers of a movie and its tracks state.

#![cfg(feature = "mp4_demux")]
// Test code builds its inputs on the heap.
#![allow(clippy::disallowed_methods)]

use profluens_containers::mp4::{Mp4Reader, Track};

static MOVIE: &[u8] = include_bytes!("fixtures/mp4/moov_last.mp4");
const ONE: u32 = 1 << 16;

/// The video track of [`MOVIE`] without its `pasp`, the words of `fields` written over it, each at
/// so many octets into the body of the first box of its kind.
fn video(fields: &[(&[u8; 4], usize, u32)]) -> Track {
    video_of(b"isom", fields)
}

fn video_of(brand: &[u8; 4], fields: &[(&[u8; 4], usize, u32)]) -> Track {
    let mut file = MOVIE.to_vec();
    file[8..12].copy_from_slice(brand);
    let body = |file: &[u8], kind: &[u8; 4]| {
        file.windows(4).position(|name| name == kind).expect("the box") + 4
    };
    let pasp = body(&file, b"pasp");
    file[pasp - 4..pasp].copy_from_slice(b"free");
    for (kind, from, value) in fields {
        let at = body(&file, kind) + from;
        file[at..at + 4].copy_from_slice(&value.to_be_bytes());
    }
    let reader = Mp4Reader::new(&file).expect("resolves");
    reader.tracks().iter().find(|track| track.width > 0).expect("a video track").clone()
}

#[test]
fn the_headers_state_the_shape_and_the_turn_of_a_picture() {
    let plain = video(&[]);
    let (width, height) = (plain.width * ONE, plain.height * ONE);
    assert_eq!((plain.entry.par, plain.rotation), ((0, 0), 0));
    let of = |fields: &[(&[u8; 4], usize, u32)]| {
        let track = video(fields);
        (track.entry.par, track.rotation)
    };
    // the matrix of the track lies at 40 and its size at 76, the matrix of the movie at 36
    assert_eq!(of(&[(b"tkhd", 40, 2 * ONE)]), ((2, 1), 0));
    assert_eq!(of(&[(b"mvhd", 52, 2 * ONE)]), ((1, 2), 0));
    assert_eq!(of(&[(b"tkhd", 76, width / 2)]), ((1, 2), 0));
    assert_eq!(of(&[(b"tkhd", 76, 2 * width), (b"tkhd", 80, 2 * height)]), ((0, 0), 0));
    let turned =
        [(b"mvhd", 36, 0), (b"mvhd", 40, ONE), (b"mvhd", 48, ONE.wrapping_neg()), (b"mvhd", 52, 0)];
    assert_eq!(of(&turned), ((0, 0), 90));
    assert_eq!(of(&[&turned[..], &[(b"tkhd", 40, 2 * ONE)]].concat()), ((2, 1), 90));
}

#[test]
fn a_language_is_three_letters_or_in_quicktime_a_macintosh_code() {
    // the language lies in the upper half of its word, at 20 of the mdhd
    let said = |brand, code: u32| {
        let language = video_of(brand, &[(b"mdhd", 20, code << 16)]).language;
        String::from_utf8(language.to_vec()).unwrap()
    };
    let german = b"deu".iter().fold(0, |code, letter| code << 5 | u32::from(letter - 0x60));
    let codes = [0, 2, 94, 95, 128, 138, 139, 0x3FF, german, 0x7FFF];
    let want = ["eng", "ger", "epo", "und", "wel", "jav", "und", "und", "deu", "und"];
    assert_eq!(codes.map(|code| said(b"qt  ", code)), want);
    assert_eq!(codes.map(|code| said(b"mqt ", code)), want, "Sony's brand of it");
    // elsewhere such a code is a writer's unset field
    let want = ["und", "und", "und", "und", "und", "und", "und", "und", "deu", "und"];
    assert_eq!(codes.map(|code| said(b"isom", code)), want);
}

/// Sizes that differ by rounding, by coded rows cropped away or by the turn alone state no shape.
#[test]
fn sizes_of_one_shape_leave_the_pixel_square() {
    let of = |coded: (u32, u32), shown: (u32, u32), turned: bool| {
        // the entry's size lies at 32 of the stsd, the one entry and its own head before it
        let mut fields = vec![
            (b"stsd", 40, coded.0 << 16 | coded.1),
            (b"tkhd", 76, shown.0),
            (b"tkhd", 80, shown.1),
        ];
        if turned {
            fields.extend([
                (b"tkhd", 40, 0),
                (b"tkhd", 44, ONE),
                (b"tkhd", 52, ONE.wrapping_neg()),
                (b"tkhd", 56, 0),
            ]);
        }
        let track = video(&fields);
        assert_eq!((track.width, track.height), coded);
        (track.entry.par, track.rotation)
    };
    let px = |width: u32, height: u32| (width * ONE, height * ONE);
    assert_eq!(of((1920, 1080), px(1920, 1080), true), ((0, 0), 90));
    assert_eq!(of((1920, 1080), px(1080, 1920), true), ((0, 0), 90));
    assert_eq!(of((1920, 1088), px(1920, 1080), false), ((0, 0), 0));
    assert_eq!(of((854, 480), (853 * ONE + 21845, 480 * ONE), false), ((0, 0), 0));
    assert_eq!(of((1440, 1080), px(1308, 980), false), ((0, 0), 0));
    assert_eq!(of((1440, 1080), px(1920, 1080), false), ((4, 3), 0));
    assert_eq!(of((1440, 1080), px(1080, 1920), true), ((4, 3), 90));
    assert_eq!(of((1920, 1080), px(1080, 1920), false).1, 0);
}
