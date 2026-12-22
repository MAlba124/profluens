//! Segments whose init states an empty edit, through `Mp4Reader`.

#![cfg(all(feature = "mp4_demux", feature = "mp4_mux"))]
// Tests own their fixtures.
#![allow(clippy::disallowed_methods)]

use profluens_containers::mp4::Mp4Reader;
use profluens_containers::mp4::writer;

const SECOND: u64 = 1_000_000_000;

/// An init segment of an audio track for each of `empty`, shown that many milliseconds late.
fn late_init(empty: &[u32]) -> Vec<u8> {
    let heads: Vec<_> = (0..empty.len() as u32)
        .map(|n| writer::audio_head(n + 1, writer::Entry::Mp3, 48_000, 2))
        .collect();
    let tracks: Vec<_> = heads
        .iter()
        .zip(empty)
        .map(|(head, &empty)| writer::TrackMoov {
            head,
            edit: writer::Edit { empty: empty.into(), media_time: 0, duration: 0 },
            table: None,
            dts: &[],
            media_duration: 0,
        })
        .collect();
    let mut out = Vec::new();
    writer::ftyp(&mut out, true);
    writer::moov(&mut out, &tracks, true);
    out
}

/// A fragment of two frames of 100 ms for each of `tracks`, from the decode time `base_dts` on.
fn two_frames(tracks: u32, base_dts: u64) -> Vec<u8> {
    let runs: Vec<_> = (1..=tracks)
        .map(|track| writer::Run {
            track,
            base_dts,
            sizes: &[8, 8],
            durations: &[4800, 4800],
            cts: &[0, 0],
            sync: &[true, true],
        })
        .collect();
    let mut out = Vec::new();
    writer::moof(&mut out, 1, &runs);
    out.extend(std::iter::repeat_n(7, tracks as usize * 16));
    out
}

/// The stream time a segment starts at and the media time that lands there, the bytes behind.
type Segment<'a> = (Option<u64>, Option<u64>, &'a [u8]);

/// The stamps in milliseconds of the first two tracks and how often the init changed.
fn read(init: &[u8], segments: &[Segment<'_>]) -> ([Vec<u64>; 2], u32) {
    let mut reader = Mp4Reader::new(init).expect("the init segment resolves");
    let mut out = [Vec::new(), Vec::new()];
    for (stream_ns, media_ns, bytes) in segments {
        reader.mark(true, *stream_ns, *media_ns);
        reader.push_bytes(bytes);
        while let Some(s) = reader.next_sample() {
            let ns = reader.tracks()[s.track_index].stamp_ns(s.pts) as i64 - reader.shift_ns();
            out[s.track_index].push(ns as u64 / 1_000_000);
        }
    }
    assert_eq!(reader.take_error(), None);
    (out, reader.init_epoch())
}

/// The empty edits all tracks have in common would move the segment off the time its source
/// names. A track later than the others stays later.
#[test]
fn a_mark_lands_a_segment_whose_tracks_are_all_late_where_its_source_says() {
    let init = late_init(&[100, 300]);
    let of = |stream, media| read(&init, &[(stream, media, &two_frames(2, 48_000))]).0;
    assert_eq!(of(None, None), [[1100, 1200], [1300, 1400]], "as the edits say");
    assert_eq!(of(Some(10 * SECOND), None), [[10_000, 10_100], [10_200, 10_300]]);
    assert_eq!(of(Some(10 * SECOND), Some(SECOND / 2)), [[10_500, 10_600], [10_700, 10_800]]);
}

#[test]
fn an_init_segment_with_another_empty_edit_alone_keeps_the_timeline() {
    let init = late_init(&[100]);
    let switched = [late_init(&[500]), two_frames(1, 9600)].concat();
    let (first, last) = (two_frames(1, 0), two_frames(1, 19_200));
    for (stream, media, shown) in [
        (Some(0), None, [0, 100, 200, 300, 400, 500]),
        (Some(SECOND), Some(0), [1000, 1100, 1200, 1300, 1400, 1500]),
        (None, None, [100, 200, 300, 400, 500, 600]),
    ] {
        let segments = [(stream, media, &first[..]), (None, None, &switched), (None, None, &last)];
        let ([stamps, _], changed) = read(&init, &segments);
        assert_eq!((&stamps[..], changed), (&shown[..], 1));
    }
    let named = (Some(3 * SECOND), Some(SECOND / 5), &switched[..]);
    let ([stamps, _], _) = read(&init, &[(Some(0), None, &first), named]);
    assert_eq!(stamps, [0, 100, 3000, 3100], "a mark on the new init segment");
}

#[test]
fn a_decode_time_near_the_last_a_track_can_hold_is_read_behind_an_empty_edit() {
    let far = two_frames(1, i64::MAX as u64 - 9700);
    let mut reader = Mp4Reader::new(&late_init(&[500])).expect("resolves");
    reader.push_bytes(&[late_init(&[500]), far].concat());
    assert_eq!(std::iter::from_fn(|| reader.next_sample()).count(), 2);
}
