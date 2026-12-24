//! Segments whose init states an edit, through `Mp4Reader`.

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

/// Two fragments of a video track shown from `edit` on, a picture each 100 ms, decode order
/// I0 P3 B1 B2 P6 B4 B5 in the first and I7 P8 in the second, through [`cut_film`].
fn cut_video(edit: writer::Edit, point: Option<u64>) -> Vec<(u64, bool)> {
    let first = [0, 300, 100, 200, 600, 400, 500].map(|pts| (pts, 100));
    cut_film(&[&first, &[(700, 100), (800, 100)]], edit, point)
}

/// Fragments of a video track shown from `edit` on, each picture as when it shows and how long it
/// lasts in milliseconds, in decode order and the first of each a key. The stamp in milliseconds
/// of each picture and whether it is hidden, a seek to `point` first where there is one.
fn cut_film(
    fragments: &[&[(i64, u32)]],
    edit: writer::Edit,
    point: Option<u64>,
) -> Vec<(u64, bool)> {
    let vpcc = vec![0, 10, 0x80, 2, 2, 2, 0, 0];
    let mut head = writer::video_head(1, writer::Entry::Vp9(vpcc), 64, 48);
    head.timescale = 1000;
    let track = writer::TrackMoov { head: &head, edit, table: None, dts: &[], media_duration: 0 };
    let mut file = Vec::new();
    writer::ftyp(&mut file, true);
    writer::moov(&mut file, &[track], true);
    let first = file.len() as u64;
    let mut dts = 0;
    for (n, pictures) in fragments.iter().enumerate() {
        let base_dts = dts as u64;
        let mut cts = Vec::new();
        for &(pts, lasts) in *pictures {
            cts.push(pts - dts);
            dts += i64::from(lasts);
        }
        let durations: Vec<u32> = pictures.iter().map(|&(_, lasts)| lasts).collect();
        let sync: Vec<bool> = (0..pictures.len()).map(|at| at == 0).collect();
        let run = writer::Run {
            track: 1,
            base_dts,
            sizes: &vec![8; pictures.len()],
            durations: &durations,
            cts: &cts,
            sync: &sync,
        };
        writer::moof(&mut file, n as u32 + 1, &[run]);
        file.extend(std::iter::repeat_n(7, pictures.len() * 8));
    }
    let mut reader = Mp4Reader::new(&file).expect("the movie resolves");
    let from = point.map_or(0, |point| {
        reader.seek_stream(first, Some(point), point);
        first as usize
    });
    reader.push_bytes(&file[from..]);
    let read = std::iter::from_fn(|| reader.next_sample());
    let out = read.map(|s| (s.pts, s.hidden)).collect::<Vec<_>>();
    assert_eq!(reader.take_error(), None);
    let track = &reader.tracks()[0];
    out.into_iter().map(|(pts, hidden)| (track.stamp_ns(pts) / 1_000_000, hidden)).collect()
}

/// A picture shown before the first edit's media time is decoded and not shown (8.6.6), stamped
/// where the edit starts as one of a movie that is not fragmented is.
#[test]
fn a_fragments_pictures_ahead_of_the_first_edit_are_hidden() {
    let edit = |empty, media_time| writer::Edit { empty, media_time, duration: 0 };
    let shown = |stamps: &[u64]| stamps.iter().map(|&ms| (ms, false)).collect::<Vec<_>>();
    let cut = |at: u64| {
        let behind = [100, 0, 400, 200, 300, 500, 600].map(|ms| (at + ms, false));
        // I0 B1 ahead of the edit, P3 B2 and the rest behind it
        [&[(at, true), behind[0], (at, true)][..], &behind[1..]].concat()
    };
    assert_eq!(cut_video(edit(0, 200), None), cut(0));
    assert_eq!(cut_video(edit(50, 200), None), cut(50), "behind an empty edit");
    assert_eq!(cut_video(edit(0, 200), Some(150_000_000)), cut(0), "a seek into the group");
    // the first group whole ahead of the edit
    let late = [&[(0, true); 8][..], &shown(&[0])].concat();
    assert_eq!(cut_video(edit(0, 800), None), late);
    let whole = [0, 300, 100, 200, 600, 400, 500, 700, 800];
    assert_eq!(cut_video(edit(0, 0), None), shown(&whole), "no edit");
    assert_eq!(cut_video(edit(50, 0), None), shown(&whole.map(|ms| ms + 50)), "an empty one");
}

/// The picture up where the edit starts, begun before it, is shown from there (8.6.6). One that
/// ends just there is not.
#[test]
fn a_fragments_picture_up_where_the_edit_starts_is_shown_from_there() {
    let edit = |empty, media_time| writer::Edit { empty, media_time, duration: 0 };
    let still: &[&[(i64, u32)]] = &[&[(0, 1000), (1000, 100)], &[(1100, 100)]];
    let up = [(0, false), (400, false), (500, false)];
    assert_eq!(cut_film(still, edit(0, 600), None), up);
    assert_eq!(cut_film(still, edit(0, 600), Some(100_000_000)), up, "a seek into it");
    let late = up.map(|(ms, hidden)| (ms + 50, hidden));
    assert_eq!(cut_film(still, edit(50, 600), None), late, "behind an empty edit");
    assert_eq!(cut_film(still, edit(0, 1000), None), [(0, true), (0, false), (100, false)]);
}
