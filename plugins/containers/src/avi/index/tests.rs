// Test code builds its inputs on the heap.
#![allow(clippy::disallowed_methods)]

use super::*;

const MS: u64 = 1_000_000;
const MOVI_DATA: u64 = 2_048;
const BASE: u64 = MOVI_DATA - 4;
/// A `movi` of no stated size, its chunks bound by the file's length.
const MOVI: MoviLocation =
    MoviLocation { movi_data_start: MOVI_DATA, movi_chunk_start: MOVI_DATA - 12, movi_end: 0 };
const FPS25: Clock = Clock { scale: 1, rate: 25 };
const AC3: Clock = Clock { scale: 1_536, rate: 48_000 };

fn tracks() -> Vec<Track> {
    vec![
        Track { number: 0, sample_size: 0, clock: FPS25, start: 0, audio: false, lead_ns: 0 },
        Track { number: 1, sample_size: 0, clock: AC3, start: 0, audio: true, lead_ns: 5 * MS },
    ]
}

fn scan(file_len: u64) -> Scan {
    Scan::new(tracks(), 0, &MOVI, Some(MOVI_DATA), Some(file_len))
}

fn body(rows: &[(&[u8; 4], u32, u32, u32)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (id, flags, off, size) in rows {
        out.extend_from_slice(*id);
        for v in [flags, off, size] {
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
    out
}

const K: u32 = AVIIF_KEYFRAME;
use crate::avi::riff::AVIIF_KEYFRAME;

fn lagging() -> Vec<(&'static [u8; 4], u32, u32, u32)> {
    vec![
        (b"00dc", K, 4, 100),
        (b"01wb", 0, 112, 50),
        (b"00dc", 0, 170, 100),
        (b"01wb", 0, 278, 50),
        (b"00dc", K, 336, 100),
        (b"01wb", K, 444, 50),
    ]
}

#[test]
fn movi_relative_offsets_resolve_from_the_movi_fourcc() {
    let mut s = scan(100_000);
    s.push(&body(&lagging()));
    assert_eq!(s.entries, [IndexEntry::key(0, BASE + 4), IndexEntry::key(80 * MS, BASE + 336)]);
    assert_eq!(s.read, 6);
}

#[test]
fn absolute_offsets_are_taken_as_they_are() {
    let rows: Vec<_> =
        lagging().into_iter().map(|(id, f, off, size)| (id, f, off + BASE as u32, size)).collect();
    let mut s = scan(100_000);
    s.push(&body(&rows));
    assert_eq!(s.entries, [IndexEntry::key(0, BASE + 4), IndexEntry::key(80 * MS, BASE + 336)]);
}

#[test]
fn without_the_first_chunk_the_file_length_judges() {
    let rows: Vec<_> =
        lagging().into_iter().map(|(id, f, off, size)| (id, f, off + BASE as u32, size)).collect();
    let mut s = Scan::new(tracks(), 0, &MOVI, None, Some(BASE + 600));
    s.push(&body(&rows));
    assert_eq!(s.entries[1].byte, BASE + 336);
    let mut s = Scan::new(tracks(), 0, &MOVI, None, Some(100_000));
    s.push(&body(&lagging()));
    assert_eq!(s.entries[1].byte, BASE + 336);
}

#[test]
fn with_both_readings_inside_movi_the_heads_there_tell() {
    let shifted = |by: u64| -> Vec<_> {
        let rows = lagging().into_iter();
        rows.map(|(id, f, off, size)| (id, f, off + by as u32, size)).collect()
    };
    let absolute = body(&shifted(BASE));
    let first = riff::idx1_entry(absolute.first_chunk().unwrap());
    let s = Scan::new(tracks(), 0, &MOVI, None, Some(100_000));
    assert_eq!(s.places(&first), Some([BASE + BASE + 4, BASE + 4]));
    let mut unread = Scan::new(tracks(), 0, &MOVI, None, Some(100_000));
    unread.push(&absolute);
    assert_eq!(unread.entries[1].byte, BASE + 336, "absolute unless a head says otherwise");
    let header = Scan::new(tracks(), 0, &MOVI, Some(MOVI_DATA), Some(100_000));
    assert_eq!(header.places(&first), None, "the header reaches the first chunk");
    // a relative index whose first chunk lies past a JUNK as long as the header
    let mut deep = Scan::new(tracks(), 0, &MOVI, None, Some(100_000));
    deep.settle(true);
    deep.push(&body(&shifted(MOVI_DATA)));
    assert_eq!(deep.entries[1].byte, MOVI_DATA + BASE + 336);
    assert_eq!(deep.places(&first), None, "settled");
}

#[test]
fn entries_outside_movi_are_not_indexed() {
    let mut rows = lagging();
    rows[4].2 = 100_000;
    let sized = MoviLocation { movi_end: BASE + 444 + 8, ..MOVI };
    let mut s = Scan::new(tracks(), 0, &sized, Some(MOVI_DATA), Some(100_000));
    s.push(&body(&rows));
    assert_eq!((s.read, &s.entries[..]), (6, &[IndexEntry::key(0, BASE + 4)][..]));
    let mut s = Scan::new(tracks(), 0, &sized, Some(MOVI_DATA), Some(BASE + 340));
    s.push(&body(&lagging()));
    assert_eq!(s.entries.len(), 1, "the file ends before the second keyframe's head");
}

#[test]
fn only_flagged_pictures_are_keyframes() {
    let mut rows = lagging();
    rows.insert(2, (b"rec ", K, 160, 0));
    rows.insert(3, (b"07dc", K, 161, 0));
    let mut s = scan(100_000);
    s.push(&body(&rows));
    let times: Vec<u64> = s.entries.iter().map(|e| e.time_ns).collect();
    assert_eq!(times, [0, 80 * MS], "frame 0 and frame 2");
}

#[test]
fn a_truncated_idx1_indexes_its_whole_entries() {
    let all = body(&lagging());
    let mut whole = scan(100_000);
    whole.push(&all);
    let mut cut = scan(100_000);
    cut.push(&all[..all.len() - 7]);
    assert_eq!(cut.read, 5);
    assert_eq!(cut.entries, whole.entries, "the cut entry is audio, the keyframes are in");
    let mut cut = scan(100_000);
    cut.push(&all[..16 * 4 + 3]);
    assert_eq!(cut.entries, [IndexEntry::key(0, BASE + 4)]);
    let mut pieces = scan(100_000);
    for piece in all.chunks(32) {
        pieces.push(piece);
    }
    assert_eq!(pieces.entries, whole.entries);
}

#[test]
fn audio_ahead_restarts_at_its_chunk_with_the_clocks_there() {
    let rows = [
        (b"01wb", 0, 4, 10),   // a0 at 0
        (b"01wb", 0, 22, 10),  // a1 at 32
        (b"00dc", K, 40, 10),  // v0 at 0
        (b"01wb", 0, 58, 10),  // a2 at 64
        (b"00dc", 0, 76, 10),  // v1 at 40
        (b"01wb", 0, 94, 10),  // a3 at 96
        (b"01wb", 0, 112, 10), // a4 at 128
        (b"00dc", K, 130, 10), // v2 at 80
        (b"01wb", 0, 148, 10), // a5 at 160
    ];
    let mut s = scan(100_000);
    s.push(&body(&rows));
    let want = [
        IndexEntry { time_ns: 0, byte: BASE + 40, restart: BASE + 4, restart_ns: 0 },
        IndexEntry { time_ns: 80 * MS, byte: BASE + 130, restart: BASE + 58, restart_ns: 64 * MS },
    ];
    assert_eq!(s.entries, want);
    assert_eq!(s.clocks_at(BASE + 4), Some(&[0, 0][..]));
    assert_eq!(s.clocks_at(BASE + 58), Some(&[1, 2][..]), "next are v1 and a2");
    assert_eq!(s.clocks_at(BASE + 130), Some(&[2, 5][..]), "at v2's own byte, a relink's");
    assert_eq!(s.clocks_at(BASE + 76), None, "v1 is no keyframe");
    assert_eq!(s.cut, 0);
}

#[test]
fn audio_behind_restarts_at_the_keyframe() {
    let mut s = scan(100_000);
    s.push(&body(&lagging()));
    assert!(s.entries.iter().all(|e| (e.restart, e.restart_ns) == (e.byte, e.time_ns)));
    assert_eq!(s.clocks_at(BASE + 336), Some(&[2, 2][..]));
}

#[test]
fn audio_past_the_ring_restarts_at_the_keyframe() {
    let mut rows: Vec<(&[u8; 4], u32, u32, u32)> =
        (0..RING as u32 + 50).map(|n| (b"01wb", 0, 4 + n * 18, 10)).collect();
    rows.push((b"00dc", K, 4 + (RING as u32 + 50) * 18, 10));
    let mut s = scan(1 << 30);
    s.push(&body(&rows));
    let key = BASE + 4 + (RING as u64 + 50) * 18;
    assert_eq!(s.entries, [IndexEntry::key(0, key)]);
    assert_eq!(s.cut, 1);
    assert_eq!(s.clocks_at(key), Some(&[0, RING as u64 + 50][..]));
}

#[test]
fn a_sample_size_counts_samples() {
    assert_eq!(ticks(0, true, 999), 1);
    assert_eq!(ticks(0, true, 0), 1, "an empty chunk is a dropped frame");
    assert_eq!(ticks(0, false, 0), 0, "an empty audio chunk holds no block");
    assert_eq!(ticks(0, false, 999), 1);
    assert_eq!(ticks(4, true, 4_096), 1_024);
    assert_eq!(ticks(4, false, 2), 1, "a short chunk is one");
    assert_eq!(ticks(4, false, 0), 0, "no samples");
}

/// VfW and ffmpeg count each video chunk as a frame, an empty one too, a capture's dropped
/// frames.
#[test]
fn an_empty_video_chunk_takes_a_frame() {
    let rows = [
        (b"00dc", K, 4, 100),
        (b"00dc", 0, 112, 0),
        (b"01wb", 0, 120, 0),
        (b"00dc", 0, 128, 0),
        (b"00dc", K, 136, 100),
    ];
    let mut s = scan(100_000);
    s.push(&body(&rows));
    let times: Vec<u64> = s.entries.iter().map(|e| e.time_ns).collect();
    assert_eq!(times, [0, 120 * MS]);
    assert_eq!(s.clocks_at(BASE + 136), Some(&[3, 0][..]), "the empty audio chunk takes none");
}

/// A stream's `dwStart` is where its clock starts.
#[test]
fn the_clocks_start_at_each_streams_start() {
    let mut tracks = tracks();
    tracks[0].start = 5;
    tracks[1].start = 2;
    let mut s = Scan::new(tracks, 0, &MOVI, Some(MOVI_DATA), Some(100_000));
    s.push(&body(&lagging()));
    assert_eq!(s.entries[0], IndexEntry::key(200 * MS, BASE + 4));
    assert_eq!(s.clocks_at(BASE + 336), Some(&[7, 4][..]));
}

/// A tick's time is scaled from the count at once, NTSC video an hour in is not 72 us early.
#[test]
fn key_times_do_not_drift() {
    let ntsc = Clock { scale: 1_001, rate: 30_000 };
    let mut t = tracks();
    t[0].clock = ntsc;
    let frames = 107_892u32;
    let mut rows: Vec<(&[u8; 4], u32, u32, u32)> =
        (0..frames).map(|n| (b"00dc", 0, 4 + n * 18, 10)).collect();
    rows.push((b"00dc", K, 4 + frames * 18, 10));
    let mut s = Scan::new(t, 0, &MOVI, Some(MOVI_DATA), Some(1 << 30));
    s.push(&body(&rows));
    assert_eq!(s.entries.last().map(|e| e.time_ns), Some(3_599_996_400_000));
}

#[test]
fn the_rate_is_the_slope_of_idx1_else_what_was_measured_else_the_average() {
    const S: u64 = 1_000_000_000;
    let entries = (0..=20u64)
        .map(|t| IndexEntry::key(t * S, if t <= 10 { t } else { 10 + 3 * (t - 10) } * 100_000))
        .collect();
    let indexed = Index {
        entries,
        file_len: Some(4_000_000),
        duration: Timestamp(20 * S),
        ..Index::default()
    };
    let mut measured = ByteRate::default();
    for k in 0..=4u64 {
        measured.note(k * 25_000, Timestamp(k * S / 2));
    }
    let bps = |b: Option<Bitrate>| b.map(|b| (b.bits_per_second, b.kind));
    use profluens_core::feedback::RateKind::{Average, Local};
    assert_eq!(
        bps(rate_at(&indexed, &measured, Timestamp(12 * S))),
        Some((2_400_000, Local)),
        "the slope ahead"
    );
    let bare = Index { entries: Vec::new(), ..indexed.clone() };
    assert_eq!(
        bps(rate_at(&bare, &measured, Timestamp(12 * S))),
        Some((400_000, Local)),
        "measured"
    );
    assert_eq!(
        bps(rate_at(&bare, &ByteRate::default(), Timestamp::ZERO)),
        Some((1_600_000, Average)),
        "the average"
    );
    let unknown = Index { file_len: None, ..bare };
    assert_eq!(rate_at(&unknown, &ByteRate::default(), Timestamp::ZERO), None);
}

/// A stream the ring can never cover, placed behind many covered ones, costs each keyframe a
/// look at the ring's front, not a walk over every step that checks every stream.
#[test]
fn an_uncoverable_stream_costs_each_keyframe_a_bounded_look() {
    let mut tracks = tracks();
    let audio = tracks[1];
    tracks.extend((2..20).map(|number| Track { number, ..audio }));
    tracks[19].start = u64::from(u32::MAX);
    let keys = 500u32;
    let mut rows: Vec<(&[u8; 4], u32, u32, u32)> =
        (0..RING as u32).map(|n| (b"19wb", 0, 4 + n * 18, 10)).collect();
    rows.extend((0..keys).map(|n| (b"00dc", K, 4 + (RING as u32 + n) * 18, 10)));
    let mut s = Scan::new(tracks, 0, &MOVI, Some(MOVI_DATA), Some(1 << 30));
    s.push(&body(&rows));
    assert_eq!((s.entries.len(), s.cut), (keys as usize, keys));
    let bound = s.read + 2 * u64::from(keys) * s.tracks.len() as u64;
    assert!(s.checks <= bound, "{} checks over a bound of {bound}", s.checks);
}

/// Many declared streams thin the index to every other keyframe, and again, so the clocks it
/// keeps per stream stay within [`CLOCK_WORDS`] while the entries still span the file.
#[test]
fn many_streams_keep_the_stored_clocks_within_the_budget() {
    let mut tracks = tracks();
    let audio = tracks[1];
    tracks.extend((2..100).map(|number| Track { number, ..audio }));
    let width = tracks.len();
    let keys = 3 * (CLOCK_WORDS / width) as u32;
    let rows: Vec<(&[u8; 4], u32, u32, u32)> =
        (0..keys).map(|n| (b"00dc", K, 4 + n * 18, 10)).collect();
    let mut s = Scan::new(tracks, 0, &MOVI, Some(MOVI_DATA), Some(1 << 30));
    s.push(&body(&rows));
    assert!(s.key_clocks.len() <= CLOCK_WORDS, "{} key clocks", s.key_clocks.len());
    assert!(s.mark_clocks.len() <= CLOCK_WORDS, "{} mark clocks", s.mark_clocks.len());
    assert!(s.entries.len() >= CLOCK_WORDS / width / 2, "{} entries", s.entries.len());
    assert_eq!(s.entries.first().map(|e| e.time_ns), Some(0));
    let last = s.entries.last().map_or(0, |e| e.time_ns);
    assert!(last >= u64::from(keys - 8) * 40 * MS, "the last entry at {last} ns");
    for (n, entry) in s.entries.iter().enumerate() {
        let frame = (entry.byte - BASE - 4) / 18;
        let clocks = s.clocks_at(entry.byte).map(|c| c[0]);
        assert_eq!(clocks, Some(frame), "entry {n}");
        assert_eq!(s.clocks_at(entry.restart).map(|c| c[0]), Some(frame), "entry {n}");
    }
}

/// The keyframe walk as it was, each keyframe stepping back over the ring and checking every
/// stream at each step. The scan has to land on the same restarts with the same clocks.
struct Walked {
    entries: Vec<IndexEntry>,
    marks: Vec<u64>,
    mark_clocks: Vec<u64>,
    key_clocks: Vec<u64>,
    cut: u32,
}

fn walked(tracks: &[Track], chunks: &[(usize, u64, u32, bool)]) -> Walked {
    let mut out = Walked {
        entries: Vec::new(),
        marks: Vec::new(),
        mark_clocks: Vec::new(),
        key_clocks: Vec::new(),
        cut: 0,
    };
    let mut clocks: Vec<u64> = tracks.iter().map(|t| t.start).collect();
    let mut ring: VecDeque<(usize, u64, u64)> = VecDeque::new();
    let mut last = 0;
    for &(place, byte, size, keyframe) in chunks {
        if byte < last {
            ring.clear();
        }
        last = byte;
        let time = tracks[0].clock.ns(clocks[0]);
        let fresh = out.entries.last().is_none_or(|e| e.time_ns < time);
        if keyframe && place == 0 && fresh {
            let fits = |back: &[u64]| {
                tracks
                    .iter()
                    .zip(back)
                    .filter(|(t, _)| t.audio && t.clock.timed())
                    .all(|(t, c)| t.clock.ns(*c) <= time.saturating_sub(t.lead_ns))
            };
            let (mut back, mut at) = (clocks.clone(), byte);
            let mut found = fits(&back);
            for &(stepped, step_byte, step_ticks) in ring.iter().rev() {
                if found {
                    break;
                }
                back[stepped] = back[stepped].saturating_sub(step_ticks);
                at = step_byte;
                found = fits(&back);
            }
            if !found {
                out.cut += 1;
                (back, at) = (clocks.clone(), byte);
            }
            let restart_ns = tracks
                .iter()
                .zip(&back)
                .filter(|(t, _)| t.audio && t.clock.timed())
                .map(|(t, c)| t.clock.ns(*c))
                .fold(time, u64::min);
            let restart_ns = if at < byte { restart_ns } else { time };
            out.entries.push(IndexEntry { time_ns: time, byte, restart: at, restart_ns });
            out.key_clocks.extend_from_slice(&clocks);
            if out.marks.last().is_none_or(|m| *m < at) {
                out.marks.push(at);
                out.mark_clocks.extend_from_slice(&back);
            }
        }
        let track = &tracks[place];
        let inc = ticks(track.sample_size, !track.audio, size as usize);
        clocks[place] = clocks[place].saturating_add(inc);
        if ring.len() == RING {
            ring.pop_front();
        }
        ring.push_back((place, byte, inc));
    }
    out
}

#[test]
fn the_walk_lands_where_a_walk_over_the_whole_ring_does() {
    let pcm = Clock { scale: 1, rate: 48_000 };
    let mp3 = Clock { scale: 1_152, rate: 44_100 };
    let mut tracks = tracks();
    tracks.push(Track { number: 2, sample_size: 4, clock: pcm, start: 0, audio: true, lead_ns: 0 });
    tracks.push(Track { number: 3, sample_size: 0, clock: mp3, start: 0, audio: true, lead_ns: 0 });
    tracks.push(Track { number: 4, sample_size: 4, clock: pcm, start: 0, audio: true, lead_ns: 0 });
    tracks[4].start = 48_000 * 60;
    tracks[3].lead_ns = 26 * MS;
    let mut cuts = 0;
    for seed in 1..=4u64 {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut byte = MOVI_DATA;
        let chunks: Vec<(usize, u64, u32, bool)> = (0..20_000)
            .map(|_| {
                let roll = next();
                let place = if roll % 3 == 0 { 0 } else { (roll % 5) as usize };
                let size = (next() % 40_000) as u32;
                byte = match next() % 600 {
                    0 => byte.saturating_sub(next() % 100_000),
                    _ => byte + 8 + u64::from(size),
                };
                (place, byte, size, next() % 4 == 0)
            })
            .collect();
        let want = walked(&tracks, &chunks);
        let mut s = Scan::new(tracks.clone(), 0, &MOVI, Some(MOVI_DATA), Some(1 << 40));
        for &(place, at, size, keyframe) in &chunks {
            s.chunk(place, at, size, keyframe);
        }
        assert!(want.entries.iter().any(|e| e.restart < e.byte), "seed {seed} walks back");
        assert_eq!(s.entries, want.entries, "seed {seed}");
        assert_eq!(s.cut, want.cut, "seed {seed}");
        assert_eq!(s.marks, want.marks, "seed {seed}");
        assert_eq!(s.mark_clocks, want.mark_clocks, "seed {seed}");
        assert_eq!(s.key_clocks, want.key_clocks, "seed {seed}");
        cuts += want.cut;
    }
    assert!(cuts > 0, "the late stream cuts");
}
